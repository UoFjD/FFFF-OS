//! Per-process and global memory / VMA / FD accounting and limits
//!.
//!
//! Design boundary:
//! - [`ResourceUsage`] mirrors the live `VmUsage` counters of one [`AddressSpace`] and adds
//!   VMA / FD counts and a resident high-water mark. Its invariants are checked by tests so
//!   accounting stays consistent with Sv39/Buddy residency (one resident page == one live
//!   frame owned by the page table).
//! - [`MemoryLimits`] is a pure admission policy: check before allocating or inserting; a
//!   rejected fault/insert must leave the allocator, page table and VMA map untouched.
//! - [`ProcessAccount`] pairs limits with usage for one process; [`GlobalMemoryAccount`]
//!   aggregates all registered processes and tracks system frame pressure. Wave 2b wires
//!   these to `ProcessInner`/`FdTable` and the scheduler; this module does not touch them.

#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::errno;
use crate::mm::vm::{
    AddressSpace, BackingKind, FaultAdmission, FrameAllocator, PageTableOps, VmUsage, Vma,
};

pub type ProcessId = u64;

/// Reserved low-watermark fraction/cap matching SPEC §5.2 (~24 MiB on 512 MiB).
pub const LOW_WATERMARK_NUM: usize = 3;
pub const LOW_WATERMARK_DEN: usize = 64;
pub const LOW_WATERMARK_CAP_PAGES: usize = 6144;

/// Default clean-page reclaim watermark: 3/64 of total frames capped at 6144 pages (24 MiB).
pub fn default_low_watermark_frames(total_frames: usize) -> usize {
    total_frames
        .saturating_mul(LOW_WATERMARK_NUM)
        .checked_div(LOW_WATERMARK_DEN)
        .unwrap_or(0)
        .min(LOW_WATERMARK_CAP_PAGES)
}

/// Accounting snapshot for one address space / process.
///
/// Page fields mirror [`VmUsage`] exactly:
/// `resident_pages == anon_resident_pages + file_resident_pages + shared_resident_pages`
/// `file_resident_pages == clean_file_pages + private_dirty_file_pages`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub resident_pages: usize,
    pub anon_resident_pages: usize,
    pub file_resident_pages: usize,
    pub clean_file_pages: usize,
    pub private_dirty_file_pages: usize,
    pub shared_resident_pages: usize,
    pub vma_count: usize,
    pub fd_count: usize,
    pub peak_resident_pages: usize,
    pub file_faults: u64,
    pub reclaimed_file_pages: u64,
}

impl ResourceUsage {
    /// Build a snapshot from the VM counters plus externally tracked VMA/FD counts.
    pub fn from_vm_usage(vm: &VmUsage, vma_count: usize, fd_count: usize) -> Self {
        Self {
            resident_pages: vm.resident_pages,
            anon_resident_pages: vm.anon_resident_pages,
            file_resident_pages: vm.file_resident_pages,
            clean_file_pages: vm.clean_file_pages,
            private_dirty_file_pages: vm.private_dirty_file_pages,
            shared_resident_pages: vm.shared_resident_pages,
            vma_count,
            fd_count,
            peak_resident_pages: vm.resident_pages,
            file_faults: vm.file_faults,
            reclaimed_file_pages: vm.reclaimed_file_pages,
        }
    }

    pub fn from_space<P: PageTableOps>(space: &AddressSpace<P>, fd_count: usize) -> Self {
        Self::from_vm_usage(&space.usage, space.areas.len(), fd_count)
    }

    /// True when page totals are internally consistent.
    pub fn invariant_holds(&self) -> bool {
        let accounted = self
            .anon_resident_pages
            .saturating_add(self.file_resident_pages)
            .saturating_add(self.shared_resident_pages);
        let file_accounted = self
            .clean_file_pages
            .saturating_add(self.private_dirty_file_pages);
        self.resident_pages == accounted
            && self.file_resident_pages == file_accounted
            && self.peak_resident_pages >= self.resident_pages
    }

    /// Returns true if the page fields match `vm` and `vma_count` exactly.
    pub fn matches_vm_usage(&self, vm: &VmUsage, vma_count: usize) -> bool {
        self.resident_pages == vm.resident_pages
            && self.anon_resident_pages == vm.anon_resident_pages
            && self.file_resident_pages == vm.file_resident_pages
            && self.clean_file_pages == vm.clean_file_pages
            && self.private_dirty_file_pages == vm.private_dirty_file_pages
            && self.shared_resident_pages == vm.shared_resident_pages
            && self.vma_count == vma_count
            && self.file_faults == vm.file_faults
            && self.reclaimed_file_pages == vm.reclaimed_file_pages
    }

