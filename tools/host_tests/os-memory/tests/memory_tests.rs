//! Host-side tests for W2A-MEM: accounting consistency, limits/admission, OOM ordering and
//! victim selection, clean-only reclaim/leak/double-free pressure, writable-private mmap and
//! msync semantics, and dynamic PageFS cache budgets.

extern crate alloc;

use alloc::collections::BTreeMap;

use os_memory_host_tests::mm::accounting::{
    default_low_watermark_frames, GlobalMemoryAccount, LimitExceeded, MemoryLimits, ProcessAccount,
    ResourceKind, ResourceUsage, LOW_WATERMARK_CAP_PAGES,
};
use os_memory_host_tests::mm::cache_budget::{
    cache_budget_decision, cache_budget_pages, cache_pressure, pagefs_cache_budget,
    CacheBudgetParams, CachePressure, DEFAULT_PAGEFS_CACHE_DIVISOR, DEFAULT_PAGEFS_CACHE_MAX_PAGES,
    DEFAULT_PAGEFS_CACHE_MIN_PAGES,
};
use os_memory_host_tests::mm::oom::{
    CleanPageReclaimer, FanoutReclaimer, NoopReclaimer, NoopTerminator, OomPolicy,
    OomVictimTerminator, VictimSelection,
};
use os_memory_host_tests::mm::vm::{
    AddressSpace, FaultResolution, FrameAllocator, MockFrameAllocator, MockPageTable, PageTableOps,
    ENOTSUP, MS_ASYNC, MS_INVALIDATE, MS_SYNC, PTE_R, PTE_W, USER_VA_LIMIT,
};

const PAGE: u64 = 4096;
const ENOMEM: i32 = 12;
const EINVAL: i32 = 22;
const EBUSY: i32 = 16;
const EMFILE: i32 = 24;

fn new_space() -> (AddressSpace<MockPageTable>, MockFrameAllocator) {
    (
        AddressSpace::new(MockPageTable::default()),
        MockFrameAllocator::default(),
    )
}

fn expect_handled(res: FaultResolution) {
    assert_eq!(
        res,
        FaultResolution::Handled,
        "expected handled, got {res:?}"
    );
}

fn expect_async(res: FaultResolution) -> os_memory_host_tests::mm::vm::FileFaultRequest {
    match res {
        FaultResolution::AsyncFile(req) => req,
        other => panic!("expected AsyncFile, got {other:?}"),
    }
}

fn fault_file(
    space: &mut AddressSpace<MockPageTable>,
    alloc: &mut MockFrameAllocator,
    va: u64,
    write: bool,
) {
    let req = expect_async(space.handle_fault(va, write, false, alloc));
    let frame = alloc.alloc_zeroed_frame().expect("test frame allocation");
    space.complete_file_fault(&req, frame, alloc).unwrap();
}

fn assert_consistent(
    space: &AddressSpace<MockPageTable>,
    alloc: &MockFrameAllocator,
    global: &GlobalMemoryAccount,
    pid: u64,
    fd_count: usize,
) {
    let account = global.account(pid).expect("registered account");
    let usage = account.usage;
    assert!(usage.invariant_holds(), "invariant broken: {usage:?}");
    assert!(usage.matches_vm_usage(&space.usage, space.areas.len()));
    assert_eq!(usage.fd_count, fd_count);
    assert_eq!(usage.resident_pages, alloc.live_count());
    let g = global.global_usage();
    assert!(g.invariant_holds(), "global invariant broken: {g:?}");
    assert_eq!(g.resident_pages, sum_resident(global));
    assert_eq!(g.vma_count, sum_vmas(global));
    assert_eq!(g.fd_count, sum_fds(global));
}

fn sum_resident(global: &GlobalMemoryAccount) -> usize {
    global
        .accounts()
        .values()
        .map(|a| a.usage.resident_pages)
        .sum()
}

fn sum_vmas(global: &GlobalMemoryAccount) -> usize {
    global.accounts().values().map(|a| a.usage.vma_count).sum()
}

fn sum_fds(global: &GlobalMemoryAccount) -> usize {
    global.accounts().values().map(|a| a.usage.fd_count).sum()
}

