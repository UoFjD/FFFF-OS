//! Process virtual address space, VMA and backing abstraction.
//!
//! This module is the clean Step 0 boundary used to replace the flat VMA vectors in
//! `task::ProcessInner` incrementally:
//!
//! - [`VirtRange`] — page-aligned canonical user ranges with checked arithmetic.
//! - [`VmBacking`] / [`AnonBacking`] / [`FileBacking`] — lazy zero anonymous memory and
//!   demand-paged file mappings, distinguishing clean reclaimable RO file pages from
//!   private dirty file pages.
//! - [`PageTableOps`] / [`FrameAllocator`] — mapping operations and frame ownership with
//!   [`MockPageTable`]/[`MockFrameAllocator`] host implementations and Sv39/Buddy adapters.
//! - [`AddressSpace`] — `BTreeMap<u64, Vma>` keyed by VMA start with resident/clean-file accounting,
//!   partial `munmap` splitting, `mprotect`, `madvise`, and the two-phase file-fault protocol.
//!
//! File-fault protocol invariant (preserved from the M1/M2/M3 task implementation):
//! 1. Under the process/VM lock, [`AddressSpace::handle_fault`] classifies the VMA and
//!    returns [`FaultResolution::AsyncFile`] with a [`FileFaultRequest`] carrying `vma_gen`.
//! 2. The caller releases the VM lock and performs PageFS/NBD I/O.
//! 3. Under the lock again, [`AddressSpace::complete_file_fault`] verifies `vma_gen` and the
//!    VMA identity before mapping. Any VMA mutation bumps `vma_gen`, so stale completions
//!    fail with `-EAGAIN` and free their frame without touching the page table or accounting.
//!
//! No VMO/COW snapshot tree is implemented here.

#![allow(dead_code)]

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::bsp::{PAGE_SIZE, USER_MMAP_BASE, USER_MMAP_END, USER_VA_MAX};
use crate::errno;
pub use crate::mm::sv39::{PTE_R, PTE_U, PTE_W, PTE_X};

pub const PAGE_BYTES: u64 = PAGE_SIZE as u64;
pub const PAGE_MASK: u64 = PAGE_BYTES - 1;
/// Exclusive upper bound for canonical Sv39 user virtual addresses.
pub const USER_VA_LIMIT: u64 = USER_VA_MAX + 1;

/// `ENOTSUP` (Linux value) used for explicitly unsupported file-mapping semantics.
pub const ENOTSUP: i32 = 95;

/// `msync(2)` flags (Linux values).
pub const MS_ASYNC: u32 = 1;
pub const MS_INVALIDATE: u32 = 2;
pub const MS_SYNC: u32 = 4;

const VMA_FLAG_MASK: u64 = PTE_R | PTE_W | PTE_X;
const LEAF_FLAG_MASK: u64 = PTE_R | PTE_W | PTE_X | PTE_U;

#[inline]
fn is_page_aligned(value: u64) -> bool {
    (value & PAGE_MASK) == 0
}

#[inline]
fn align_len(len: u64) -> Result<u64, i32> {
    if len == 0 {
        return Err(-errno::EINVAL);
    }
    let aligned = len.checked_add(PAGE_MASK).ok_or(-errno::ENOMEM)? & !PAGE_MASK;
    if aligned == 0 || aligned > USER_VA_LIMIT {
        return Err(-errno::ENOMEM);
    }
    Ok(aligned)
}

fn validate_vma_flags(flags: u64) -> Result<(), i32> {
    let prot = flags & VMA_FLAG_MASK;
    if prot == 0 || prot != flags || ((prot & PTE_W) != 0 && (prot & PTE_R) == 0) {
        return Err(-errno::EINVAL);
    }
    Ok(())
}

fn validate_leaf_flags(flags: u64) -> Result<(), i32> {
    let prot = flags & (PTE_R | PTE_W | PTE_X);
    if prot == 0 || ((prot & PTE_W) != 0 && (prot & PTE_R) == 0) || (flags & !LEAF_FLAG_MASK) != 0 {
        return Err(-errno::EINVAL);
    }
    Ok(())
}

/// Page-aligned canonical user virtual range `[start, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VirtRange {
    pub start: u64,
    pub end: u64,
}

impl VirtRange {
    pub fn new(start: u64, len: u64) -> Result<Self, i32> {
        if len == 0 || !is_page_aligned(start) || !is_page_aligned(len) {
            return Err(-errno::EINVAL);
        }
        let end = start.checked_add(len).ok_or(-errno::ENOMEM)?;
        if end > USER_VA_LIMIT {
            return Err(-errno::ENOMEM);
        }
        Ok(Self { start, end })
    }

    /// Build a range from a byte length, rounding the length up to whole pages.
    pub fn from_len(start: u64, len: u64) -> Result<Self, i32> {
        if !is_page_aligned(start) {
            return Err(-errno::EINVAL);
        }
        let aligned = align_len(len)?;
        Self::new(start, aligned)
    }

    #[inline]
    pub const fn len(&self) -> u64 {
        self.end - self.start
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }

    #[inline]
    pub const fn contains(&self, va: u64) -> bool {
        va >= self.start && va < self.end
    }

    #[inline]
    pub const fn overlaps(&self, other: &Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

/// One resolved leaf mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageMapping {
    pub pa: u64,
    pub flags: u64,
}

/// Physical frame allocation boundary (`FrameAllocator` trait, SPEC §10.5.6).
pub trait FrameAllocator {
    /// Allocate one zeroed 4 KiB frame and return its page-aligned physical address.
    fn alloc_zeroed_frame(&mut self) -> Option<u64>;
    /// Release a previously allocated 4 KiB frame. Returns an error on invalid/double free.
    fn free_frame(&mut self, pa: u64) -> Result<(), i32>;
}

/// Let `&mut dyn FrameAllocator` flow through generic helpers taking `&mut impl FrameAllocator`.
impl<T: FrameAllocator + ?Sized> FrameAllocator for &mut T {
    fn alloc_zeroed_frame(&mut self) -> Option<u64> {
        (**self).alloc_zeroed_frame()
    }