    pub fn reclaimable_clean_pages(&self) -> usize {
        self.clean_file_pages
    }

    pub fn total_frames_held(&self) -> usize {
        self.resident_pages
    }
}

/// Aggregate usage across all processes; recomputed from per-process accounts so it cannot
/// drift from individual snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlobalUsage {
    pub process_count: usize,
    pub resident_pages: usize,
    pub anon_resident_pages: usize,
    pub file_resident_pages: usize,
    pub clean_file_pages: usize,
    pub private_dirty_file_pages: usize,
    pub shared_resident_pages: usize,
    pub vma_count: usize,
    pub fd_count: usize,
    pub file_faults: u64,
    pub reclaimed_file_pages: u64,
}

impl GlobalUsage {
    pub fn invariant_holds(&self) -> bool {
        let accounted = self
            .anon_resident_pages
            .saturating_add(self.file_resident_pages)
            .saturating_add(self.shared_resident_pages);
        let file_accounted = self
            .clean_file_pages
            .saturating_add(self.private_dirty_file_pages);
        self.resident_pages == accounted && self.file_resident_pages == file_accounted
    }
}

/// Kind of resource controlled by [`MemoryLimits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    ResidentPages,
    AnonPages,
    FilePages,
    CleanFilePages,
    PrivateDirtyFilePages,
    SharedPages,
    Vmas,
    Fds,
}

impl ResourceKind {
    pub const fn errno(self) -> i32 {
        match self {
            ResourceKind::Fds => -errno::EMFILE,
            _ => -errno::ENOMEM,
        }
    }
}

/// Details of a rejected admission check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitExceeded {
    pub kind: ResourceKind,
    pub limit: usize,
    pub current: usize,
    pub requested: usize,
}

impl LimitExceeded {
    pub const fn errno(&self) -> i32 {
        self.kind.errno()
    }
}

/// Per-process resource limits. `None` means unlimited; limits are checked before allocation
/// so rejected operations never allocate a frame, create a VMA or install an FD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryLimits {
    pub max_resident_pages: Option<usize>,
    pub max_anon_pages: Option<usize>,
    pub max_file_pages: Option<usize>,
    pub max_clean_file_pages: Option<usize>,
    pub max_private_dirty_pages: Option<usize>,
    pub max_shared_pages: Option<usize>,
    pub max_vmas: Option<usize>,
    pub max_fds: Option<usize>,
}

#[inline]
fn check_limit(
    kind: ResourceKind,
    limit: Option<usize>,
    current: usize,
    add: usize,
) -> Result<(), LimitExceeded> {
    let Some(limit) = limit else {
        return Ok(());
    };
    let requested = current.checked_add(add).unwrap_or(usize::MAX);
    if requested > limit {
        return Err(LimitExceeded {
            kind,
            limit,
            current,
            requested,
        });
    }
    Ok(())
}

impl MemoryLimits {
    pub fn unlimited() -> Self {
        Self::default()
    }

    fn current_for(kind: ResourceKind, usage: &ResourceUsage) -> usize {
        match kind {
            ResourceKind::ResidentPages => usage.resident_pages,
            ResourceKind::AnonPages => usage.anon_resident_pages,
            ResourceKind::FilePages => usage.file_resident_pages,
            ResourceKind::CleanFilePages => usage.clean_file_pages,
            ResourceKind::PrivateDirtyFilePages => usage.private_dirty_file_pages,
            ResourceKind::SharedPages => usage.shared_resident_pages,
            ResourceKind::Vmas => usage.vma_count,
            ResourceKind::Fds => usage.fd_count,
        }
    }

    fn limit_for(&self, kind: ResourceKind) -> Option<usize> {
        match kind {
            ResourceKind::ResidentPages => self.max_resident_pages,
            ResourceKind::AnonPages => self.max_anon_pages,
            ResourceKind::FilePages => self.max_file_pages,
            ResourceKind::CleanFilePages => self.max_clean_file_pages,
            ResourceKind::PrivateDirtyFilePages => self.max_private_dirty_pages,
            ResourceKind::SharedPages => self.max_shared_pages,
            ResourceKind::Vmas => self.max_vmas,
            ResourceKind::Fds => self.max_fds,
        }
    }