#[test]
fn accounting_matches_address_space_lifecycle() {
    let (mut space, mut alloc) = new_space();
    let mut global = GlobalMemoryAccount::new(1000, 900);
    global.register_process(1, MemoryLimits::unlimited());

    let anon = space.map_anon(0, 2 * PAGE, PTE_R | PTE_W).unwrap();
    let clean_file = space
        .map_file(0, 2 * PAGE, PTE_R, 7, 0, 2 * PAGE, false)
        .unwrap();
    let dirty_file = space
        .map_file(0, PAGE, PTE_R | PTE_W, 8, 0, PAGE, true)
        .unwrap();
    assert!(global.sync_process_from_space(1, &space, 0));
    assert_consistent(&space, &alloc, &global, 1, 0);
    let empty = ResourceUsage::from_space(&space, 0);
    assert_eq!(empty.vma_count, 3);
    assert_eq!(empty.resident_pages, 0);

    for page in 0..2 {
        expect_handled(space.handle_fault(anon + page * PAGE, true, false, &mut alloc));
    }
    for page in 0..2 {
        fault_file(&mut space, &mut alloc, clean_file + page * PAGE, false);
    }
    fault_file(&mut space, &mut alloc, dirty_file, true);
    assert!(global.sync_process_from_space(1, &space, 0));
    assert_consistent(&space, &alloc, &global, 1, 0);
    let usage = global.account(1).unwrap().usage;
    assert_eq!(usage.resident_pages, 5);
    assert_eq!(usage.anon_resident_pages, 2);
    assert_eq!(usage.file_resident_pages, 3);
    assert_eq!(usage.clean_file_pages, 2);
    assert_eq!(usage.private_dirty_file_pages, 1);
    assert_eq!(usage.vma_count, 3);
    assert_eq!(usage.peak_resident_pages, 5);
    assert!(usage.matches_vm_usage(&space.usage, space.areas.len()));

    // RO -> RW demotes a clean file page into private dirty accounting.
    space
        .mprotect(clean_file, PAGE, PTE_R | PTE_W, &mut alloc)
        .unwrap();
    assert!(global.sync_process_from_space(1, &space, 0));
    assert_consistent(&space, &alloc, &global, 1, 0);
    assert_eq!(global.account(1).unwrap().usage.clean_file_pages, 1);
    assert_eq!(global.account(1).unwrap().usage.private_dirty_file_pages, 2);

    // Reclaim removes only the remaining clean page.
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 5), 1);
    assert!(global.sync_process_from_space(1, &space, 0));
    assert_consistent(&space, &alloc, &global, 1, 0);
    let usage = global.account(1).unwrap().usage;
    assert_eq!(usage.resident_pages, 4);
    assert_eq!(usage.clean_file_pages, 0);
    assert_eq!(usage.reclaimed_file_pages, 1);

    // Partial munmap and madvise update VMA/page counts consistently.
    space.munmap(anon, PAGE, &mut alloc).unwrap();
    assert!(global.sync_process_from_space(1, &space, 0));
    assert_consistent(&space, &alloc, &global, 1, 0);
    assert_eq!(global.account(1).unwrap().usage.anon_resident_pages, 1);

    space.madvise_dontneed(anon, 2 * PAGE, &mut alloc).unwrap();
    assert!(global.sync_process_from_space(1, &space, 0));
    assert_consistent(&space, &alloc, &global, 1, 0);
    let usage = global.account(1).unwrap().usage;
    assert_eq!(usage.anon_resident_pages, 0);
    assert_eq!(usage.resident_pages, 2);
    assert_eq!(usage.peak_resident_pages, 5);

    // FD accounting via commit_add and aggregate over multiple processes.
    {
        let account = global.account_mut(1).unwrap();
        account.commit_add(ResourceKind::Fds, 3).unwrap();
        assert_eq!(account.usage.fd_count, 3);
        assert_eq!(account.usage.peak_resident_pages, 5);
    }
    assert_consistent(&space, &alloc, &global, 1, 3);

    global.register_process(2, MemoryLimits::unlimited());
    let (mut space2, mut alloc2) = new_space();
    let va2 = space2.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();
    expect_handled(space2.handle_fault(va2, true, false, &mut alloc2));
    assert!(global.sync_process_from_space(2, &space2, 2));
    assert_consistent(&space2, &alloc2, &global, 2, 2);
    let g = global.global_usage();
    assert_eq!(g.process_count, 2);
    assert_eq!(g.resident_pages, 3);
    assert_eq!(g.vma_count, space.areas.len() + space2.areas.len());
    assert_eq!(g.fd_count, 5);
    assert_eq!(g.anon_resident_pages, 1);

    let removed = global.remove_process(2).unwrap();
    assert_eq!(removed.pid, 2);
    assert_eq!(global.global_usage().process_count, 1);
    assert_eq!(global.global_usage().resident_pages, 2);

    // Peak and invariant survive shrinking usage.
    assert_eq!(space.resource_usage(3).resident_pages, 2);
}

#[test]
fn limits_reject_without_allocating_or_leaking() {
    let (mut space, mut alloc) = new_space();
    let mut limits = MemoryLimits {
        max_resident_pages: Some(3),
        max_anon_pages: Some(2),
        max_private_dirty_pages: Some(1),
        max_vmas: Some(2),
        max_fds: Some(2),
        ..MemoryLimits::default()
    };

    let anon = space
        .map_anon_limited(0, 3 * PAGE, PTE_R | PTE_W, &limits)
        .unwrap();
    expect_handled(space.handle_fault_limited(anon, true, false, &mut alloc, &mut limits));
    expect_handled(space.handle_fault_limited(anon + PAGE, true, false, &mut alloc, &mut limits));
    let before_live = alloc.live_count();
    let before_usage = space.usage;
    let before_attempts = alloc.alloc_attempts;
    assert_eq!(
        space.handle_fault_limited(anon + 2 * PAGE, true, false, &mut alloc, &mut limits),
        FaultResolution::AdmissionDenied(-ENOMEM)
    );
    assert_eq!(alloc.live_count(), before_live);
    assert_eq!(alloc.alloc_attempts, before_attempts);
    assert_eq!(space.usage, before_usage);
    assert_eq!(space.usage.anon_resident_pages, 2);
    assert!(space.page_table.query(anon + 2 * PAGE).is_none());

    // VMA limit applies before insertion.
    let dirty = space
        .map_file_limited(0, 2 * PAGE, PTE_R | PTE_W, 9, 0, 2 * PAGE, true, &limits)
        .unwrap();
    let gen = space.vma_gen;
    assert_eq!(
        space.map_anon_limited(0, PAGE, PTE_R, &limits),
        Err(-ENOMEM)
    );
    assert_eq!(
        space.map_file_limited(0, PAGE, PTE_R, 10, 0, PAGE, false, &limits),
        Err(-ENOMEM)
    );
    assert_eq!(space.vma_gen, gen);
    assert_eq!(space.areas.len(), 2);

    // Dirty file admission: resident limit is hit at page 0 (resident=3), so test the
    // private-dirty-specific limit on a fresh space below.
    let req = expect_async(space.handle_fault(dirty, true, false, &mut alloc));
    let frame = alloc.alloc_zeroed_frame().unwrap();
    space.complete_file_fault(&req, frame, &mut alloc).unwrap();
    assert_eq!(space.usage.resident_pages, 3);
    let before_live = alloc.live_count();
    assert_eq!(
        space.handle_fault_limited(dirty + PAGE, true, false, &mut alloc, &mut limits),
        FaultResolution::AdmissionDenied(-ENOMEM)
    );
    assert_eq!(alloc.live_count(), before_live);
    assert_eq!(space.usage.resident_pages, 3);

    let mut dirty_limits = MemoryLimits {
        max_private_dirty_pages: Some(1),
        ..MemoryLimits::default()
    };
    let (mut s2, mut a2) = new_space();
    let f2 = s2
        .map_file_limited(
            0,
            2 * PAGE,
            PTE_R | PTE_W,
            11,
            0,
            2 * PAGE,
            true,
            &dirty_limits,
        )
        .unwrap();
    let req = expect_async(s2.handle_fault_limited(f2, true, false, &mut a2, &mut dirty_limits));
    let frame = a2.alloc_zeroed_frame().unwrap();
    s2.complete_file_fault(&req, frame, &mut a2).unwrap();
    let before = a2.live_count();
    assert_eq!(
        s2.handle_fault_limited(f2 + PAGE, true, false, &mut a2, &mut dirty_limits),
        FaultResolution::AdmissionDenied(-ENOMEM)
    );
    assert_eq!(a2.live_count(), before);
    assert_eq!(s2.usage.private_dirty_file_pages, 1);

    // Clean file limit rejects before async fault reservation.
    let mut clean_limits = MemoryLimits {
        max_clean_file_pages: Some(1),
        ..MemoryLimits::default()
    };
    let (mut s3, mut a3) = new_space();
    let f3 = s3
        .map_file_limited(0, 2 * PAGE, PTE_R, 12, 0, 2 * PAGE, false, &clean_limits)
        .unwrap();
    let req = expect_async(s3.handle_fault_limited(f3, false, false, &mut a3, &mut clean_limits));
    let frame = a3.alloc_zeroed_frame().unwrap();
    s3.complete_file_fault(&req, frame, &mut a3).unwrap();
    assert_eq!(
        s3.handle_fault_limited(f3 + PAGE, false, false, &mut a3, &mut clean_limits),
        FaultResolution::AdmissionDenied(-ENOMEM)
    );
    assert_eq!(a3.live_count(), 1);
    assert_eq!(s3.usage.clean_file_pages, 1);

    // File-page limit covers clean + dirty totals.
    let mut file_limits = MemoryLimits {
        max_file_pages: Some(1),
        ..MemoryLimits::default()
    };
    let (mut s4, mut a4) = new_space();
    let c4 = s4
        .map_file_limited(0, PAGE, PTE_R, 13, 0, PAGE, false, &file_limits)
        .unwrap();
    let d4 = s4
        .map_file_limited(0, PAGE, PTE_R | PTE_W, 14, 0, PAGE, true, &file_limits)
        .unwrap();
    let req = expect_async(s4.handle_fault_limited(c4, false, false, &mut a4, &mut file_limits));
    let frame = a4.alloc_zeroed_frame().unwrap();
    s4.complete_file_fault(&req, frame, &mut a4).unwrap();
    assert_eq!(
        s4.handle_fault_limited(d4, true, false, &mut a4, &mut file_limits),
        FaultResolution::AdmissionDenied(-ENOMEM)
    );
    assert_eq!(a4.live_count(), 1);
    assert_eq!(s4.usage.file_resident_pages, 1);

    // Pure limit report fields and FD errors.
    let usage = ResourceUsage {
        resident_pages: 3,
        anon_resident_pages: 3,
        peak_resident_pages: 3,
        vma_count: 1,
        fd_count: 2,
        ..ResourceUsage::default()
    };
    let exceed = limits
        .check_add(ResourceKind::AnonPages, &usage, 1)
        .unwrap_err();
    assert_eq!(
        exceed,
        LimitExceeded {
            kind: ResourceKind::AnonPages,
            limit: 2,
            current: 3,
            requested: 4,
        }
    );
    assert_eq!(exceed.errno(), -ENOMEM);
    let mut acct = ProcessAccount::new(1, limits);
    acct.set_usage(ResourceUsage {
        vma_count: 2,
        fd_count: 2,
        ..ResourceUsage::default()
    });
    let fd_err = acct.commit_add(ResourceKind::Fds, 1).unwrap_err();
    assert_eq!(fd_err.kind, ResourceKind::Fds);
    assert_eq!(fd_err.errno(), -EMFILE);
    assert_eq!(acct.usage.fd_count, 2);
    assert!(acct.check_limits().is_ok());
    acct.set_fd_count(3);
    assert_eq!(acct.check_limits().unwrap_err().kind, ResourceKind::Fds);
    // Unlimited limits always admit.
    assert!(MemoryLimits::unlimited().check_usage(&usage).is_ok());
}

