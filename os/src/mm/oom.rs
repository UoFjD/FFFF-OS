//! Global out-of-memory policy core.
//!
//! Ordering on allocation failure:
//! 1. Try the frame allocator.
//! 2. Reclaim clean read-only file pages (bounded rounds); retry allocation after each round
//!    that actually freed pages. Anonymous, private-dirty, shared and kernel pages are never
//!    touched by this policy.
//! 3. If still short, select a victim process from the global accounting table according to
//!    [`VictimSelection`] and ask the injected [`OomVictimTerminator`] to terminate it, then
//!    retry allocation once.
//! 4. Otherwise reject cleanly with `-ENOMEM`; no frame, VMA or accounting mutation is left
//!    behind and no panic path exists.
//!
//! Scheduler coupling is deliberately a trait so Wave 2b can implement victim termination
//! over `ProcessInner::drop` / task reaping without changing this module.

#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::errno;
use crate::mm::accounting::{ProcessAccount, ProcessId};
use crate::mm::vm::{AddressSpace, FrameAllocator, PageTableOps};

/// Victim selection strategy after clean-page reclamation is exhausted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VictimSelection {
    /// Never terminate a process; reject the allocation instead.
    Never,
    /// Terminate only a process currently over its configured limits; choose largest overage,
    /// then largest resident count, then smallest pid.
    OverLimit,
    /// Prefer an over-limit process as above; if none, choose the largest resident process
    /// with at least `min_victim_pages` resident pages (tie: smallest pid).
    OverLimitThenLargestResident,
}

/// Tunable OOM policy. Defaults match the existing low-watermark reclamation batch size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OomPolicy {
    pub reclaim_target_pages: usize,
    pub max_reclaim_rounds: usize,
    pub victim_selection: VictimSelection,
    pub min_victim_pages: usize,
}

impl Default for OomPolicy {
    fn default() -> Self {
        Self {
            reclaim_target_pages: 256,
            max_reclaim_rounds: 4,
            victim_selection: VictimSelection::OverLimit,
            min_victim_pages: 1,
        }
    }
}

/// Hook implemented by an address space (or a multi-process fanout in Wave 2b).
pub trait CleanPageReclaimer {
    /// Reclaim up to `target_pages` clean RO file pages, freeing frames through `alloc`.
    /// Returns the number of frames actually freed; must never evict non-clean pages.
    fn reclaim_clean_pages(&mut self, alloc: &mut dyn FrameAllocator, target_pages: usize)
        -> usize;
}

impl<P: PageTableOps> CleanPageReclaimer for AddressSpace<P> {
    fn reclaim_clean_pages(
        &mut self,
        mut alloc: &mut dyn FrameAllocator,
        target_pages: usize,
    ) -> usize {
        self.reclaim_clean_file_pages(&mut alloc, target_pages)
    }
}

/// Multi-address-space fanout reclaimer: asks each member reclaimer in order until
/// `target_pages` have been freed, skipping members with no clean pages.
///
/// Wave 2b builds one `ProcessReclaimer` per registered user process and drives this
/// fanout from the global OOM path; host tests exercise it over several mock spaces.
pub struct FanoutReclaimer<'a> {
    members: Vec<&'a mut dyn CleanPageReclaimer>,
}

impl<'a> FanoutReclaimer<'a> {
    pub fn new(members: Vec<&'a mut dyn CleanPageReclaimer>) -> Self {
        Self { members }
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
}

impl CleanPageReclaimer for FanoutReclaimer<'_> {
    fn reclaim_clean_pages(
        &mut self,
        alloc: &mut dyn FrameAllocator,
        target_pages: usize,
    ) -> usize {
        let mut total = 0usize;
        for member in self.members.iter_mut() {
            if total >= target_pages {
                break;
            }
            let remaining = target_pages - total;
            let freed = member.reclaim_clean_pages(alloc, remaining);
            if freed == 0 {
                // A member with no reclaimable clean pages must not cause a spin; continue
                // to later members, but stop when none can make progress.
                continue;
            }
            total = total.saturating_add(freed);
        }
        total
    }
}

/// Hook implemented by the process/scheduler layer to terminate an OOM victim.
pub trait OomVictimTerminator {
    /// Terminate `victim` and release its frames through `alloc`. Returns true if the victim
    /// was terminated/released (so the caller may retry allocation).
    fn terminate_victim(&mut self, alloc: &mut dyn FrameAllocator, victim: ProcessId) -> bool;
}

/// No-op reclaimer/terminator used by callers/tests that only want allocation failure checks.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopReclaimer;