    fn free_frame(&mut self, pa: u64) -> Result<(), i32> {
        (**self).free_frame(pa)
    }
}

/// Page-table operations boundary (`PageTableOps` trait, SPEC §10.5.6).
///
/// Addresses are page-aligned canonical user VAs in `[0, USER_VA_LIMIT)` and physical
/// addresses are 4 KiB aligned. `flags` are Sv39 leaf PTE flags (including `U` on user
/// leaves) with `A`/`D` invariants enforced by concrete implementations.
///
/// `unmap` releases the leaf frame through `alloc` and returns the removed mapping.
pub trait PageTableOps {
    fn map(
        &mut self,
        va: u64,
        pa: u64,
        flags: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<(), i32>;
    fn unmap(
        &mut self,
        va: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<Option<PageMapping>, i32>;
    fn update(&mut self, va: u64, flags: u64) -> Result<PageMapping, i32>;
    fn query(&self, va: u64) -> Option<PageMapping>;
    fn walk(&self, visitor: &mut dyn FnMut(u64, PageMapping)) -> Result<(), i32>;

    /// Release every resident user mapping while keeping the page-table root usable.
    /// Used by multi-process OOM victim termination before the victim is scheduled out.
    fn release_all(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
        let mut vas = Vec::new();
        self.walk(&mut |va, _| vas.push(va))?;
        for va in vas {
            let _ = self.unmap(va, alloc)?;
        }
        Ok(())
    }

    /// Destroy all mappings and page-table storage (including the root if owned).
    fn destroy(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
        self.release_all(alloc)
    }
}

/// Host-test frame allocator with deterministic physical addresses and leak tracking.
#[derive(Clone, Debug)]
pub struct MockFrameAllocator {
    next_pa: u64,
    pub live: BTreeSet<u64>,
    pub alloc_attempts: usize,
    pub free_calls: usize,
    pub max_live: Option<usize>,
    pub fail_next_alloc: bool,
}

impl Default for MockFrameAllocator {
    fn default() -> Self {
        Self::new(0x1000_0000)
    }
}

impl MockFrameAllocator {
    pub fn new(base_pa: u64) -> Self {
        assert!(base_pa != 0 && is_page_aligned(base_pa));
        Self {
            next_pa: base_pa,
            live: BTreeSet::new(),
            alloc_attempts: 0,
            free_calls: 0,
            max_live: None,
            fail_next_alloc: false,
        }
    }

    pub fn with_limit(limit: usize) -> Self {
        let mut alloc = Self::default();
        alloc.max_live = Some(limit);
        alloc
    }

    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    pub fn is_live(&self, pa: u64) -> bool {
        self.live.contains(&pa)
    }
}

impl FrameAllocator for MockFrameAllocator {
    fn alloc_zeroed_frame(&mut self) -> Option<u64> {
        self.alloc_attempts += 1;
        if self.fail_next_alloc {
            self.fail_next_alloc = false;
            return None;
        }
        if let Some(limit) = self.max_live {
            if self.live.len() >= limit {
                return None;
            }
        }
        let pa = self.next_pa;
        self.next_pa = self.next_pa.checked_add(PAGE_BYTES)?;
        self.live.insert(pa);
        Some(pa)
    }

    fn free_frame(&mut self, pa: u64) -> Result<(), i32> {
        if pa == 0 || !is_page_aligned(pa) || !self.live.remove(&pa) {
            return Err(-errno::EINVAL);
        }
        self.free_calls += 1;
        Ok(())
    }
}

/// Host-test page table with injectable failures and call counters.
#[derive(Clone, Debug, Default)]
pub struct MockPageTable {
    pub entries: BTreeMap<u64, PageMapping>,
    pub map_calls: usize,
    pub unmap_calls: usize,
    pub update_calls: usize,
    pub walk_calls: core::cell::Cell<usize>,
    pub fail_next_map: bool,
    pub fail_next_unmap: bool,
    pub fail_next_update: bool,
    pub fail_next_walk: core::cell::Cell<bool>,
}

impl MockPageTable {
    pub fn walk_calls(&self) -> usize {
        self.walk_calls.get()
    }

    pub fn inject_walk_failure(&mut self) {
        self.fail_next_walk.set(true);
    }
}

fn validate_mock_map_args(va: u64, pa: u64, flags: u64) -> Result<(), i32> {
    if !is_page_aligned(va) || va > USER_VA_MAX || !is_page_aligned(pa) || pa == 0 {
        return Err(-errno::EINVAL);
    }
    validate_leaf_flags(flags)
}

impl PageTableOps for MockPageTable {
    fn map(
        &mut self,
        va: u64,
        pa: u64,
        flags: u64,
        _alloc: &mut dyn FrameAllocator,
    ) -> Result<(), i32> {
        self.map_calls += 1;
        if self.fail_next_map {
            self.fail_next_map = false;
            return Err(-errno::ENOMEM);
        }
        validate_mock_map_args(va, pa, flags)?;
        if self.entries.contains_key(&va) {
            return Err(-errno::EEXIST);
        }
        self.entries.insert(va, PageMapping { pa, flags });
        Ok(())
    }

    fn unmap(
        &mut self,
        va: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<Option<PageMapping>, i32> {
        self.unmap_calls += 1;
        if self.fail_next_unmap {
            self.fail_next_unmap = false;
            return Err(-errno::EIO);
        }
        if !is_page_aligned(va) || va > USER_VA_MAX {
            return Err(-errno::EINVAL);
        }
        let mapping = match self.entries.get(&va).copied() {
            Some(mapping) => mapping,
            None => return Ok(None),
        };
        alloc.free_frame(mapping.pa)?;
        self.entries.remove(&va);
        Ok(Some(mapping))
    }

    fn update(&mut self, va: u64, flags: u64) -> Result<PageMapping, i32> {
        self.update_calls += 1;
        if self.fail_next_update {
            self.fail_next_update = false;
            return Err(-errno::EIO);
        }
        if !is_page_aligned(va) || va > USER_VA_MAX {
            return Err(-errno::EINVAL);
        }
        validate_leaf_flags(flags)?;
        let entry = self.entries.get_mut(&va).ok_or(-errno::ENOENT)?;
        entry.flags = flags;
        Ok(*entry)
    }

    fn query(&self, va: u64) -> Option<PageMapping> {
        if !is_page_aligned(va) || va > USER_VA_MAX {
            return None;
        }
        self.entries.get(&va).copied()
    }

    fn walk(&self, visitor: &mut dyn FnMut(u64, PageMapping)) -> Result<(), i32> {
        self.walk_calls.set(self.walk_calls.get() + 1);
        if self.fail_next_walk.get() {
            self.fail_next_walk.set(false);
            return Err(-errno::EIO);
        }
        for (&va, &mapping) in &self.entries {
            visitor(va, mapping);
        }
        Ok(())
    }
}

/// Backing kind taxonomy; `Shared`/`Device` are reserved for future backing types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackingKind {
    Anon,
    File,
    Shared,
    Device,
}

/// A VMA backing store. Backings are immutable after construction; mutations invalidate
/// via `AddressSpace::vma_gen` rather than mutating a live backing in place.
pub trait VmBacking: Send + Sync {
    fn kind(&self) -> BackingKind;

    fn is_shared(&self) -> bool {
        false
    }

    /// Whether a resident page of this VMA may be evicted by clean-file reclaim.
    fn is_clean_reclaimable(&self, _vma_flags: u64) -> bool {
        false
    }

    fn is_writable_private(&self) -> bool {
        false
    }

    fn file_backing(&self) -> Option<&FileBacking> {
        None
    }
}

/// Lazy demand-zero anonymous memory backing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnonBacking;

impl AnonBacking {
    pub const fn new() -> Self {
        Self
    }
}

impl VmBacking for AnonBacking {
    fn kind(&self) -> BackingKind {
        BackingKind::Anon
    }
}

/// File-backed demand-paged memory.
///
/// `file_size` is the valid prefix in the backing file: pages at offsets beyond `file_size`
/// are zero-filled without I/O. A VMA using this backing is clean/reclaimable only when it
/// is read-only and not a writable-private mapping; writable-private pages are never put on
/// the clean reclaim list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBacking {
    pub file_id: u64,
    pub file_size: u64,
    pub writable_private: bool,
}

impl FileBacking {
    pub fn new(file_id: u64, file_size: u64, writable_private: bool) -> Self {
        Self {
            file_id,
            file_size,
            writable_private,
        }
    }

    /// Number of valid bytes in the page starting at `file_off`.
    pub fn valid_bytes_at(&self, file_off: u64) -> usize {
        if file_off >= self.file_size {
            0
        } else {
            core::cmp::min(PAGE_BYTES, self.file_size - file_off) as usize
        }
    }
}

impl VmBacking for FileBacking {
    fn kind(&self) -> BackingKind {
        BackingKind::File
    }

    fn is_clean_reclaimable(&self, vma_flags: u64) -> bool {
        !self.writable_private && (vma_flags & PTE_W) == 0
    }

    fn is_writable_private(&self) -> bool {
        self.writable_private
    }

    fn file_backing(&self) -> Option<&FileBacking> {
        Some(self)
    }
}

/// Virtual memory area. `offset` is the byte offset in the backing corresponding to
/// `range.start` (zero for anonymous mappings, file offset for file mappings).
#[derive(Clone)]
pub struct Vma {
    pub range: VirtRange,
    pub flags: u64,
    pub backing: Arc<dyn VmBacking>,
    pub offset: u64,
    pub gen: u64,
}

impl Vma {
    pub fn new(
        range: VirtRange,
        flags: u64,
        backing: Arc<dyn VmBacking>,
        offset: u64,
        gen: u64,
    ) -> Self {
        Self {
            range,
            flags,
            backing,
            offset,
            gen,
        }
    }

    pub fn kind(&self) -> BackingKind {
        self.backing.kind()
    }

    pub fn file_backing(&self) -> Option<&FileBacking> {
        self.backing.file_backing()
    }