/// Reclaimer that returns zero and counts calls.
struct ZeroReclaimer {
    calls: usize,
}

impl CleanPageReclaimer for ZeroReclaimer {
    fn reclaim_clean_pages(
        &mut self,
        _alloc: &mut dyn FrameAllocator,
        _target_pages: usize,
    ) -> usize {
        self.calls += 1;
        0
    }
}

/// Reclaimer that claims to free one page per call without touching the allocator.
struct FakeReclaimer {
    calls: usize,
}

impl CleanPageReclaimer for FakeReclaimer {
    fn reclaim_clean_pages(
        &mut self,
        _alloc: &mut dyn FrameAllocator,
        _target_pages: usize,
    ) -> usize {
        self.calls += 1;
        1
    }
}

/// Allocator that always fails, to test bounded reclaim rounds.
struct AlwaysFailAlloc {
    attempts: usize,
}

impl FrameAllocator for AlwaysFailAlloc {
    fn alloc_zeroed_frame(&mut self) -> Option<u64> {
        self.attempts += 1;
        None
    }

    fn free_frame(&mut self, _pa: u64) -> Result<(), i32> {
        Ok(())
    }
}

#[test]
fn oom_reclaims_clean_pages_first_and_never_touches_dirty_or_anon() {
    let mut alloc = MockFrameAllocator::with_limit(4);
    let (mut space, _) = new_space();
    let anon = space.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();
    let dirty = space
        .map_file(0, PAGE, PTE_R | PTE_W, 20, 0, PAGE, true)
        .unwrap();
    let clean = space
        .map_file(0, 2 * PAGE, PTE_R, 21, 0, 2 * PAGE, false)
        .unwrap();
    expect_handled(space.handle_fault(anon, true, false, &mut alloc));
    fault_file(&mut space, &mut alloc, dirty, true);
    fault_file(&mut space, &mut alloc, clean, false);
    fault_file(&mut space, &mut alloc, clean + PAGE, false);
    assert_eq!(alloc.live_count(), 4);
    assert_eq!(space.usage.clean_file_pages, 2);
    assert_eq!(space.usage.private_dirty_file_pages, 1);
    assert_eq!(space.usage.anon_resident_pages, 1);
    let anon_pa = space.page_table.query(anon).unwrap().pa;
    let dirty_pa = space.page_table.query(dirty).unwrap().pa;

    let policy = OomPolicy {
        reclaim_target_pages: 1,
        max_reclaim_rounds: 4,
        victim_selection: VictimSelection::OverLimit,
        min_victim_pages: 1,
    };
    let accounts = BTreeMap::new();
    let attempts_before = alloc.alloc_attempts;
    let outcome = policy.allocate_frame(&mut alloc, &mut space, &mut NoopTerminator, &accounts);
    assert!(outcome.succeeded());
    let new_pa = outcome.frame_pa.unwrap();
    assert_eq!(outcome.reclaim_rounds, 1);
    assert_eq!(outcome.reclaimed_pages, 1);
    assert_eq!(outcome.terminated_victim, None);
    assert_eq!(alloc.alloc_attempts, attempts_before + 2);
    assert_eq!(alloc.live_count(), 4);
    assert_eq!(space.usage.resident_pages, 3);
    assert_eq!(space.usage.clean_file_pages, 1);
    assert_eq!(space.usage.private_dirty_file_pages, 1);
    assert_eq!(space.usage.anon_resident_pages, 1);
    assert!(space.page_table.query(anon).is_some());
    assert!(space.page_table.query(dirty).is_some());
    assert!(alloc.is_live(anon_pa));
    assert!(alloc.is_live(dirty_pa));

    // Repeated reclaim drains remaining clean pages only; dirty/anon stay mapped.
    let reclaimed = space.reclaim_clean_file_pages(&mut alloc, 10);
    assert_eq!(reclaimed, 1);
    assert_eq!(space.usage.clean_file_pages, 0);
    assert_eq!(space.usage.resident_pages, 2);
    assert_eq!(alloc.live_count(), 3);
    assert!(alloc.is_live(anon_pa));
    assert!(alloc.is_live(dirty_pa));
    assert!(alloc.is_live(new_pa));
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 10), 0);
    assert_eq!(alloc.free_calls, 2);
    assert_eq!(alloc.free_frame(new_pa), Ok(()));
    assert_eq!(alloc.live_count(), 2);
}