impl CleanPageReclaimer for NoopReclaimer {
    fn reclaim_clean_pages(
        &mut self,
        _alloc: &mut dyn FrameAllocator,
        _target_pages: usize,
    ) -> usize {
        0
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopTerminator;

impl OomVictimTerminator for NoopTerminator {
    fn terminate_victim(&mut self, _alloc: &mut dyn FrameAllocator, _victim: ProcessId) -> bool {
        false
    }
}

/// Outcome of one OOM-aware allocation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OomAllocation {
    pub frame_pa: Option<u64>,
    pub reclaimed_pages: usize,
    pub reclaim_rounds: usize,
    pub terminated_victim: Option<ProcessId>,
}

impl OomAllocation {
    pub const fn succeeded(&self) -> bool {
        self.frame_pa.is_some()
    }

    /// `Ok(pa)` on success, `Err(-ENOMEM)` on final rejection.
    pub const fn into_result(self) -> Result<u64, i32> {
        match self.frame_pa {
            Some(pa) => Ok(pa),
            None => Err(-errno::ENOMEM),
        }
    }
}

impl OomPolicy {
    /// Proactive low-watermark behavior used before a fault allocates: reclaim one batch when
    /// free frames are strictly below the watermark; otherwise do nothing.
    pub const fn proactive_reclaim_target(
        &self,
        free_frames: usize,
        low_watermark_frames: usize,
    ) -> usize {
        if free_frames < low_watermark_frames {
            self.reclaim_target_pages
        } else {
            0
        }
    }

    /// Deterministic victim selection over the global account table.
    pub fn select_victim(
        &self,
        accounts: &BTreeMap<ProcessId, ProcessAccount>,
    ) -> Option<ProcessId> {
        if self.victim_selection == VictimSelection::Never {
            return None;
        }
        let mut over: Option<(ProcessId, usize, usize)> = None;
        for (&pid, account) in accounts {
            if account.check_limits().is_ok() {
                continue;
            }
            let overage = account.over_limit_pages();
            let resident = account.usage.resident_pages;
            let better = match over {
                None => true,
                Some((best_pid, best_over, best_res)) => {
                    (overage, resident) > (best_over, best_res)
                        || ((overage, resident) == (best_over, best_res) && pid < best_pid)
                }
            };
            if better {
                over = Some((pid, overage, resident));
            }
        }
        if let Some((pid, _, _)) = over {
            return Some(pid);
        }
        if self.victim_selection != VictimSelection::OverLimitThenLargestResident {
            return None;
        }
        let min_pages = self.min_victim_pages.max(1);
        let mut best: Option<(ProcessId, usize)> = None;
        for (&pid, account) in accounts {
            let resident = account.usage.resident_pages;
            if resident < min_pages {
                continue;
            }
            let better = match best {
                None => true,
                Some((best_pid, best_res)) => {
                    resident > best_res || (resident == best_res && pid < best_pid)
                }
            };
            if better {
                best = Some((pid, resident));
            }
        }
        best.map(|(pid, _)| pid)
    }

    /// Attempt one frame allocation with reclaim-then-terminate fallback.
    pub fn allocate_frame(
        &self,
        alloc: &mut dyn FrameAllocator,
        reclaimer: &mut dyn CleanPageReclaimer,
        terminator: &mut dyn OomVictimTerminator,
        accounts: &BTreeMap<ProcessId, ProcessAccount>,
    ) -> OomAllocation {
        let mut outcome = OomAllocation {
            frame_pa: None,
            reclaimed_pages: 0,
            reclaim_rounds: 0,
            terminated_victim: None,
        };

        if let Some(pa) = alloc.alloc_zeroed_frame() {
            outcome.frame_pa = Some(pa);
            return outcome;
        }

        if self.reclaim_target_pages != 0 {
            for _ in 0..self.max_reclaim_rounds {
                let freed = reclaimer.reclaim_clean_pages(alloc, self.reclaim_target_pages);
                outcome.reclaim_rounds += 1;
                outcome.reclaimed_pages = outcome.reclaimed_pages.saturating_add(freed);
                if freed == 0 {
                    break;
                }
                if let Some(pa) = alloc.alloc_zeroed_frame() {
                    outcome.frame_pa = Some(pa);
                    return outcome;
                }
            }
        }

        if let Some(victim) = self.select_victim(accounts) {
            if terminator.terminate_victim(alloc, victim) {
                outcome.terminated_victim = Some(victim);
                if let Some(pa) = alloc.alloc_zeroed_frame() {
                    outcome.frame_pa = Some(pa);
                    return outcome;
                }
            }
        }
        outcome
    }
}