    pub fn is_clean_file(&self) -> bool {
        self.backing.kind() == BackingKind::File && self.backing.is_clean_reclaimable(self.flags)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanFilePage {
    pub va: u64,
    pub referenced: bool,
}

/// Per-address-space memory usage accounting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmUsage {
    /// Total resident leaf pages mapped in this address space.
    pub resident_pages: usize,
    pub anon_resident_pages: usize,
    pub file_resident_pages: usize,
    pub shared_resident_pages: usize,
    pub clean_file_pages: usize,
    pub private_dirty_file_pages: usize,
    pub file_faults: u64,
    pub reclaimed_file_pages: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageKind {
    Anon,
    FileClean,
    FileDirty,
    Shared,
}

fn page_kind_with_flags(vma: &Vma, flags: u64) -> PageKind {
    if vma.backing.is_shared() {
        return PageKind::Shared;
    }
    match vma.backing.kind() {
        BackingKind::Anon => PageKind::Anon,
        BackingKind::File => {
            if vma.backing.is_clean_reclaimable(flags) {
                PageKind::FileClean
            } else {
                PageKind::FileDirty
            }
        }
        BackingKind::Shared | BackingKind::Device => PageKind::Shared,
    }
}

fn page_kind(vma: &Vma) -> PageKind {
    page_kind_with_flags(vma, vma.flags)
}

/// Classification produced under the VM lock for a user page fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileFaultRequest {
    /// Page-aligned faulting virtual address.
    pub page_va: u64,
    pub file_id: u64,
    /// Page-aligned absolute file offset for `page_va`.
    pub file_off: u64,
    /// Valid bytes to read from the file for this page (`0..=PAGE_SIZE`); the rest is zeroed.
    pub valid_bytes: usize,
    pub vma_flags: u64,
    /// Snapshot of `AddressSpace::vma_gen` that must still match at completion.
    pub vma_gen: u64,
}

/// Classification produced under the VM lock for an anonymous/stack page fault.
/// The caller allocates the frame outside the VM lock (so OOM reclamation/termination can
/// run without holding the process lock) and then calls [`AddressSpace::complete_anon_fault`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnonFaultRequest {
    pub page_va: u64,
    pub vma_flags: u64,
    pub vma_gen: u64,
}

/// Locked VM classification of a user fault before any frame allocation or async I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultPlan {
    AlreadyMapped,
    Anon(AnonFaultRequest),
    AsyncFile(FileFaultRequest),
    NotMapped,
    PermissionDenied,
    AdmissionDenied(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultResolution {
    /// An anonymous page was allocated and mapped synchronously under the lock.
    Handled,
    /// The page was already mapped; a fault here is a real permission violation.
    AlreadyMapped,
    /// The fault must release the lock, perform PageFS/NBD I/O, then call
    /// [`AddressSpace::complete_file_fault`].
    AsyncFile(FileFaultRequest),
    /// No VMA covers the fault address (or it is the null/guard region).
    NotMapped,
    /// The VMA exists but does not permit the attempted access.
    PermissionDenied,
    /// A frame could not be allocated.
    OutOfMemory,
    /// Per-process admission/limit policy rejected the fault before any frame was allocated.
    AdmissionDenied(i32),
    /// The page table rejected the mapping; the temporary frame was already freed.
    MapFailed(i32),
}

/// Optional per-fault admission hook checked under the VM lock after VMA classification and
/// permission checks, before any frame allocation or `AsyncFile` reservation.
///
/// The kernel accounting module implements this for `MemoryLimits`; keeping it a trait keeps
/// `vm.rs` independent of accounting policy and avoids leaking a frame on rejection.
pub trait FaultAdmission {
    fn admit_fault(&mut self, usage: &VmUsage, vma_count: usize, vma: &Vma) -> Result<(), i32>;
}

struct AllowAllFaults;

impl FaultAdmission for AllowAllFaults {
    fn admit_fault(&mut self, _usage: &VmUsage, _vma_count: usize, _vma: &Vma) -> Result<(), i32> {
        Ok(())
    }
}

/// Result of an `msync` call on file-backed mappings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MsyncReport {
    /// Whole page count covered by the validated range.
    pub pages_checked: usize,
    /// Resident clean RO file pages found (already consistent with the file).
    pub clean_resident_pages: usize,
    /// Resident private-dirty file pages found (never written back by this kernel).
    pub private_dirty_resident_pages: usize,
    /// Resident clean pages invalidated and returned to the frame allocator.
    pub invalidated_pages: usize,
}

/// Process virtual address space with VMA map, accounting and fault protocol.
pub struct AddressSpace<P: PageTableOps> {
    pub page_table: P,
    pub areas: BTreeMap<u64, Vma>,
    pub usage: VmUsage,
    /// Bumped on every VMA mutation; checked by two-phase file fault completion.
    pub vma_gen: u64,
    next_mmap_va: u64,
    clean_pages: Vec<CleanFilePage>,
    clean_clock_hand: usize,
}

impl<P: PageTableOps> AddressSpace<P> {
    pub fn new(page_table: P) -> Self {
        Self {
            page_table,
            areas: BTreeMap::new(),
            usage: VmUsage::default(),
            vma_gen: 1,
            next_mmap_va: USER_MMAP_BASE,
            clean_pages: Vec::new(),
            clean_clock_hand: 0,
        }
    }

    pub fn next_mmap_va(&self) -> u64 {
        self.next_mmap_va
    }

    pub fn clean_pages(&self) -> &[CleanFilePage] {
        &self.clean_pages
    }

    pub fn clean_clock_hand(&self) -> usize {
        self.clean_clock_hand
    }

    pub fn find_vma(&self, va: u64) -> Option<&Vma> {
        self.areas
            .range(..=va)
            .next_back()
            .and_then(|(_, vma)| vma.range.contains(va).then_some(vma))
    }

    fn bump_gen(&mut self) -> u64 {
        self.vma_gen = self.vma_gen.wrapping_add(1);
        if self.vma_gen == 0 {
            self.vma_gen = 1;
        }
        self.vma_gen
    }

    fn overlaps_existing(&self, range: &VirtRange) -> bool {
        if range.is_empty() {
            return false;
        }
        // Find the last VMA whose start is strictly below `range.end`; because
        // VMAs in `areas` never overlap, it is the only candidate that can
        // overlap `range`.
        self.areas
            .range(..range.end)
            .next_back()
            .map_or(false, |(_, vma)| vma.range.overlaps(range))
    }

    /// Choose a non-overlapping page-aligned range in the mmap arena. `hint != 0` is
    /// honored strictly (alignment, bounds and overlap are errors); `hint == 0` first-fits
    /// from `next_mmap_va`, skipping ranges already occupied by fixed/hinted mappings.
    fn choose_range(&mut self, hint: u64, len: u64, hint_min: u64) -> Result<VirtRange, i32> {
        if hint != 0 {
            if !is_page_aligned(hint) || hint < hint_min || hint >= USER_MMAP_END {
                return Err(-errno::EINVAL);
            }
            let end = hint.checked_add(len).ok_or(-errno::ENOMEM)?;
            if end > USER_MMAP_END {
                return Err(-errno::ENOMEM);
            }
            let range = VirtRange { start: hint, end };
            if self.overlaps_existing(&range) {
                return Err(-errno::EEXIST);
            }
            Ok(range)
        } else {
            let mut start = self.next_mmap_va.max(USER_MMAP_BASE);
            loop {
                // Skip any fixed/hinted VMA crossing or starting at `start`.
                if let Some((_, existing)) = self.areas.range(..start).next_back() {
                    if existing.range.end > start {
                        start = existing.range.end;
                        continue;
                    }
                }
                let end = start.checked_add(len).ok_or(-errno::ENOMEM)?;
                if end > USER_MMAP_END {
                    return Err(-errno::ENOMEM);
                }
                if let Some((&existing_start, _)) = self.areas.range(start..).next() {
                    if existing_start < end {
                        let existing_end = self.areas[&existing_start].range.end;
                        start = existing_end;
                        continue;
                    }
                }
                self.next_mmap_va = end;
                return Ok(VirtRange { start, end });
            }
        }
    }

    fn note_mapped(&mut self, va: u64, kind: PageKind) {
        self.usage.resident_pages += 1;
        match kind {
            PageKind::Anon => self.usage.anon_resident_pages += 1,
            PageKind::FileClean => {
                self.usage.file_resident_pages += 1;
                self.usage.clean_file_pages += 1;
                self.clean_pages.push(CleanFilePage {
                    va,
                    referenced: true,
                });
            }
            PageKind::FileDirty => {
                self.usage.file_resident_pages += 1;
                self.usage.private_dirty_file_pages += 1;
            }
            PageKind::Shared => self.usage.shared_resident_pages += 1,
        }
    }

    fn remove_clean_entry(&mut self, va: u64) -> bool {
        if let Some(pos) = self.clean_pages.iter().position(|entry| entry.va == va) {
            self.clean_pages.remove(pos);
            if self.clean_clock_hand >= self.clean_pages.len() {
                self.clean_clock_hand = 0;
            }
            true
        } else {
            false
        }
    }