#[test]
fn oom_reject_and_bounded_reclaim_do_not_leak_or_panic() {
    // No clean pages: allocation is rejected without evicting anon/dirty pages.
    let mut alloc = MockFrameAllocator::with_limit(2);
    let (mut space, _) = new_space();
    let anon = space.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();
    let dirty = space
        .map_file(0, PAGE, PTE_R | PTE_W, 22, 0, PAGE, true)
        .unwrap();
    expect_handled(space.handle_fault(anon, true, false, &mut alloc));
    fault_file(&mut space, &mut alloc, dirty, true);
    assert_eq!(alloc.live_count(), 2);
    let accounts = BTreeMap::new();
    let policy = OomPolicy::default();
    for _ in 0..16 {
        let outcome = policy.allocate_frame(&mut alloc, &mut space, &mut NoopTerminator, &accounts);
        assert_eq!(outcome.frame_pa, None);
        assert_eq!(outcome.into_result(), Err(-ENOMEM));
        assert_eq!(outcome.reclaimed_pages, 0);
        assert_eq!(outcome.terminated_victim, None);
        assert_eq!(alloc.live_count(), 2);
        assert_eq!(space.usage.resident_pages, 2);
        assert!(space.page_table.query(anon).is_some());
        assert!(space.page_table.query(dirty).is_some());
    }

    // Reclaimer reporting zero stops after one call even with max_rounds > 1.
    let mut zero = ZeroReclaimer { calls: 0 };
    let mut fail_alloc = AlwaysFailAlloc { attempts: 0 };
    let policy = OomPolicy {
        reclaim_target_pages: 8,
        max_reclaim_rounds: 5,
        victim_selection: VictimSelection::Never,
        min_victim_pages: 1,
    };
    let outcome = policy.allocate_frame(&mut fail_alloc, &mut zero, &mut NoopTerminator, &accounts);
    assert_eq!(outcome.frame_pa, None);
    assert_eq!(zero.calls, 1);
    assert_eq!(outcome.reclaim_rounds, 1);
    assert_eq!(fail_alloc.attempts, 1);

    // Reclaimer reporting progress is bounded by max_reclaim_rounds.
    let mut fake = FakeReclaimer { calls: 0 };
    let mut fail_alloc = AlwaysFailAlloc { attempts: 0 };
    let policy = OomPolicy {
        reclaim_target_pages: 8,
        max_reclaim_rounds: 3,
        victim_selection: VictimSelection::Never,
        min_victim_pages: 1,
    };
    let outcome = policy.allocate_frame(&mut fail_alloc, &mut fake, &mut NoopTerminator, &accounts);
    assert_eq!(outcome.frame_pa, None);
    assert_eq!(fake.calls, 3);
    assert_eq!(outcome.reclaim_rounds, 3);
    assert_eq!(outcome.reclaimed_pages, 3);
    assert_eq!(fail_alloc.attempts, 4);

    // Low-watermark helper.
    assert_eq!(policy.proactive_reclaim_target(100, 101), 8);
    assert_eq!(policy.proactive_reclaim_target(101, 101), 0);
    assert_eq!(policy.proactive_reclaim_target(200, 101), 0);
}

fn account_with_usage(pid: u64, limits: MemoryLimits, anon_pages: usize) -> ProcessAccount {
    let mut account = ProcessAccount::new(pid, limits);
    account.set_usage(ResourceUsage {
        resident_pages: anon_pages,
        anon_resident_pages: anon_pages,
        peak_resident_pages: anon_pages,
        vma_count: if anon_pages == 0 { 0 } else { 1 },
        ..ResourceUsage::default()
    });
    account
}

#[test]
fn oom_victim_selection_policy() {
    let mut accounts = BTreeMap::new();
    accounts.insert(
        1,
        account_with_usage(
            1,
            MemoryLimits {
                max_anon_pages: Some(5),
                ..MemoryLimits::default()
            },
            3,
        ),
    );
    accounts.insert(
        2,
        account_with_usage(
            2,
            MemoryLimits {
                max_anon_pages: Some(1),
                ..MemoryLimits::default()
            },
            2,
        ),
    );
    accounts.insert(
        3,
        account_with_usage(
            3,
            MemoryLimits {
                max_anon_pages: Some(2),
                ..MemoryLimits::default()
            },
            5,
        ),
    );
    accounts.insert(
        4,
        account_with_usage(
            4,
            MemoryLimits {
                max_anon_pages: Some(1),
                ..MemoryLimits::default()
            },
            2,
        ),
    );

    let policy = OomPolicy {
        victim_selection: VictimSelection::OverLimit,
        ..OomPolicy::default()
    };
    // pid 3 has the largest page overage (3 pages).
    assert_eq!(policy.select_victim(&accounts), Some(3));

    // Tie on overage/resident picks the smallest pid.
    accounts.remove(&3);
    assert_eq!(policy.select_victim(&accounts), Some(2));

    // OverLimit refuses to kill when nobody exceeds limits.
    let mut within = BTreeMap::new();
    within.insert(8, account_with_usage(8, MemoryLimits::unlimited(), 4));
    within.insert(9, account_with_usage(9, MemoryLimits::unlimited(), 2));
    assert_eq!(policy.select_victim(&within), None);

    let largest = OomPolicy {
        victim_selection: VictimSelection::OverLimitThenLargestResident,
        min_victim_pages: 2,
        ..OomPolicy::default()
    };
    assert_eq!(largest.select_victim(&within), Some(8));
    let with_min = OomPolicy {
        victim_selection: VictimSelection::OverLimitThenLargestResident,
        min_victim_pages: 5,
        ..OomPolicy::default()
    };
    assert_eq!(with_min.select_victim(&within), None);
    let never = OomPolicy {
        victim_selection: VictimSelection::Never,
        ..OomPolicy::default()
    };
    assert_eq!(never.select_victim(&accounts), None);

    // FD/VMA limit breach still marks a process as over-limit for victim selection.
    let mut fd_accounts = BTreeMap::new();
    let mut fd_acct = account_with_usage(
        5,
        MemoryLimits {
            max_fds: Some(1),
            ..MemoryLimits::default()
        },
        0,
    );
    fd_acct.usage.fd_count = 2;
    fd_accounts.insert(5, fd_acct);
    assert_eq!(policy.select_victim(&fd_accounts), Some(5));
    assert_eq!(fd_accounts.get(&5).unwrap().over_limit_pages(), 0);
}