    /// Check whether `add` more of `kind` would fit under the limit.
    pub fn check_add(
        &self,
        kind: ResourceKind,
        usage: &ResourceUsage,
        add: usize,
    ) -> Result<(), LimitExceeded> {
        let current = Self::current_for(kind, usage);
        check_limit(kind, self.limit_for(kind), current, add)
    }

    /// Check the whole current snapshot against every configured limit.
    pub fn check_usage(&self, usage: &ResourceUsage) -> Result<(), LimitExceeded> {
        self.check_add(ResourceKind::ResidentPages, usage, 0)?;
        self.check_add(ResourceKind::AnonPages, usage, 0)?;
        self.check_add(ResourceKind::FilePages, usage, 0)?;
        self.check_add(ResourceKind::CleanFilePages, usage, 0)?;
        self.check_add(ResourceKind::PrivateDirtyFilePages, usage, 0)?;
        self.check_add(ResourceKind::SharedPages, usage, 0)?;
        self.check_add(ResourceKind::Vmas, usage, 0)?;
        self.check_add(ResourceKind::Fds, usage, 0)?;
        Ok(())
    }

    /// Fault admission: enforce `max_resident_pages` and the backing-specific page limit
    /// without allocating anything. Used by `AddressSpace::handle_fault_admitted`.
    pub fn admit_fault_usage(
        &self,
        usage: &VmUsage,
        vma_count: usize,
        vma: &Vma,
    ) -> Result<(), LimitExceeded> {
        let snapshot = ResourceUsage::from_vm_usage(usage, vma_count, 0);
        self.check_add(ResourceKind::ResidentPages, &snapshot, 1)?;
        let shared = vma.backing.is_shared()
            || matches!(vma.kind(), BackingKind::Shared | BackingKind::Device);
        if shared {
            self.check_add(ResourceKind::SharedPages, &snapshot, 1)?;
            return Ok(());
        }
        match vma.kind() {
            BackingKind::Anon => self.check_add(ResourceKind::AnonPages, &snapshot, 1),
            BackingKind::File => {
                self.check_add(ResourceKind::FilePages, &snapshot, 1)?;
                if vma.is_clean_file() {
                    self.check_add(ResourceKind::CleanFilePages, &snapshot, 1)?;
                } else {
                    self.check_add(ResourceKind::PrivateDirtyFilePages, &snapshot, 1)?;
                }
                Ok(())
            }
            BackingKind::Shared | BackingKind::Device => {
                self.check_add(ResourceKind::SharedPages, &snapshot, 1)
            }
        }
    }
}

impl FaultAdmission for MemoryLimits {
    fn admit_fault(&mut self, usage: &VmUsage, vma_count: usize, vma: &Vma) -> Result<(), i32> {
        self.admit_fault_usage(usage, vma_count, vma)
            .map_err(|e| e.errno())
    }
}

/// Per-process account: limits plus the latest synchronized usage snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessAccount {
    pub pid: ProcessId,
    pub usage: ResourceUsage,
    pub limits: MemoryLimits,
}

impl ProcessAccount {
    pub fn new(pid: ProcessId, limits: MemoryLimits) -> Self {
        Self {
            pid,
            usage: ResourceUsage::default(),
            limits,
        }
    }

    pub fn check_limits(&self) -> Result<(), LimitExceeded> {
        self.limits.check_usage(&self.usage)
    }

    pub fn check_add(&self, kind: ResourceKind, add: usize) -> Result<(), LimitExceeded> {
        self.limits.check_add(kind, &self.usage, add)
    }

    /// Check and commit an incremental VMA/FD/resource count (pages are normally committed by
    /// synchronizing from `AddressSpace`, which already owns the residency state).
    pub fn commit_add(&mut self, kind: ResourceKind, add: usize) -> Result<(), LimitExceeded> {
        self.check_add(kind, add)?;
        match kind {
            ResourceKind::ResidentPages => {
                self.usage.resident_pages = self.usage.resident_pages.saturating_add(add);
                if self.usage.resident_pages > self.usage.peak_resident_pages {
                    self.usage.peak_resident_pages = self.usage.resident_pages;
                }
            }
            ResourceKind::AnonPages => {
                self.usage.anon_resident_pages = self.usage.anon_resident_pages.saturating_add(add)
            }
            ResourceKind::FilePages => {
                self.usage.file_resident_pages = self.usage.file_resident_pages.saturating_add(add)
            }
            ResourceKind::CleanFilePages => {
                self.usage.clean_file_pages = self.usage.clean_file_pages.saturating_add(add)
            }
            ResourceKind::PrivateDirtyFilePages => {
                self.usage.private_dirty_file_pages =
                    self.usage.private_dirty_file_pages.saturating_add(add)
            }
            ResourceKind::SharedPages => {
                self.usage.shared_resident_pages =
                    self.usage.shared_resident_pages.saturating_add(add)
            }
            ResourceKind::Vmas => self.usage.vma_count = self.usage.vma_count.saturating_add(add),
            ResourceKind::Fds => self.usage.fd_count = self.usage.fd_count.saturating_add(add),
        }
        Ok(())
    }