    fn note_unmapped(&mut self, va: u64, kind: PageKind) {
        self.usage.resident_pages = self.usage.resident_pages.saturating_sub(1);
        match kind {
            PageKind::Anon => {
                self.usage.anon_resident_pages = self.usage.anon_resident_pages.saturating_sub(1);
            }
            PageKind::FileClean => {
                self.usage.file_resident_pages = self.usage.file_resident_pages.saturating_sub(1);
                self.usage.clean_file_pages = self.usage.clean_file_pages.saturating_sub(1);
                self.remove_clean_entry(va);
            }
            PageKind::FileDirty => {
                self.usage.file_resident_pages = self.usage.file_resident_pages.saturating_sub(1);
                self.usage.private_dirty_file_pages =
                    self.usage.private_dirty_file_pages.saturating_sub(1);
            }
            PageKind::Shared => {
                self.usage.shared_resident_pages =
                    self.usage.shared_resident_pages.saturating_sub(1);
            }
        }
    }

    fn reclassify_protected(&mut self, va: u64, old_kind: PageKind, new_kind: PageKind) {
        // Only demote clean pages to private-dirty. A page that was ever writable is not
        // promoted back to reclaimable clean state by a later read-only protect.
        if old_kind == PageKind::FileClean && new_kind != PageKind::FileClean {
            if self.remove_clean_entry(va) {
                self.usage.clean_file_pages = self.usage.clean_file_pages.saturating_sub(1);
                self.usage.private_dirty_file_pages += 1;
            }
        }
    }

    fn drop_clean_entries_in_range(&mut self, start: u64, end: u64) {
        let before = self.clean_pages.len();
        self.clean_pages
            .retain(|entry| entry.va < start || entry.va >= end);
        let removed = before - self.clean_pages.len();
        if removed != 0 {
            self.usage.clean_file_pages = self.usage.clean_file_pages.saturating_sub(removed);
        }
        if self.clean_clock_hand >= self.clean_pages.len() {
            self.clean_clock_hand = 0;
        }
    }

    /// Create a lazy demand-zero anonymous VMA (`hint == 0` auto-allocates from the arena).
    pub fn map_anon(&mut self, hint: u64, len: u64, flags: u64) -> Result<u64, i32> {
        validate_vma_flags(flags)?;
        let aligned = align_len(len)?;
        let range = self.choose_range(hint, aligned, USER_MMAP_BASE)?;
        let gen = self.bump_gen();
        // Coalesce adjacent compatible anonymous VMAs in place.  The runtime
        // allocator issues mostly increasing contiguous batch mmaps; keeping a
        // single VMA avoids both O(n) lookup growth and per-mmap node churn.
        let start = range.start;
        let end = range.end;
        if let Some((_, vma)) = self.areas.range_mut(..start).next_back() {
            if vma.range.end == start
                && vma.flags == flags
                && vma.offset == 0
                && vma.backing.kind() == BackingKind::Anon
            {
                vma.range.end = end;
                vma.gen = gen;
                return Ok(start);
            }
        }
        if let Some((&r_start, r_vma)) = self.areas.range(end..).next() {
            if r_start == end
                && r_vma.flags == flags
                && r_vma.offset == 0
                && r_vma.backing.kind() == BackingKind::Anon
            {
                let mut merged = self.areas.remove(&r_start).unwrap();
                merged.range = VirtRange {
                    start,
                    end: merged.range.end,
                };
                merged.gen = gen;
                self.areas.insert(start, merged);
                return Ok(start);
            }
        }
        self.areas.insert(
            start,
            Vma::new(range, flags, Arc::new(AnonBacking::new()), 0, gen),
        );
        Ok(start)
    }

    /// Create a demand-paged file VMA. `file_off` is page aligned; bytes beyond
    /// `file_off + file_bytes` are zero-filled without I/O.
    pub fn map_file(
        &mut self,
        hint: u64,
        len: u64,
        flags: u64,
        file_id: u64,
        file_off: u64,
        file_bytes: u64,
        writable_private: bool,
    ) -> Result<u64, i32> {
        validate_vma_flags(flags)?;
        if !is_page_aligned(file_off) {
            return Err(-errno::EINVAL);
        }
        let file_size = file_off.checked_add(file_bytes).ok_or(-errno::ENOMEM)?;
        let aligned = align_len(len)?;
        let range = self.choose_range(hint, aligned, PAGE_BYTES)?;
        let gen = self.bump_gen();
        // A file VMA that is ever writable is private-dirty forever: even if later
        // `mprotect`ed read-only, resident pages may already hold private modifications and
        // must never be promoted back to reclaimable clean pages.
        let writable_private = writable_private || (flags & PTE_W) != 0;
        self.areas.insert(
            range.start,
            Vma::new(
                range,
                flags,
                Arc::new(FileBacking::new(file_id, file_size, writable_private)),
                file_off,
                gen,
            ),
        );
        Ok(range.start)
    }

    /// Shared file mappings are explicitly unsupported (no writeback / shared page cache).
    /// Always returns `-ENOTSUP`; callers must use read-only or private-writable file VMAs.
    pub fn map_file_shared(
        &mut self,
        _hint: u64,
        _len: u64,
        _flags: u64,
        _file_id: u64,
        _file_off: u64,
        _file_bytes: u64,
    ) -> Result<u64, i32> {
        Err(-ENOTSUP)
    }

    /// Classify a fault under the VM lock without allocating frames or performing I/O.
    /// This is the first half of the two-phase protocol used by the kernel task layer so
    /// frame allocation/OOM and PageFS I/O happen with the process lock released.
    pub fn classify_fault(
        &mut self,
        fault_va: u64,
        is_write: bool,
        is_exec: bool,
        admission: &mut dyn FaultAdmission,
    ) -> FaultPlan {
        if fault_va < PAGE_BYTES || fault_va > USER_VA_MAX {
            return FaultPlan::NotMapped;
        }
        let page_va = fault_va & !PAGE_MASK;
        if self.page_table.query(page_va).is_some() {
            return FaultPlan::AlreadyMapped;
        }
        self.classify_fault_unmapped(fault_va, page_va, is_write, is_exec, admission)
    }

    /// Classify a fault when the caller already verified the page is unmapped
    /// under this address space's lock.
    pub fn classify_fault_unmapped(
        &mut self,
        fault_va: u64,
        page_va: u64,
        is_write: bool,
        is_exec: bool,
        admission: &mut dyn FaultAdmission,
    ) -> FaultPlan {
        let vma = match self.find_vma(fault_va) {
            Some(vma) => vma.clone(),
            None => return FaultPlan::NotMapped,
        };
        if is_write && (vma.flags & PTE_W) == 0 {
            return FaultPlan::PermissionDenied;
        }
        if is_exec && (vma.flags & PTE_X) == 0 {
            return FaultPlan::PermissionDenied;
        }
        match vma.backing.kind() {
            BackingKind::Shared | BackingKind::Device => return FaultPlan::PermissionDenied,
            _ => {}
        }
        if let Err(e) = admission.admit_fault(&self.usage, self.areas.len(), &vma) {
            return FaultPlan::AdmissionDenied(e);
        }
        match vma.backing.kind() {
            BackingKind::Anon => FaultPlan::Anon(AnonFaultRequest {
                page_va,
                vma_flags: vma.flags,
                vma_gen: self.vma_gen,
            }),
            BackingKind::File => {
                let file = match vma.file_backing() {
                    Some(file) => file,
                    None => return FaultPlan::NotMapped,
                };
                let page_off_in_vma = page_va - vma.range.start;
                let file_off = match vma.offset.checked_add(page_off_in_vma) {
                    Some(off) => off,
                    None => return FaultPlan::AdmissionDenied(-errno::EINVAL),
                };
                FaultPlan::AsyncFile(FileFaultRequest {
                    page_va,
                    file_id: file.file_id,
                    file_off,
                    valid_bytes: file.valid_bytes_at(file_off),
                    vma_flags: vma.flags,
                    vma_gen: self.vma_gen,
                })
            }
            BackingKind::Shared | BackingKind::Device => FaultPlan::PermissionDenied,
        }
    }

    /// Classify and, for anonymous VMAs, synchronously resolve a fault under the lock.
    /// File VMAs return [`FaultResolution::AsyncFile`] for the caller to complete after I/O.
    pub fn handle_fault(
        &mut self,
        fault_va: u64,
        is_write: bool,
        is_exec: bool,
        alloc: &mut dyn FrameAllocator,
    ) -> FaultResolution {
        let mut admission = AllowAllFaults;
        self.handle_fault_admitted(fault_va, is_write, is_exec, alloc, &mut admission)
    }