struct MockVictimTerminator {
    space: AddressSpace<MockPageTable>,
    va: u64,
    len: u64,
    victim_pid: u64,
    calls: usize,
    succeed: bool,
}

impl OomVictimTerminator for MockVictimTerminator {
    fn terminate_victim(&mut self, mut alloc: &mut dyn FrameAllocator, victim: u64) -> bool {
        self.calls += 1;
        if !self.succeed || victim != self.victim_pid {
            return false;
        }
        self.space.munmap(self.va, self.len, &mut alloc).is_ok()
    }
}

#[test]
fn oom_terminates_selected_over_limit_victim_and_retries() {
    let mut alloc = MockFrameAllocator::with_limit(2);
    let (mut victim_space, _) = new_space();
    let va = victim_space.map_anon(0, 2 * PAGE, PTE_R | PTE_W).unwrap();
    for page in 0..2 {
        expect_handled(victim_space.handle_fault(va + page * PAGE, true, false, &mut alloc));
    }
    assert_eq!(alloc.live_count(), 2);

    let mut accounts = BTreeMap::new();
    accounts.insert(
        7,
        account_with_usage(
            7,
            MemoryLimits {
                max_anon_pages: Some(1),
                max_resident_pages: Some(1),
                ..MemoryLimits::default()
            },
            2,
        ),
    );
    let mut terminator = MockVictimTerminator {
        space: victim_space,
        va,
        len: 2 * PAGE,
        victim_pid: 7,
        calls: 0,
        succeed: true,
    };
    let policy = OomPolicy {
        reclaim_target_pages: 0,
        victim_selection: VictimSelection::OverLimit,
        ..OomPolicy::default()
    };
    let outcome = policy.allocate_frame(&mut alloc, &mut NoopReclaimer, &mut terminator, &accounts);
    assert!(outcome.succeeded());
    assert_eq!(outcome.terminated_victim, Some(7));
    assert_eq!(terminator.calls, 1);
    assert_eq!(alloc.live_count(), 1);
    assert_eq!(terminator.space.usage.resident_pages, 0);
    assert!(terminator.space.areas.is_empty());
    assert!(terminator.space.page_table.entries.is_empty());

    // Terminator refusing/failing victim selection leaves allocator untouched.
    let mut alloc2 = MockFrameAllocator::with_limit(1);
    let _occupied = alloc2.alloc_zeroed_frame().unwrap();
    let (vs2, _) = new_space();
    let mut refusing = MockVictimTerminator {
        space: vs2,
        va,
        len: 2 * PAGE,
        victim_pid: 7,
        calls: 0,
        succeed: false,
    };
    let outcome2 = policy.allocate_frame(&mut alloc2, &mut NoopReclaimer, &mut refusing, &accounts);
    assert_eq!(outcome2.frame_pa, None);
    assert_eq!(outcome2.terminated_victim, None);
    assert_eq!(refusing.calls, 1);
    assert_eq!(alloc2.live_count(), 1);

    // No victim policy never invokes the terminator.
    let mut terminator3 = MockVictimTerminator {
        space: AddressSpace::new(MockPageTable::default()),
        va,
        len: 2 * PAGE,
        victim_pid: 7,
        calls: 0,
        succeed: true,
    };
    let no_victim = OomPolicy {
        reclaim_target_pages: 0,
        victim_selection: VictimSelection::Never,
        ..OomPolicy::default()
    };
    let outcome3 =
        no_victim.allocate_frame(&mut alloc2, &mut NoopReclaimer, &mut terminator3, &accounts);
    assert_eq!(outcome3.frame_pa, None);
    assert_eq!(terminator3.calls, 0);
}

#[test]
fn pressure_loop_no_leak_double_free_or_accounting_drift() {
    let mut alloc = MockFrameAllocator::default();
    let (mut space, _) = new_space();
    for i in 0..120u64 {
        // Anonymous page with injected page-table map failure occasionally.
        let anon = space.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();
        let live_before = alloc.live_count();
        if i % 7 == 0 {
            space.page_table.fail_next_map = true;
            assert_eq!(
                space.handle_fault(anon, true, false, &mut alloc),
                FaultResolution::MapFailed(-ENOMEM)
            );
            assert_eq!(alloc.live_count(), live_before);
            assert!(space.page_table.query(anon).is_none());
        } else {
            expect_handled(space.handle_fault(anon, true, false, &mut alloc));
            assert_eq!(alloc.live_count(), live_before + 1);
        }
        assert_eq!(space.usage.resident_pages, alloc.live_count());
        assert!(ResourceUsage::from_space(&space, 0).invariant_holds());
        space.munmap(anon, PAGE, &mut alloc).unwrap();

        // Clean file page with injected frame allocation failure occasionally.
        let clean = space
            .map_file(0, PAGE, PTE_R, 100 + i, 0, PAGE, false)
            .unwrap();
        let req = expect_async(space.handle_fault(clean, false, false, &mut alloc));
        if i % 5 == 0 {
            alloc.fail_next_alloc = true;
            assert_eq!(alloc.alloc_zeroed_frame(), None);
            // Caller drops the async completion without a frame: no mapping/accounting changes.
            assert!(space.page_table.query(clean).is_none());
        } else {
            let frame = alloc.alloc_zeroed_frame().unwrap();
            space.complete_file_fault(&req, frame, &mut alloc).unwrap();
            if i % 3 == 0 {
                assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 1), 1);
            }
        }
        assert_eq!(space.usage.resident_pages, alloc.live_count());
        assert!(ResourceUsage::from_space(&space, 0).invariant_holds());
        space.munmap(clean, PAGE, &mut alloc).unwrap();

        // Private dirty file page, then mprotect cycles and unmap.
        let dirty = space
            .map_file(0, PAGE, PTE_R | PTE_W, 200 + i, 0, PAGE, true)
            .unwrap();
        fault_file(&mut space, &mut alloc, dirty, true);
        space.mprotect(dirty, PAGE, PTE_R, &mut alloc).unwrap();
        space
            .mprotect(dirty, PAGE, PTE_R | PTE_W, &mut alloc)
            .unwrap();
        assert_eq!(space.usage.private_dirty_file_pages, 1);
        assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 4), 0);
        space.munmap(dirty, PAGE, &mut alloc).unwrap();

        assert_eq!(alloc.live_count(), 0);
        assert_eq!(space.usage.resident_pages, 0);
        assert!(space.areas.is_empty());
        let u = ResourceUsage::from_space(&space, 0);
        assert!(u.invariant_holds());
        assert_eq!(u.resident_pages, 0);
    }

    // Mock allocator rejects invalid/double frees without corrupting live state.
    let pa = alloc.alloc_zeroed_frame().unwrap();
    assert_eq!(alloc.free_frame(pa), Ok(()));
    assert_eq!(alloc.free_frame(pa), Err(-EINVAL));
    assert_eq!(alloc.free_frame(0), Err(-EINVAL));
    assert_eq!(alloc.free_frame(pa + 1), Err(-EINVAL));
    assert_eq!(alloc.live_count(), 0);

    // Default low watermark respects SPEC cap and scaling.
    assert_eq!(default_low_watermark_frames(131_072), 6144);
    assert_eq!(
        default_low_watermark_frames(1_000_000),
        LOW_WATERMARK_CAP_PAGES
    );
    assert_eq!(default_low_watermark_frames(64), 3);
    assert_eq!(default_low_watermark_frames(0), 0);
}

