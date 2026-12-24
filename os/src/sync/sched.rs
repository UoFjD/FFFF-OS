//! Scheduler-side wait bookkeeping shared by the kernel wait parker and host
//! tests.
//!
//! A [`WaitState`] belongs to one task/thread and is mutated only while the
//! scheduler lock (or the mock scheduler's lock in host tests) is held.  It
//! keeps three pieces of state:
//!
//! * `active_token` — generation-tagged [`WaiterToken`] issued at the start of
//!   one `wait_events` invocation.  Wakeups for older tokens are ignored, so a
//!   delayed `scheduler.wake(token)` cannot hit a later, unrelated wait (ABA).
//! * `blocked` — the current parked wait (registration id + absolute deadline).
//!   `park` only sleeps after this is installed under the scheduler lock.
//! * `latch` — a wake/cancel/timeout outcome latched before the task actually
//!   sleeps (or after it was woken).  This closes the register→park window
//!   where an IRQ/notifier wakes the token before `park` blocks.
//!
//! `wake(token)` is callable from IRQ/notifier context: it never sleeps and
//! reports whether the target was currently blocked (so the scheduler must
//! make it runnable) or merely latched (no state transition needed).

use super::events::{Deadline, ParkOutcome};
use super::wait::{WaiterId, WaiterToken};

/// Low 32 bits hold the task/thread id; high 32 bits hold the wait generation.
pub const WAIT_TID_BITS: u32 = 32;
pub const WAIT_TID_MASK: u64 = (1u64 << WAIT_TID_BITS) - 1;

/// Pack a task id and wait generation into a [`WaiterToken`].
pub const fn make_wait_token(tid: u64, generation: u32) -> WaiterToken {
    (((generation as u64) << WAIT_TID_BITS) | (tid & WAIT_TID_MASK)) as WaiterToken
}

/// Split a [`WaiterToken`] into `(tid, generation)`.
pub const fn split_wait_token(token: WaiterToken) -> (u64, u32) {
    let token = token as u64;
    (token & WAIT_TID_MASK, (token >> WAIT_TID_BITS) as u32)
}

/// Effect of waking a token under the scheduler lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeEffect {
    /// Token generation is stale (or the task no longer exists): ignore.
    Ignored,
    /// The token was not currently parked; the outcome was latched for the
    /// upcoming `park` call.
    Latched,
    /// The token was parked and has been detached; the scheduler must make
    /// the task runnable.
    Unblocked,
}

#[derive(Clone, Copy, Debug)]
struct WaitBlock {
    waiter_id: WaiterId,
    deadline: Deadline,
}

/// Per-task wait/park state (see module docs).
#[derive(Clone, Copy, Debug)]
pub struct WaitState {
    tid: u64,
    generation: u32,
    active_token: Option<WaiterToken>,
    latch: Option<ParkOutcome>,
    blocked: Option<WaitBlock>,
}

impl WaitState {
    pub const fn new(tid: u64) -> Self {
        Self {
            tid,
            generation: 0,
            active_token: None,
            latch: None,
            blocked: None,
        }
    }

    pub const fn tid(&self) -> u64 {
        self.tid
    }

    pub const fn active_token(&self) -> Option<WaiterToken> {
        self.active_token
    }

    pub const fn is_blocked(&self) -> bool {
        self.blocked.is_some()
    }

    pub fn blocked_waiter(&self) -> Option<(WaiterId, Deadline)> {
        self.blocked.map(|b| (b.waiter_id, b.deadline))
    }

    /// Begin one `wait_events` invocation and return its generation-tagged
    /// token.  Any latch left over from an earlier wait is discarded; wakeups
    /// carrying an older generation are ignored by [`Self::wake`].
    pub fn issue_token(&mut self) -> WaiterToken {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        let token = make_wait_token(self.tid, self.generation);
        self.active_token = Some(token);
        self.latch = None;
        self.blocked = None;
        token
    }

    /// Forget the current wait token after `wait_events` returns.
    pub fn finish(&mut self, token: WaiterToken) {
        if self.active_token == Some(token) {
            self.active_token = None;
            self.latch = None;
            self.blocked = None;
        }
    }

    /// Decide what `park` should do, under the scheduler lock.
    ///
    /// Returns `Some(outcome)` if the task must not sleep (a wake/cancel/
    /// timeout outcome is already latched), or `None` after installing the
    /// blocked registration so the caller can context-switch.
    pub fn decide_park(
        &mut self,
        token: WaiterToken,
        waiter_id: WaiterId,
        deadline: Deadline,
        now: u64,
        canceled: bool,
    ) -> Option<ParkOutcome> {
        if self.active_token != Some(token) {
            return Some(ParkOutcome::Canceled);
        }
        if let Some(outcome) = self.latch.take() {
            self.blocked = None;
            return Some(outcome);
        }
        if canceled {
            self.blocked = None;
            return Some(ParkOutcome::Canceled);
        }
        if deadline.is_expired(now) {
            self.blocked = None;
            return Some(ParkOutcome::TimedOut);
        }
        self.blocked = Some(WaitBlock {
            waiter_id,
            deadline,
        });
        None
    }

    /// Latch/wake a token (callable from IRQ/notifier context while holding
    /// the scheduler lock).
    pub fn wake(&mut self, token: WaiterToken, outcome: ParkOutcome) -> WakeEffect {
        if self.active_token != Some(token) {
            return WakeEffect::Ignored;
        }
        if self.blocked.take().is_some() {
            self.latch = Some(outcome);
            WakeEffect::Unblocked
        } else {
            if self.latch.is_none() {
                self.latch = Some(outcome);
            }
            WakeEffect::Latched
        }
    }

    /// Cancel/kill an active wait.  Returns `true` if the task was parked and
    /// therefore must be made runnable by the scheduler.
    pub fn cancel(&mut self) -> bool {
        if self.active_token.is_none() {
            return false;
        }
        if self.blocked.take().is_some() {
            self.latch = Some(ParkOutcome::Canceled);
            true
        } else {
            if self.latch.is_none() {
                self.latch = Some(ParkOutcome::Canceled);
            }
            false
        }
    }

    /// Expire the parked deadline if due.  Returns `true` when the task was
    /// parked and must be made runnable.
    pub fn timeout_if_due(&mut self, now: u64) -> bool {
        let Some(block) = self.blocked else {
            return false;
        };
        if !block.deadline.is_expired(now) {
            return false;
        }
        self.blocked = None;
        self.latch = Some(ParkOutcome::TimedOut);
        true
    }

    /// True if a wake/cancel/timeout outcome is currently latched.
    pub const fn has_latched_wake(&self) -> bool {
        self.latch.is_some()
    }

    /// Consume a latched outcome (used by host tests / diagnostics).
    pub fn take_latch(&mut self) -> Option<ParkOutcome> {
        self.latch.take()
    }
}