    /// Synchronize from a live `AddressSpace` and `fd_count`, preserving the peak watermark.
    pub fn sync_from_space<P: PageTableOps>(&mut self, space: &AddressSpace<P>, fd_count: usize) {
        let mut next = ResourceUsage::from_space(space, fd_count);
        next.peak_resident_pages = next.peak_resident_pages.max(self.usage.peak_resident_pages);
        self.usage = next;
    }

    /// Replace the snapshot while preserving the resident peak watermark.
    pub fn set_usage(&mut self, usage: ResourceUsage) {
        let peak = usage
            .peak_resident_pages
            .max(usage.resident_pages)
            .max(self.usage.peak_resident_pages);
        self.usage = ResourceUsage {
            peak_resident_pages: peak,
            ..usage
        };
    }

    pub fn set_fd_count(&mut self, fd_count: usize) {
        self.usage.fd_count = fd_count;
    }

    /// Return the largest page-limit excess (0 if within limits or only VMA/FD limits exceeded).
    pub fn over_limit_pages(&self) -> usize {
        let excess = |limit: Option<usize>, current: usize| -> usize {
            limit.map_or(0, |limit| current.saturating_sub(limit))
        };
        [
            excess(self.limits.max_resident_pages, self.usage.resident_pages),
            excess(self.limits.max_anon_pages, self.usage.anon_resident_pages),
            excess(self.limits.max_file_pages, self.usage.file_resident_pages),
            excess(
                self.limits.max_clean_file_pages,
                self.usage.clean_file_pages,
            ),
            excess(
                self.limits.max_private_dirty_pages,
                self.usage.private_dirty_file_pages,
            ),
            excess(
                self.limits.max_shared_pages,
                self.usage.shared_resident_pages,
            ),
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }
}

/// Global account aggregating per-process snapshots and system frame pressure.
#[derive(Clone, Debug)]
pub struct GlobalMemoryAccount {
    pub total_frames: usize,
    pub free_frames: usize,
    pub low_watermark_frames: usize,
    accounts: BTreeMap<ProcessId, ProcessAccount>,
}

impl GlobalMemoryAccount {
    pub fn new(total_frames: usize, free_frames: usize) -> Self {
        let free_frames = free_frames.min(total_frames);
        Self {
            total_frames,
            free_frames,
            low_watermark_frames: default_low_watermark_frames(total_frames),
            accounts: BTreeMap::new(),
        }
    }

    pub fn with_low_watermark(mut self, low_watermark_frames: usize) -> Self {
        self.low_watermark_frames = low_watermark_frames.min(self.total_frames);
        self
    }

    pub fn set_frame_stats(&mut self, total_frames: usize, free_frames: usize) {
        self.total_frames = total_frames;
        self.free_frames = free_frames.min(total_frames);
    }

    pub fn update_free_frames(&mut self, free_frames: usize) {
        self.free_frames = free_frames.min(self.total_frames);
    }

    pub fn free_above_low_watermark(&self) -> usize {
        self.free_frames.saturating_sub(self.low_watermark_frames)
    }

    pub fn under_pressure(&self) -> bool {
        self.free_frames < self.low_watermark_frames
    }

    /// Replace the whole per-process table (used by lazy OOM snapshots).
    pub fn replace_accounts(&mut self, accounts: BTreeMap<ProcessId, ProcessAccount>) {
        self.accounts = accounts;
    }

    /// Register or replace a process account; returns any previous account.
    pub fn register_process(
        &mut self,
        pid: ProcessId,
        limits: MemoryLimits,
    ) -> Option<ProcessAccount> {
        self.accounts.insert(pid, ProcessAccount::new(pid, limits))
    }

    pub fn remove_process(&mut self, pid: ProcessId) -> Option<ProcessAccount> {
        self.accounts.remove(&pid)
    }

    pub fn process_ids(&self) -> Vec<ProcessId> {
        self.accounts.keys().copied().collect()
    }

    pub fn account(&self, pid: ProcessId) -> Option<&ProcessAccount> {
        self.accounts.get(&pid)
    }