#[test]
fn msync_clean_ro_private_dirty_and_validation() {
    // Clean read-only file mapping.
    let (mut space, mut alloc) = new_space();
    let clean = space
        .map_file(0, 2 * PAGE, PTE_R, 30, 0, 2 * PAGE, false)
        .unwrap();
    fault_file(&mut space, &mut alloc, clean, false);
    fault_file(&mut space, &mut alloc, clean + PAGE, false);
    assert_eq!(space.usage.clean_file_pages, 2);
    let report = space.msync(clean, 2 * PAGE, MS_SYNC, &mut alloc).unwrap();
    assert_eq!(report.pages_checked, 2);
    assert_eq!(report.clean_resident_pages, 2);
    assert_eq!(report.private_dirty_resident_pages, 0);
    assert_eq!(report.invalidated_pages, 0);
    assert_eq!(alloc.live_count(), 2);

    // MS_INVALIDATE on one page drops only that clean resident page.
    let report = space
        .msync(clean, PAGE, MS_ASYNC | MS_INVALIDATE, &mut alloc)
        .unwrap();
    assert_eq!(report.invalidated_pages, 1);
    assert_eq!(alloc.live_count(), 1);
    assert!(space.page_table.query(clean).is_none());
    assert!(space.page_table.query(clean + PAGE).is_some());
    assert_eq!(space.usage.clean_file_pages, 1);
    assert_eq!(space.usage.resident_pages, 1);

    // Whole range includes a nonresident page and invalidates remaining clean page.
    let report = space
        .msync(clean, 2 * PAGE, MS_SYNC | MS_INVALIDATE, &mut alloc)
        .unwrap();
    assert_eq!(report.pages_checked, 2);
    assert_eq!(report.clean_resident_pages, 1);
    assert_eq!(report.invalidated_pages, 1);
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
    assert_eq!(space.areas.len(), 1);
    // Re-faulting after invalidation works.
    fault_file(&mut space, &mut alloc, clean, false);
    assert_eq!(alloc.live_count(), 1);

    // Private-writable file mapping: memory-only dirty pages, never written back.
    let (mut ps, mut pa_alloc) = new_space();
    let private = ps
        .map_file(0, 2 * PAGE, PTE_R | PTE_W, 31, 0, 2 * PAGE, true)
        .unwrap();
    let report = ps.msync(private, 2 * PAGE, MS_SYNC, &mut pa_alloc).unwrap();
    assert_eq!(report.pages_checked, 2);
    assert_eq!(report.private_dirty_resident_pages, 0);
    assert_eq!(report.invalidated_pages, 0);
    fault_file(&mut ps, &mut pa_alloc, private, true);
    assert_eq!(ps.usage.private_dirty_file_pages, 1);
    assert_eq!(ps.usage.clean_file_pages, 0);
    assert_eq!(
        ps.msync(private, 2 * PAGE, MS_SYNC, &mut pa_alloc),
        Err(-ENOTSUP)
    );
    assert_eq!(
        ps.msync(private, 2 * PAGE, MS_ASYNC, &mut pa_alloc),
        Err(-ENOTSUP)
    );
    assert_eq!(
        ps.msync(private, 2 * PAGE, MS_SYNC | MS_INVALIDATE, &mut pa_alloc),
        Err(-EBUSY)
    );
    assert_eq!(pa_alloc.live_count(), 1);
    assert!(ps.page_table.query(private).is_some());
    assert_eq!(ps.reclaim_clean_file_pages(&mut pa_alloc, 4), 0);
    assert_eq!(pa_alloc.live_count(), 1);

    // mprotect RO -> RW -> RO must not promote private dirty back to reclaimable clean.
    let (mut ms, mut ma) = new_space();
    let page = ms.map_file(0, PAGE, PTE_R, 32, 0, PAGE, false).unwrap();
    fault_file(&mut ms, &mut ma, page, false);
    assert_eq!(ms.usage.clean_file_pages, 1);
    ms.mprotect(page, PAGE, PTE_R | PTE_W, &mut ma).unwrap();
    ms.mprotect(page, PAGE, PTE_R, &mut ma).unwrap();
    assert_eq!(ms.usage.clean_file_pages, 0);
    assert_eq!(ms.usage.private_dirty_file_pages, 1);
    assert_eq!(ms.msync(page, PAGE, MS_SYNC, &mut ma), Err(-ENOTSUP));
    assert_eq!(ms.reclaim_clean_file_pages(&mut ma, 4), 0);
    assert!(ms.page_table.query(page).is_some());

    // Mixed clean + dirty range fails sync without mutating/invalidating clean pages.
    let (mut xs, mut xa) = new_space();
    let xclean = xs.map_file(0, PAGE, PTE_R, 33, 0, PAGE, false).unwrap();
    let xdirty = xs
        .map_file(0, PAGE, PTE_R | PTE_W, 34, 0, PAGE, true)
        .unwrap();
    fault_file(&mut xs, &mut xa, xclean, false);
    fault_file(&mut xs, &mut xa, xdirty, true);
    assert_eq!(
        xs.msync(xclean, 2 * PAGE, MS_SYNC | MS_INVALIDATE, &mut xa),
        Err(-EBUSY)
    );
    assert_eq!(xs.usage.clean_file_pages, 1);
    assert!(xs.page_table.query(xclean).is_some());
    assert_eq!(xa.live_count(), 2);

    // Range validation and unsupported mapping boundaries.
    let (mut vs, mut va_alloc) = new_space();
    let vfile = vs
        .map_file(0, 2 * PAGE, PTE_R, 35, 0, 2 * PAGE, false)
        .unwrap();
    let vanon = vs.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();
    assert_eq!(
        vs.msync(vfile + 1, PAGE, MS_SYNC, &mut va_alloc),
        Err(-EINVAL)
    );
    assert_eq!(vs.msync(vfile, 0, MS_SYNC, &mut va_alloc), Err(-EINVAL));
    assert_eq!(vs.msync(vfile, PAGE, 0, &mut va_alloc), Err(-EINVAL));
    assert_eq!(
        vs.msync(vfile, PAGE, MS_ASYNC | MS_SYNC, &mut va_alloc),
        Err(-EINVAL)
    );
    assert_eq!(vs.msync(vfile, PAGE, 8, &mut va_alloc), Err(-EINVAL));
    assert_eq!(
        vs.msync(USER_VA_LIMIT - PAGE, 2 * PAGE, MS_SYNC, &mut va_alloc),
        Err(-ENOMEM)
    );
    assert_eq!(
        vs.msync(vfile + 10 * PAGE, PAGE, MS_SYNC, &mut va_alloc),
        Err(-ENOMEM)
    );
    assert_eq!(vs.msync(vanon, PAGE, MS_SYNC, &mut va_alloc), Err(-EINVAL));
    assert_eq!(
        vs.map_file_shared(0, PAGE, PTE_R, 36, 0, PAGE),
        Err(-ENOTSUP)
    );
    assert_eq!(vs.areas.len(), 2);
}