    /// As [`AddressSpace::handle_fault`], but consult `admission` before allocating/reserving.
    pub fn handle_fault_admitted(
        &mut self,
        fault_va: u64,
        is_write: bool,
        is_exec: bool,
        alloc: &mut dyn FrameAllocator,
        admission: &mut dyn FaultAdmission,
    ) -> FaultResolution {
        match self.classify_fault(fault_va, is_write, is_exec, admission) {
            FaultPlan::AlreadyMapped => FaultResolution::AlreadyMapped,
            FaultPlan::NotMapped => FaultResolution::NotMapped,
            FaultPlan::PermissionDenied => FaultResolution::PermissionDenied,
            FaultPlan::AdmissionDenied(e) => FaultResolution::AdmissionDenied(e),
            FaultPlan::AsyncFile(req) => FaultResolution::AsyncFile(req),
            FaultPlan::Anon(req) => {
                let pa = match alloc.alloc_zeroed_frame() {
                    Some(pa) => pa,
                    None => return FaultResolution::OutOfMemory,
                };
                match self.complete_anon_fault(&req, pa, alloc) {
                    Ok(_) => FaultResolution::Handled,
                    Err(e) => FaultResolution::MapFailed(e),
                }
            }
        }
    }

    /// Second half of an anonymous VMA fault. Consumes `frame_pa`: on error the frame is
    /// freed; `Ok(false)` means another thread mapped the page first (frame freed, no
    /// accounting change); `Ok(true)` means the page was installed.
    pub fn complete_anon_fault(
        &mut self,
        req: &AnonFaultRequest,
        frame_pa: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<bool, i32> {
        if frame_pa == 0 || !is_page_aligned(frame_pa) || !is_page_aligned(req.page_va) {
            return Err(-errno::EINVAL);
        }
        let fail = |alloc: &mut dyn FrameAllocator, err: i32| -> Result<bool, i32> {
            let _ = alloc.free_frame(frame_pa);
            Err(err)
        };
        if self.vma_gen != req.vma_gen {
            return fail(alloc, -errno::EAGAIN);
        }
        if self.page_table.query(req.page_va).is_some() {
            let _ = alloc.free_frame(frame_pa);
            return Ok(false);
        }
        if let Err(e) = self
            .page_table
            .map(req.page_va, frame_pa, req.vma_flags | PTE_U, alloc)
        {
            return fail(alloc, e);
        }
        self.note_mapped(req.page_va, PageKind::Anon);
        Ok(true)
    }

    /// Install an externally allocated anonymous frame (lazy stack page or kernel-loaded
    /// ELF/stack page) and account it as anonymous resident. Consumes `frame_pa`.
    pub fn install_anon_frame(
        &mut self,
        page_va: u64,
        frame_pa: u64,
        flags: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<bool, i32> {
        if frame_pa == 0
            || !is_page_aligned(frame_pa)
            || page_va < PAGE_BYTES
            || !is_page_aligned(page_va)
            || page_va > USER_VA_MAX
        {
            return Err(-errno::EINVAL);
        }
        validate_leaf_flags(flags | PTE_U)?;
        let fail = |alloc: &mut dyn FrameAllocator, err: i32| -> Result<bool, i32> {
            let _ = alloc.free_frame(frame_pa);
            Err(err)
        };
        if self.page_table.query(page_va).is_some() {
            let _ = alloc.free_frame(frame_pa);
            return Ok(false);
        }
        if let Err(e) = self.page_table.map(page_va, frame_pa, flags | PTE_U, alloc) {
            return fail(alloc, e);
        }
        self.note_mapped(page_va, PageKind::Anon);
        Ok(true)
    }

    /// Complete the second phase of a file fault. Consumes `frame_pa`: on any error the
    /// frame is freed via `alloc`; on success it becomes owned by the mapped leaf.
    pub fn complete_file_fault(
        &mut self,
        req: &FileFaultRequest,
        frame_pa: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<(), i32> {
        if frame_pa == 0 || !is_page_aligned(frame_pa) {
            return Err(-errno::EINVAL);
        }
        let fail = |alloc: &mut dyn FrameAllocator, err: i32| -> Result<(), i32> {
            let _ = alloc.free_frame(frame_pa);
            Err(err)
        };
        if self.vma_gen != req.vma_gen {
            return fail(alloc, -errno::EAGAIN);
        }
        let vma = match self.find_vma(req.page_va) {
            Some(vma) if vma.range.contains(req.page_va) => vma.clone(),
            _ => return fail(alloc, -errno::EAGAIN),
        };
        if vma.backing.kind() != BackingKind::File {
            return fail(alloc, -errno::EAGAIN);
        }
        let file = match vma.file_backing() {
            Some(file) => file,
            None => return fail(alloc, -errno::EAGAIN),
        };
        let page_off_in_vma = req.page_va - vma.range.start;
        let file_off = match vma.offset.checked_add(page_off_in_vma) {
            Some(off) => off,
            None => return fail(alloc, -errno::EAGAIN),
        };
        if file.file_id != req.file_id || file_off != req.file_off {
            return fail(alloc, -errno::EAGAIN);
        }
        if self.page_table.query(req.page_va).is_some() {
            return fail(alloc, -errno::EAGAIN);
        }
        if let Err(e) = self
            .page_table
            .map(req.page_va, frame_pa, vma.flags | PTE_U, alloc)
        {
            return fail(alloc, e);
        }
        let kind = page_kind(&vma);
        self.note_mapped(req.page_va, kind);
        self.usage.file_faults += 1;
        Ok(())
    }

    /// Unmap `[va, va + len)` and free resident frames. Partially covered VMAs are split
    /// while preserving backing and adjusting the right-hand `offset`.
    pub fn munmap(&mut self, va: u64, len: u64, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
        if !is_page_aligned(va) {
            return Err(-errno::EINVAL);
        }
        let aligned = align_len(len)?;
        let end = va.checked_add(aligned).ok_or(-errno::ENOMEM)?;
        if end > USER_VA_LIMIT {
            return Err(-errno::ENOMEM);
        }

        // Walk only the requested VA range. A full page-table walk here makes
        // every single-page munmap O(total resident pages), which dominated
        // Factorio startup.
        let mut page_va = va;
        while page_va < end {
            if self.page_table.unmap(page_va, alloc)?.is_some() {
                let kind = self
                    .find_vma(page_va)
                    .map(page_kind)
                    .unwrap_or(PageKind::Anon);
                self.note_unmapped(page_va, kind);
            }
            page_va += PAGE_BYTES;
        }

        let gen = self.bump_gen();
        let mut overlapping: Vec<(u64, VirtRange, Vma)> = Vec::new();
        if let Some((&k, vma)) = self.areas.range(..va).next_back() {
            if vma.range.end > va {
                overlapping.push((k, vma.range, vma.clone()));
            }
        }
        for (&k, vma) in self.areas.range(va..end) {
            overlapping.push((k, vma.range, vma.clone()));
        }
        for (old_key, vma_range, vma) in overlapping {
            self.areas.remove(&old_key);
            if vma_range.start < va {
                let left_range = VirtRange {
                    start: vma_range.start,
                    end: va,
                };
                let mut left = vma.clone();
                left.range = left_range;
                left.gen = gen;
                self.areas.insert(left_range.start, left);
            }
            if vma_range.end > end {
                let right_range = VirtRange {
                    start: end,
                    end: vma_range.end,
                };
                let mut right = vma.clone();
                right.range = right_range;
                right.offset = vma.offset + (end - vma_range.start);
                right.gen = gen;
                self.areas.insert(right_range.start, right);
            }
        }
        self.drop_clean_entries_in_range(va, end);
        Ok(())
    }

    /// Change permissions on `[va, va + len)`, splitting VMAs at boundaries and updating
    /// resident leaf PTEs. Any VMA mutation bumps `vma_gen`.
    pub fn mprotect(
        &mut self,
        va: u64,
        len: u64,
        flags: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<(), i32> {
        validate_vma_flags(flags)?;
        if !is_page_aligned(va) {
            return Err(-errno::EINVAL);
        }
        let aligned = align_len(len)?;
        let end = va.checked_add(aligned).ok_or(-errno::ENOMEM)?;
        if end > USER_VA_LIMIT {
            return Err(-errno::ENOMEM);
        }
        let _ = alloc; // reserved for page-table implementations needing frame ops on update

        let mut page_va = va;
        while page_va < end {
            let old_vma = self.find_vma(page_va).cloned();
            if self.page_table.update(page_va, flags | PTE_U).is_ok() {
                if let Some(vma) = old_vma {
                    let old_kind = page_kind(&vma);
                    let new_kind = page_kind_with_flags(&vma, flags);
                    self.reclassify_protected(page_va, old_kind, new_kind);
                }
            }
            page_va += PAGE_BYTES;
        }

        let gen = self.bump_gen();
        let mut overlapping: Vec<(u64, VirtRange, Vma)> = Vec::new();
        if let Some((&k, vma)) = self.areas.range(..va).next_back() {
            if vma.range.end > va {
                overlapping.push((k, vma.range, vma.clone()));
            }
        }
        for (&k, vma) in self.areas.range(va..end) {
            overlapping.push((k, vma.range, vma.clone()));
        }
        for (old_key, vma_range, vma) in overlapping {
            self.areas.remove(&old_key);
            if vma_range.start < va {
                let left_range = VirtRange {
                    start: vma_range.start,
                    end: va,
                };
                let mut left = vma.clone();
                left.range = left_range;
                left.gen = gen;
                self.areas.insert(left_range.start, left);
            }
            let mid_start = core::cmp::max(vma_range.start, va);
            let mid_end = core::cmp::min(vma_range.end, end);
            if mid_start < mid_end {
                let mid_range = VirtRange {
                    start: mid_start,
                    end: mid_end,
                };
                let mut mid = vma.clone();
                mid.range = mid_range;
                mid.flags = flags;
                mid.offset = vma.offset + (mid_start - vma_range.start);
                mid.gen = gen;
                if mid.kind() == BackingKind::File && (flags & PTE_W) != 0 {
                    if let Some(file) = vma.file_backing() {
                        if !file.writable_private {
                            let mut upgraded = file.clone();
                            upgraded.writable_private = true;
                            mid.backing = Arc::new(upgraded);
                        }
                    }
                }
                self.areas.insert(mid_range.start, mid);
            }
            if vma_range.end > end {
                let right_range = VirtRange {
                    start: end,
                    end: vma_range.end,
                };
                let mut right = vma.clone();
                right.range = right_range;
                right.offset = vma.offset + (end - vma_range.start);
                right.gen = gen;
                self.areas.insert(right_range.start, right);
            }
        }
        Ok(())
    }

    /// Drop resident anonymous pages in `[va, va + len)` while keeping anonymous VMAs
    /// valid so the next touch faults a fresh zero page. File-backed pages are untouched.
    pub fn madvise_dontneed(
        &mut self,
        va: u64,
        len: u64,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<(), i32> {
        if !is_page_aligned(va) {
            return Err(-errno::EINVAL);
        }
        let aligned = align_len(len)?;
        let end = va.checked_add(aligned).ok_or(-errno::ENOMEM)?;
        if end > USER_VA_LIMIT {
            return Err(-errno::ENOMEM);
        }
        let mut page_va = va;
        while page_va < end {
            let is_anon = self
                .find_vma(page_va)
                .map(|vma| vma.backing.kind() == BackingKind::Anon)
                .unwrap_or(false);
            if is_anon && self.page_table.unmap(page_va, alloc)?.is_some() {
                self.note_unmapped(page_va, PageKind::Anon);
            }
            page_va += PAGE_BYTES;
        }
        Ok(())
    }

    /// Synchronize semantics for file-backed mappings.
    ///
    /// Policy (no VMO COW tree, no shared writeback cache):
    /// - Read-only clean file mappings are always consistent with the backing file. `MS_SYNC`
    ///   / `MS_ASYNC` succeed as a no-op. `MS_INVALIDATE` evicts resident clean RO pages so the
    ///   next touch re-reads the file.
    /// - Private-writable file mappings hold memory-only dirty pages that are never written
    ///   back. If any such page is resident, `msync` returns `-ENOTSUP` (or `-EBUSY` when
    ///   `MS_INVALIDATE` would have to discard dirty private data). With no resident dirty
    ///   pages, syncing is a no-op and invalidation has nothing to drop.
    /// - Anonymous VMAs return `-EINVAL`; any hole in the range returns `-ENOMEM`.
    pub fn msync(
        &mut self,
        va: u64,
        len: u64,
        flags: u32,
        alloc: &mut dyn FrameAllocator,
    ) -> Result<MsyncReport, i32> {
        if !is_page_aligned(va) || len == 0 {
            return Err(-errno::EINVAL);
        }
        let sync_bits = flags & (MS_ASYNC | MS_SYNC);
        if sync_bits == 0
            || sync_bits == (MS_ASYNC | MS_SYNC)
            || (flags & !(MS_ASYNC | MS_SYNC | MS_INVALIDATE)) != 0
        {
            return Err(-errno::EINVAL);
        }
        let aligned = align_len(len)?;
        let end = va.checked_add(aligned).ok_or(-errno::ENOMEM)?;
        if end > USER_VA_LIMIT {
            return Err(-errno::ENOMEM);
        }
        let pages = (aligned / PAGE_BYTES) as usize;
        let mut report = MsyncReport {
            pages_checked: pages,
            ..MsyncReport::default()
        };

        // Pre-scan and validate the entire range before mutating any mapping.
        for i in 0..pages {
            let page = va + (i as u64) * PAGE_BYTES;
            let vma = match self.find_vma(page) {
                Some(vma) => vma,
                None => return Err(-errno::ENOMEM),
            };
            if vma.backing.kind() != BackingKind::File {
                return Err(-errno::EINVAL);
            }
            if self.page_table.query(page).is_some() {
                if vma.is_clean_file() {
                    report.clean_resident_pages += 1;
                } else {
                    report.private_dirty_resident_pages += 1;
                }
            }
        }

        let invalidate = (flags & MS_INVALIDATE) != 0;
        if report.private_dirty_resident_pages != 0 {
            if invalidate {
                return Err(-errno::EBUSY);
            }
            return Err(-ENOTSUP);
        }

        if invalidate {
            for i in 0..pages {
                let page = va + (i as u64) * PAGE_BYTES;
                let clean_vma = self
                    .find_vma(page)
                    .map(|vma| vma.is_clean_file())
                    .unwrap_or(false);
                if !clean_vma || self.page_table.query(page).is_none() {
                    continue;
                }
                match self.page_table.unmap(page, alloc)? {
                    Some(_) => {
                        self.note_unmapped(page, PageKind::FileClean);
                        report.invalidated_pages += 1;
                    }
                    None => {}
                }
            }
        }
        Ok(report)
    }

    /// Query a resident page by arbitrary VA (page-aligned internally).
    pub fn query_page(&self, va: u64) -> Option<PageMapping> {
        let page = va & !PAGE_MASK;
        self.page_table.query(page)
    }

    /// Resident leaf count tracked by this address space.
    pub fn mapped_pages(&self) -> usize {
        self.usage.resident_pages
    }

    /// Release every resident mapping but keep the (now empty) page-table root allocated.
    /// Frees leaf frames and intermediate page-table frames through `alloc`; used by OOM
    /// victim termination so the victim can still be scheduled to observe `killed`.
    pub fn release_all(&mut self, alloc: &mut dyn FrameAllocator) -> Result<usize, i32> {
        let released = self.usage.resident_pages;
        self.page_table.release_all(alloc)?;
        self.areas.clear();
        self.clean_pages.clear();
        self.clean_clock_hand = 0;
        self.usage.resident_pages = 0;
        self.usage.anon_resident_pages = 0;
        self.usage.file_resident_pages = 0;
        self.usage.clean_file_pages = 0;
        self.usage.private_dirty_file_pages = 0;
        self.usage.shared_resident_pages = 0;
        self.bump_gen();
        Ok(released)
    }

    /// Destroy all mappings and page-table storage. After this the address space must not
    /// be entered or queried (used by `ProcessInner::drop`).
    pub fn destroy(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
        let result = self.page_table.destroy(alloc);
        self.areas.clear();
        self.clean_pages.clear();
        self.clean_clock_hand = 0;
        self.usage.resident_pages = 0;
        self.usage.anon_resident_pages = 0;
        self.usage.file_resident_pages = 0;
        self.usage.clean_file_pages = 0;
        self.usage.private_dirty_file_pages = 0;
        self.usage.shared_resident_pages = 0;
        self.bump_gen();
        result
    }

    /// Mark a clean file page referenced (second-chance clock protection).
    pub fn mark_clean_page_referenced(&mut self, va: u64) -> bool {
        if let Some(entry) = self.clean_pages.iter_mut().find(|entry| entry.va == va) {
            entry.referenced = true;
            true
        } else {
            false
        }
    }

    /// Reclaim up to `target_pages` clean RO file pages using a Clock sweep.
    /// Never evicts anonymous, private dirty file, shared, or kernel pages.
    pub fn reclaim_clean_file_pages(
        &mut self,
        alloc: &mut dyn FrameAllocator,
        target_pages: usize,
    ) -> usize {
        if target_pages == 0 || self.clean_pages.is_empty() {
            return 0;
        }
        let mut reclaimed = 0usize;
        let mut scanned = 0usize;
        let max_scan = self.clean_pages.len().saturating_mul(2).max(1);
        while reclaimed < target_pages && !self.clean_pages.is_empty() && scanned < max_scan {
            let len = self.clean_pages.len();
            if self.clean_clock_hand >= len {
                self.clean_clock_hand = 0;
            }
            let idx = self.clean_clock_hand;
            scanned += 1;
            if self.clean_pages[idx].referenced {
                self.clean_pages[idx].referenced = false;
                self.clean_clock_hand = (idx + 1) % len;
                continue;
            }
            let entry = self.clean_pages.remove(idx);
            match self.page_table.unmap(entry.va, alloc) {
                Ok(Some(_)) => {
                    self.usage.resident_pages = self.usage.resident_pages.saturating_sub(1);
                    self.usage.file_resident_pages =
                        self.usage.file_resident_pages.saturating_sub(1);
                    self.usage.clean_file_pages = self.usage.clean_file_pages.saturating_sub(1);
                    self.usage.reclaimed_file_pages += 1;
                    reclaimed += 1;
                }
                Ok(None) => {
                    self.usage.clean_file_pages = self.usage.clean_file_pages.saturating_sub(1);
                }
                Err(e) => {
                    let _ = e;
                    self.clean_pages.insert(idx, entry);
                    break;
                }
            }
            if self.clean_clock_hand >= self.clean_pages.len() {
                self.clean_clock_hand = 0;
            }
        }
        reclaimed
    }
}

#[cfg(target_arch = "riscv64")]
mod kernel_impl {
    use super::*;
    use crate::bsp::{self, PAGE_SHIFT};
    use crate::mm::buddy;
    use crate::mm::sv39::{self, PageTable, UserAddressSpace};
    use core::ptr;
    use core::sync::atomic::{AtomicU32 as KernelAtomicU32, Ordering as KernelOrdering};

    /// Production [`FrameAllocator`] backed by the 4 KiB Buddy allocator.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct BuddyFrameAllocator;

    impl FrameAllocator for BuddyFrameAllocator {
        fn alloc_zeroed_frame(&mut self) -> Option<u64> {
            buddy::alloc_zeroed_frame()
        }

        fn free_frame(&mut self, pa: u64) -> Result<(), i32> {
            buddy::free_frames(pa, 0);
            Ok(())
        }
    }

    /// Production Sv39 [`PageTableOps`] for a user lower-half address space.
    ///
    /// The root page table shares the kernel upper-half L2 entries `[256..512]` and owns
    /// lower-half `[0..256]`; `destroy` frees lower-half leaf frames and page tables.
    pub struct Sv39PageTable {
        root_va: *mut PageTable,
        root_pa: u64,
    }

    unsafe impl Send for Sv39PageTable {}

    impl Sv39PageTable {
        pub fn new(alloc: &mut dyn FrameAllocator) -> Result<Self, i32> {
            let root_pa = alloc.alloc_zeroed_frame().ok_or(-errno::ENOMEM)?;
            let root_va = bsp::pa_to_phys_va(root_pa) as *mut PageTable;
            // Copy shared kernel upper-half L2 entries from the initialized kernel root.
            let ksatp = sv39::kernel_satp() as u64;
            let kroot_pa = (ksatp & ((1u64 << 44) - 1)) << 12;
            let kroot_va = bsp::pa_to_phys_va(kroot_pa) as *const PageTable;
            unsafe {
                for idx in 256..512 {
                    (*root_va).entries[idx] = (*kroot_va).entries[idx];
                }
            }
            Ok(Self { root_va, root_pa })
        }

        pub fn from_root_pa(root_pa: u64) -> Result<Self, i32> {
            if root_pa == 0 || !is_page_aligned(root_pa) {
                return Err(-errno::EINVAL);
            }
            let root_va = bsp::pa_to_phys_va(root_pa) as *mut PageTable;
            Ok(Self { root_va, root_pa })
        }

        pub fn root_pa(&self) -> u64 {
            self.root_pa
        }

        pub fn satp_value(&self) -> usize {
            (8usize << 60) | ((self.root_pa as usize) >> PAGE_SHIFT)
        }

        fn validate_user_va(va: u64) -> Result<(), i32> {
            if !is_page_aligned(va) || va > USER_VA_MAX {
                return Err(-errno::EINVAL);
            }
            Ok(())
        }

        fn walk_branch(&self, va: u64) -> Option<*mut PageTable> {
            let mut table = self.root_va;
            for level in (1..=2).rev() {
                let idx = sv39::vpn(va, level);
                let pte = unsafe { (*table).entries[idx] };
                if (pte & sv39::PTE_V) == 0 {
                    return None;
                }
                if (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                    return None;
                }
                let child_pa = (pte >> 10) << 12;
                table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
            }
            Some(table)
        }

        fn destroy_table(
            table_va: *mut PageTable,
            level: usize,
            max_idx: usize,
            alloc: &mut dyn FrameAllocator,
        ) -> Result<(), i32> {
            for idx in 0..max_idx {
                let pte = unsafe { (*table_va).entries[idx] };
                if (pte & sv39::PTE_V) == 0 {
                    continue;
                }
                if (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                    let base_pa = (pte >> 10) << 12;
                    let pages = 1usize << (9 * level);
                    for page in 0..pages {
                        alloc.free_frame(base_pa + (page as u64) * PAGE_BYTES)?;
                    }
                    unsafe {
                        (*table_va).entries[idx] = 0;
                    }
                } else if level > 0 {
                    let child_pa = (pte >> 10) << 12;
                    let child_va = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
                    Self::destroy_table(child_va, level - 1, 512, alloc)?;
                    alloc.free_frame(child_pa)?;
                    unsafe {
                        (*table_va).entries[idx] = 0;
                    }
                }
            }
            Ok(())
        }

        /// Free all lower-half mappings and intermediate tables while keeping the root page.
        pub fn release_user_mappings(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
            if self.root_va.is_null() {
                return Ok(());
            }
            if crate::arch::read_satp() == self.satp_value() {
                sv39::activate_kernel_space();
            }
            Self::destroy_table(self.root_va, 2, 256, alloc)?;
            Ok(())
        }

        /// Unmap all lower-half mappings and free lower-half leaf/table frames and root.
        pub fn destroy(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
            if self.root_va.is_null() {
                return Ok(());
            }
            if crate::arch::read_satp() == self.satp_value() {
                sv39::activate_kernel_space();
            }
            Self::destroy_table(self.root_va, 2, 256, alloc)?;
            let root_pa = self.root_pa;
            self.root_va = ptr::null_mut();
            self.root_pa = 0;
            alloc.free_frame(root_pa)
        }
    }

    impl PageTableOps for Sv39PageTable {
        fn map(
            &mut self,
            va: u64,
            pa: u64,
            flags: u64,
            alloc: &mut dyn FrameAllocator,
        ) -> Result<(), i32> {
            Self::validate_user_va(va)?;
            if pa == 0 || !is_page_aligned(pa) {
                return Err(-errno::EINVAL);
            }
            validate_leaf_flags(flags)?;
            if (flags & PTE_U) == 0 {
                return Err(-errno::EINVAL);
            }
            let mut table = self.root_va;
            for level in (1..=2).rev() {
                let idx = sv39::vpn(va, level);
                let pte = unsafe { (*table).entries[idx] };
                if (pte & sv39::PTE_V) == 0 {
                    let child_pa = alloc.alloc_zeroed_frame().ok_or(-errno::ENOMEM)?;
                    unsafe {
                        (*table).entries[idx] = sv39::make_branch_pte(child_pa);
                    }
                    table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
                } else {
                    if (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                        return Err(-errno::EINVAL);
                    }
                    let child_pa = (pte >> 10) << 12;
                    table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
                }
            }
            let idx0 = sv39::vpn(va, 0);
            if (unsafe { (*table).entries[idx0] } & sv39::PTE_V) != 0 {
                return Err(-errno::EEXIST);
            }
            unsafe {
                (*table).entries[idx0] = sv39::make_leaf_pte(pa, flags);
            }
            Ok(())
        }

        fn unmap(
            &mut self,
            va: u64,
            alloc: &mut dyn FrameAllocator,
        ) -> Result<Option<PageMapping>, i32> {
            Self::validate_user_va(va)?;
            let table = match self.walk_branch(va) {
                Some(table) => table,
                None => return Ok(None),
            };
            let idx0 = sv39::vpn(va, 0);
            let pte = unsafe { (*table).entries[idx0] };
            if (pte & sv39::PTE_V) == 0 {
                return Ok(None);
            }
            if (pte & (PTE_R | PTE_W | PTE_X)) == 0 {
                return Err(-errno::EINVAL);
            }
            let pa = (pte >> 10) << 12;
            let mapping = PageMapping {
                pa,
                flags: pte & 0x3FF,
            };
            alloc.free_frame(pa)?;
            unsafe {
                (*table).entries[idx0] = 0;
            }
            crate::arch::sfence_vma_addr(va as usize);
            Ok(Some(mapping))
        }

        fn update(&mut self, va: u64, flags: u64) -> Result<PageMapping, i32> {
            Self::validate_user_va(va)?;
            validate_leaf_flags(flags)?;
            if (flags & PTE_U) == 0 {
                return Err(-errno::EINVAL);
            }
            let table = match self.walk_branch(va) {
                Some(table) => table,
                None => return Err(-errno::ENOENT),
            };
            let idx0 = sv39::vpn(va, 0);
            let pte = unsafe { (*table).entries[idx0] };
            if (pte & sv39::PTE_V) == 0 || (pte & (PTE_R | PTE_W | PTE_X)) == 0 {
                return Err(-errno::ENOENT);
            }
            let pa = (pte >> 10) << 12;
            let new_pte = sv39::make_leaf_pte(pa, flags);
            unsafe {
                (*table).entries[idx0] = new_pte;
            }
            crate::arch::sfence_vma_addr(va as usize);
            Ok(PageMapping {
                pa,
                flags: new_pte & 0x3FF,
            })
        }

        fn query(&self, va: u64) -> Option<PageMapping> {
            if Self::validate_user_va(va).is_err() {
                return None;
            }
            let table = self.walk_branch(va)?;
            let idx0 = sv39::vpn(va, 0);
            let pte = unsafe { (*table).entries[idx0] };
            if (pte & sv39::PTE_V) == 0 || (pte & (PTE_R | PTE_W | PTE_X)) == 0 {
                return None;
            }
            Some(PageMapping {
                pa: (pte >> 10) << 12,
                flags: pte & 0x3FF,
            })
        }

        fn walk(&self, visitor: &mut dyn FnMut(u64, PageMapping)) -> Result<(), i32> {
            fn walk_table(
                table_va: *const PageTable,
                level: usize,
                base_va: u64,
                max_idx: usize,
                visitor: &mut dyn FnMut(u64, PageMapping),
            ) {
                for idx in 0..max_idx {
                    let pte = unsafe { (*table_va).entries[idx] };
                    if (pte & sv39::PTE_V) == 0 {
                        continue;
                    }
                    let entry_va = base_va + ((idx as u64) << (12 + 9 * level));
                    if (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                        let flags = pte & 0x3FF;
                        let pa = (pte >> 10) << 12;
                        if level == 0 {
                            visitor(entry_va, PageMapping { pa, flags });
                        } else {
                            let pages = 1usize << (9 * level);
                            for page in 0..pages {
                                let off = (page as u64) * PAGE_BYTES;
                                visitor(
                                    entry_va + off,
                                    PageMapping {
                                        pa: pa + off,
                                        flags,
                                    },
                                );
                            }
                        }
                    } else if level > 0 {
                        let child_pa = (pte >> 10) << 12;
                        let child_va = bsp::pa_to_phys_va(child_pa) as *const PageTable;
                        walk_table(child_va, level - 1, entry_va, 512, visitor);
                    }
                }
            }
            walk_table(self.root_va, 2, 0, 256, visitor);
            Ok(())
        }

        fn release_all(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
            self.release_user_mappings(alloc)
        }

        fn destroy(&mut self, alloc: &mut dyn FrameAllocator) -> Result<(), i32> {
            Sv39PageTable::destroy(self, alloc)
        }
    }

    impl AddressSpace<Sv39PageTable> {
        /// Adopt the loader-stage `UserAddressSpace` produced by `elf::load_et_exec` into
        /// the unified VMA/backing address space, seeding anonymous residency accounting
        /// from the eagerly mapped ELF segments + initial stack pages.
        pub fn from_loaded_user_space(loaded: UserAddressSpace) -> Self {
            let (root_pa, mapped_pages) = loaded.into_root();
            let root_va = bsp::pa_to_phys_va(root_pa) as *mut PageTable;
            let page_table = Sv39PageTable { root_va, root_pa };
            let mut usage = VmUsage::default();
            usage.resident_pages = mapped_pages;
            usage.anon_resident_pages = mapped_pages;
            Self {
                page_table,
                areas: BTreeMap::new(),
                usage,
                vma_gen: 1,
                next_mmap_va: USER_MMAP_BASE,
                clean_pages: Vec::new(),
                clean_clock_hand: 0,
            }
        }

        pub fn satp_value(&self) -> usize {
            self.page_table.satp_value()
        }

        pub fn translate(&self, va: u64) -> Option<(u64, u64)> {
            let page_va = va & !PAGE_MASK;
            if va < PAGE_BYTES || va > USER_VA_MAX {
                return None;
            }
            let mapping = self.page_table.query(page_va)?;
            Some((mapping.pa + (va & PAGE_MASK), mapping.flags))
        }

        pub fn copy_from_user(&self, va: u64, dst: &mut [u8]) -> Result<(), i32> {
            if dst.is_empty() {
                return Ok(());
            }
            let end = va.checked_add(dst.len() as u64).ok_or(-errno::EFAULT)?;
            if end - 1 > USER_VA_MAX {
                return Err(-errno::EFAULT);
            }
            let mut done = 0usize;
            while done < dst.len() {
                let cur_va = va + done as u64;
                let page_va = cur_va & !PAGE_MASK;
                let mapping = self.page_table.query(page_va).ok_or(-errno::EFAULT)?;
                if (mapping.flags & (PTE_U | PTE_R)) != (PTE_U | PTE_R) {
                    return Err(-errno::EFAULT);
                }
                let page_off = (cur_va & PAGE_MASK) as usize;
                let chunk = (PAGE_BYTES as usize - page_off).min(dst.len() - done);
                let src_ptr = (bsp::pa_to_phys_va(mapping.pa + page_off as u64)) as *const u8;
                unsafe {
                    ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr().add(done), chunk);
                }
                done += chunk;
            }
            Ok(())
        }

        pub fn copy_to_user(&self, va: u64, src: &[u8]) -> Result<(), i32> {
            if src.is_empty() {
                return Ok(());
            }
            let end = va.checked_add(src.len() as u64).ok_or(-errno::EFAULT)?;
            if end - 1 > USER_VA_MAX {
                return Err(-errno::EFAULT);
            }
            let mut done = 0usize;
            while done < src.len() {
                let cur_va = va + done as u64;
                let page_va = cur_va & !PAGE_MASK;
                let mapping = self.page_table.query(page_va).ok_or(-errno::EFAULT)?;
                if (mapping.flags & (PTE_U | PTE_W)) != (PTE_U | PTE_W) {
                    return Err(-errno::EFAULT);
                }
                let page_off = (cur_va & PAGE_MASK) as usize;
                let chunk = (PAGE_BYTES as usize - page_off).min(src.len() - done);
                let dst_ptr = (bsp::pa_to_phys_va(mapping.pa + page_off as u64)) as *mut u8;
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr().add(done), dst_ptr, chunk);
                }
                done += chunk;
            }
            Ok(())
        }

        pub fn load_user_u32_atomic(&self, va: u64) -> Result<u32, i32> {
            if (va & 3) != 0 || va > USER_VA_MAX {
                return Err(-errno::EINVAL);
            }
            let page_va = va & !PAGE_MASK;
            let mapping = self.page_table.query(page_va).ok_or(-errno::EFAULT)?;
            if (mapping.flags & (PTE_U | PTE_R)) != (PTE_U | PTE_R) {
                return Err(-errno::EFAULT);
            }
            let pa = mapping.pa + (va & PAGE_MASK);
            let ptr = bsp::pa_to_phys_va(pa) as *const KernelAtomicU32;
            Ok(unsafe { (*ptr).load(KernelOrdering::Acquire) })
        }
    }
}

#[cfg(target_arch = "riscv64")]
pub use kernel_impl::{BuddyFrameAllocator, Sv39PageTable};