    pub fn account_mut(&mut self, pid: ProcessId) -> Option<&mut ProcessAccount> {
        self.accounts.get_mut(&pid)
    }

    pub fn accounts(&self) -> &BTreeMap<ProcessId, ProcessAccount> {
        &self.accounts
    }

    /// Update an existing process account from its live address space.
    pub fn sync_process_from_space<P: PageTableOps>(
        &mut self,
        pid: ProcessId,
        space: &AddressSpace<P>,
        fd_count: usize,
    ) -> bool {
        match self.accounts.get_mut(&pid) {
            Some(account) => {
                account.sync_from_space(space, fd_count);
                true
            }
            None => false,
        }
    }

    /// Recompute the global aggregate from per-process snapshots.
    pub fn global_usage(&self) -> GlobalUsage {
        let mut g = GlobalUsage {
            process_count: self.accounts.len(),
            ..GlobalUsage::default()
        };
        for account in self.accounts.values() {
            let u = &account.usage;
            g.resident_pages = g.resident_pages.saturating_add(u.resident_pages);
            g.anon_resident_pages = g.anon_resident_pages.saturating_add(u.anon_resident_pages);
            g.file_resident_pages = g.file_resident_pages.saturating_add(u.file_resident_pages);
            g.clean_file_pages = g.clean_file_pages.saturating_add(u.clean_file_pages);
            g.private_dirty_file_pages = g
                .private_dirty_file_pages
                .saturating_add(u.private_dirty_file_pages);
            g.shared_resident_pages = g
                .shared_resident_pages
                .saturating_add(u.shared_resident_pages);
            g.vma_count = g.vma_count.saturating_add(u.vma_count);
            g.fd_count = g.fd_count.saturating_add(u.fd_count);
            g.file_faults = g.file_faults.saturating_add(u.file_faults);
            g.reclaimed_file_pages = g
                .reclaimed_file_pages
                .saturating_add(u.reclaimed_file_pages);
        }
        g
    }

    pub fn reclaimable_clean_pages(&self) -> usize {
        self.accounts
            .values()
            .map(|a| a.usage.clean_file_pages)
            .fold(0usize, |acc, v| acc.saturating_add(v))
    }

    pub fn over_limit_processes(&self) -> Vec<ProcessId> {
        self.accounts
            .iter()
            .filter(|(_, account)| account.check_limits().is_err())
            .map(|(&pid, _)| pid)
            .collect()
    }
}

/// Convenience adapters so Wave 2b can enforce limits at `AddressSpace` entry points without
/// duplicating the pre-check-then-mutate pattern.
impl<P: PageTableOps> AddressSpace<P> {
    /// Snapshot accounting for this address space plus its externally tracked FD count.
    pub fn resource_usage(&self, fd_count: usize) -> ResourceUsage {
        ResourceUsage::from_space(self, fd_count)
    }

    /// Create an anonymous VMA only if `limits.max_vmas` admits one more VMA.
    pub fn map_anon_limited(
        &mut self,
        hint: u64,
        len: u64,
        flags: u64,
        limits: &MemoryLimits,
    ) -> Result<u64, i32> {
        let usage = ResourceUsage::from_space(self, 0);
        limits
            .check_add(ResourceKind::Vmas, &usage, 1)
            .map_err(|e| e.errno())?;
        self.map_anon(hint, len, flags)
    }

    /// Create a private file VMA only if `limits.max_vmas` admits one more VMA.
    pub fn map_file_limited(
        &mut self,
        hint: u64,
        len: u64,
        flags: u64,
        file_id: u64,
        file_off: u64,
        file_bytes: u64,
        writable_private: bool,
        limits: &MemoryLimits,
    ) -> Result<u64, i32> {
        let usage = ResourceUsage::from_space(self, 0);
        limits
            .check_add(ResourceKind::Vmas, &usage, 1)
            .map_err(|e| e.errno())?;
        self.map_file(
            hint,
            len,
            flags,
            file_id,
            file_off,
            file_bytes,
            writable_private,
        )
    }

    /// Fault with limit admission from `MemoryLimits` (checked before any frame allocation).
    pub fn handle_fault_limited(
        &mut self,
        fault_va: u64,
        is_write: bool,
        is_exec: bool,
        alloc: &mut impl FrameAllocator,
        limits: &mut MemoryLimits,
    ) -> crate::mm::vm::FaultResolution {
        self.handle_fault_admitted(fault_va, is_write, is_exec, alloc, limits)
    }
}