#[test]
fn cache_budget_boundaries_pressure_and_monotonicity() {
    let params = CacheBudgetParams::pagefs_default();
    assert_eq!(params.min_pages, DEFAULT_PAGEFS_CACHE_MIN_PAGES);
    assert_eq!(params.max_pages, DEFAULT_PAGEFS_CACHE_MAX_PAGES);
    assert_eq!(params.divisor, DEFAULT_PAGEFS_CACHE_DIVISOR);

    // Large machine scales then clamps at max_pages.
    let d = pagefs_cache_budget(131_072, 131_072, 6144);
    assert_eq!(d.pages, 1024);
    assert_eq!(d.pressure, CachePressure::Normal);

    // Mid pressure scales linearly: (50000 - 6144) / 64 = 685.
    let d = pagefs_cache_budget(131_072, 50_000, 6144);
    assert_eq!(d.pages, 685);
    assert_eq!(d.pressure, CachePressure::Normal);

    // Low band: usable 856 / 64 = 13 -> floored to min 16.
    let d = pagefs_cache_budget(131_072, 7000, 6144);
    assert_eq!(d.pages, 16);
    assert_eq!(d.pressure, CachePressure::Low);

    // Critical at/below low watermark yields zero budget.
    for (total, free, low) in [
        (131_072usize, 6144usize, 6144usize),
        (131_072, 6000, 6144),
        (131_072, 0, 6144),
        (0, 0, 0),
        (100, 10, 90),
    ] {
        let decision = pagefs_cache_budget(total, free, low);
        assert_eq!(decision.pages, 0, "total={total} free={free} low={low}");
        assert_eq!(decision.pressure, CachePressure::Critical);
    }
    assert_eq!(cache_pressure(100, 50, 10), CachePressure::Normal);
    assert_eq!(cache_pressure(100, 20, 10), CachePressure::Low);
    assert_eq!(cache_pressure(100, 10, 10), CachePressure::Critical);
    assert_eq!(cache_pressure(8, 8, 0), CachePressure::Normal);
    assert_eq!(cache_pressure(80, 8, 0), CachePressure::Low);

    // Inconsistent free > total is clamped to total; result never exceeds total/usable.
    let d = cache_budget_decision(1000, 5000, 0, params);
    assert_eq!(d.pages, 16); // 1000/64=15 -> floored to min 16
    assert!(d.pages <= 1000);
    assert_eq!(d.pressure, CachePressure::Normal);

    // Tiny machine cannot satisfy min_pages: falls back to raw scaled value (0 here).
    assert_eq!(cache_budget_pages(8, 8, 0, params), 0);
    assert_eq!(cache_budget_pages(12, 12, 0, params), 0);
    // Exactly min_pages usable triggers the floor.
    assert_eq!(
        cache_budget_pages(16, 16, 0, CacheBudgetParams::new(16, 1024, 64)),
        16
    );

    // max_pages = 0, divisor = 0 safety, min > max clamping, low > total.
    assert_eq!(
        cache_budget_pages(1000, 1000, 0, CacheBudgetParams::new(0, 0, 1)),
        0
    );
    assert_eq!(
        cache_budget_pages(1000, 1000, 0, CacheBudgetParams::new(0, 100, 0)),
        100
    );
    assert_eq!(
        cache_budget_pages(1000, 1000, 0, CacheBudgetParams::new(100, 10, 1)),
        10
    );
    assert_eq!(
        cache_budget_pages(100, 100, 500, CacheBudgetParams::new(0, 100, 1)),
        0
    );
    assert_eq!(
        cache_budget_pages(100, 100, 0, CacheBudgetParams::new(64, 1024, 1)),
        100
    );
    assert_eq!(
        cache_budget_pages(100, 100, 0, CacheBudgetParams::new(64, 1024, 64)),
        64
    );

    // Monotonic in free frames and bounded by usable/max.
    let total = 4096usize;
    let low = 512usize;
    let mut prev = 0usize;
    for free in 0..=total {
        let pages = cache_budget_pages(total, free, low, params);
        assert!(
            pages >= prev,
            "non-monotonic at free={free}: {pages} < {prev}"
        );
        assert!(pages <= DEFAULT_PAGEFS_CACHE_MAX_PAGES);
        if free <= low {
            assert_eq!(pages, 0);
        } else {
            assert!(pages <= free - low);
        }
        prev = pages;
    }
    assert_eq!(prev, (total - low) / DEFAULT_PAGEFS_CACHE_DIVISOR);
}

#[test]
fn oom_fanout_reclaims_across_multiple_address_spaces() {
    // Fill a 4-frame allocator with clean RO file pages owned by two spaces.
    let mut alloc = MockFrameAllocator::default();
    let (mut s1, _) = new_space();
    let (mut s2, _) = new_space();
    let f1 = s1
        .map_file(0, 2 * PAGE, PTE_R, 40, 0, 2 * PAGE, false)
        .unwrap();
    let f2 = s2
        .map_file(0, 2 * PAGE, PTE_R, 41, 0, 2 * PAGE, false)
        .unwrap();
    for p in 0..2 {
        fault_file(&mut s1, &mut alloc, f1 + p * PAGE, false);
        fault_file(&mut s2, &mut alloc, f2 + p * PAGE, false);
    }
    alloc.max_live = Some(4);
    assert_eq!(alloc.live_count(), 4);
    assert_eq!(s1.usage.clean_file_pages, 2);
    assert_eq!(s2.usage.clean_file_pages, 2);

    let accounts = BTreeMap::new();
    let policy = OomPolicy {
        reclaim_target_pages: 3,
        max_reclaim_rounds: 1,
        victim_selection: VictimSelection::Never,
        min_victim_pages: 1,
    };
    {
        let members: Vec<&mut dyn CleanPageReclaimer> = vec![&mut s1, &mut s2];
        let mut fan = FanoutReclaimer::new(members);
        let outcome = policy.allocate_frame(&mut alloc, &mut fan, &mut NoopTerminator, &accounts);
        assert!(outcome.succeeded());
        assert_eq!(outcome.reclaimed_pages, 3);
        assert_eq!(outcome.reclaim_rounds, 1);
        assert_eq!(outcome.terminated_victim, None);
    }
    // 3 clean pages were reclaimed across both processes and 1 fresh frame allocated.
    assert_eq!(alloc.live_count(), 2);
    assert_eq!(s1.usage.clean_file_pages, 0);
    assert_eq!(s2.usage.clean_file_pages, 1);
    assert_eq!(s1.usage.resident_pages, 0);
    assert_eq!(s2.usage.resident_pages, 1);

    // A member with zero clean pages must not prevent later members from reclaiming.
    let mut alloc2 = MockFrameAllocator::default();
    let (mut empty_space, _) = new_space();
    let (mut clean_space, _) = new_space();
    let cf = clean_space
        .map_file(0, PAGE, PTE_R, 42, 0, PAGE, false)
        .unwrap();
    fault_file(&mut clean_space, &mut alloc2, cf, false);
    alloc2.max_live = Some(1);
    assert_eq!(alloc2.live_count(), 1);
    let policy2 = OomPolicy {
        reclaim_target_pages: 1,
        max_reclaim_rounds: 1,
        victim_selection: VictimSelection::Never,
        min_victim_pages: 1,
    };
    {
        let members: Vec<&mut dyn CleanPageReclaimer> = vec![&mut empty_space, &mut clean_space];
        let mut fan = FanoutReclaimer::new(members);
        let outcome = policy2.allocate_frame(&mut alloc2, &mut fan, &mut NoopTerminator, &accounts);
        assert!(outcome.succeeded());
        assert_eq!(outcome.reclaimed_pages, 1);
    }
    assert_eq!(empty_space.usage.resident_pages, 0);
    assert_eq!(clean_space.usage.resident_pages, 0);
    assert_eq!(clean_space.usage.clean_file_pages, 0);
}

#[test]
fn address_space_release_all_frees_all_resident_frames_once() {
    let mut alloc = MockFrameAllocator::default();
    let (mut space, _) = new_space();
    let anon = space.map_anon(0, 2 * PAGE, PTE_R | PTE_W).unwrap();
    let clean = space.map_file(0, PAGE, PTE_R, 50, 0, PAGE, false).unwrap();
    let dirty = space
        .map_file(0, PAGE, PTE_R | PTE_W, 51, 0, PAGE, true)
        .unwrap();
    expect_handled(space.handle_fault(anon, true, false, &mut alloc));
    expect_handled(space.handle_fault(anon + PAGE, true, false, &mut alloc));
    fault_file(&mut space, &mut alloc, clean, false);
    fault_file(&mut space, &mut alloc, dirty, true);
    assert_eq!(alloc.live_count(), 4);
    assert_eq!(space.usage.resident_pages, 4);
    let gen_before = space.vma_gen;

    let released = space.release_all(&mut alloc).unwrap();
    assert_eq!(released, 4);
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
    assert_eq!(space.usage.anon_resident_pages, 0);
    assert_eq!(space.usage.file_resident_pages, 0);
    assert_eq!(space.usage.clean_file_pages, 0);
    assert_eq!(space.usage.private_dirty_file_pages, 0);
    assert!(space.areas.is_empty());
    assert!(space.clean_pages().is_empty());
    assert!(space.page_table.entries.is_empty());
    assert!(space.vma_gen > gen_before);
    assert!(ResourceUsage::from_space(&space, 0).invariant_holds());

    // Repeated release and destroy are idempotent and never double-free.
    assert_eq!(space.release_all(&mut alloc).unwrap(), 0);
    space.destroy(&mut alloc).unwrap();
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(alloc.free_calls, 4);
}

#[test]
fn cache_budget_zero_pressure_bypass_and_transition_no_spin() {
    // Simulate the PageFS cache policy decision surface over pressure transitions:
    // critical -> bypass (budget 0), recovering pressure -> grow, cap -> bounded.
    let params = CacheBudgetParams::pagefs_default();
    let total = 131_072usize;
    let low = 6144usize;
    let mut mock_cache: Vec<(u64, u8)> = Vec::new();
    let mut max_evictions = 0usize;
    for free in [0usize, 6144, 6200, 8000, 20_000, 60_000, total] {
        let budget = cache_budget_pages(total, free, low, params);
        if budget == 0 {
            mock_cache.clear();
            continue;
        }
        for slot in 0..budget.min(8) as u64 {
            if mock_cache.len() >= budget {
                max_evictions += mock_cache.len() - budget + 1;
                mock_cache.remove(0);
            }
            mock_cache.push((slot, slot as u8));
        }
        assert!(mock_cache.len() <= budget);
        assert!(budget <= params.max_pages);
    }
    // At the cap we inserted at most 8 pages per step; never spin/allocate above budget.
    assert!(max_evictions <= 64);
    assert_eq!(cache_budget_pages(total, low, low, params), 0);
}
