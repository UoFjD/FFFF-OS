use os_vm_host_tests::vm::{
    AddressSpace, BackingKind, FaultResolution, FrameAllocator, MockFrameAllocator, MockPageTable,
    PageMapping, PageTableOps, VirtRange, PTE_R, PTE_U, PTE_W, PTE_X, USER_VA_LIMIT,
};

const PAGE: u64 = 4096;
const MAP_BASE: u64 = 0x6000_0000;
const MMAP_END: u64 = 0x30_0000_0000;
const EINVAL: i32 = 22;
const ENOMEM: i32 = 12;
const EAGAIN: i32 = 11;
const EEXIST: i32 = 17;
const ENOENT: i32 = 2;
const EIO: i32 = 5;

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

fn expect_async(res: FaultResolution) -> os_vm_host_tests::vm::FileFaultRequest {
    match res {
        FaultResolution::AsyncFile(req) => req,
        other => panic!("expected AsyncFile, got {other:?}"),
    }
}

#[test]
fn virt_range_validation_and_overflow() {
    let r = VirtRange::new(0x6000_0000, 2 * PAGE).unwrap();
    assert_eq!(r.start, 0x6000_0000);
    assert_eq!(r.end, 0x6000_2000);
    assert_eq!(r.len(), 2 * PAGE);
    assert!(r.contains(0x6000_0000));
    assert!(r.contains(0x6000_1fff));
    assert!(!r.contains(0x6000_2000));
    let r2 = VirtRange::new(0x6000_1000, 2 * PAGE).unwrap();
    assert!(r.overlaps(&r2));
    assert!(!r.overlaps(&VirtRange::new(0x6000_2000, PAGE).unwrap()));

    assert_eq!(VirtRange::new(0x6000_0000, 0), Err(-EINVAL));
    assert_eq!(VirtRange::new(0x6000_0001, PAGE), Err(-EINVAL));
    assert_eq!(VirtRange::new(0x6000_0000, 0x1001), Err(-EINVAL));
    assert_eq!(VirtRange::new(0xffff_ffff_ffff_f000, 0x2000), Err(-ENOMEM));
    assert_eq!(VirtRange::new(0x003f_ffff_f000, 0x2000), Err(-ENOMEM));
    let rounded = VirtRange::from_len(0x6000_0000, 1).unwrap();
    assert_eq!(rounded.len(), PAGE);
    assert_eq!(VirtRange::from_len(0x6000_0001, 1), Err(-EINVAL));
    assert_eq!(VirtRange::from_len(0x6000_0000, 0), Err(-EINVAL));
    assert_eq!(
        VirtRange::from_len(0x003f_ffff_f000, PAGE).unwrap().end,
        USER_VA_LIMIT
    );
}

#[test]
fn anon_map_fault_unmap() {
    let (mut space, mut alloc) = new_space();
    let start = space.map_anon(0, 3 * PAGE, PTE_R | PTE_W).unwrap();
    assert_eq!(start, MAP_BASE);
    assert_eq!(space.areas.len(), 1);
    let vma = space.find_vma(start).unwrap();
    assert_eq!(vma.range, VirtRange::new(start, 3 * PAGE).unwrap());
    assert_eq!(vma.flags, PTE_R | PTE_W);
    assert_eq!(vma.backing.kind(), BackingKind::Anon);
    assert_eq!(vma.offset, 0);

    // Lazy VMA creation does not allocate or map pages.
    assert_eq!(alloc.live_count(), 0);
    assert!(space.page_table.query(start).is_none());
    assert_eq!(space.usage.resident_pages, 0);

    expect_handled(space.handle_fault(start + 16, true, false, &mut alloc));
    let mapping = space.page_table.query(start).unwrap();
    assert_eq!(mapping.flags, PTE_R | PTE_W | PTE_U);
    assert!(alloc.is_live(mapping.pa));
    assert_eq!(alloc.live_count(), 1);
    assert_eq!(space.usage.resident_pages, 1);
    assert_eq!(space.usage.anon_resident_pages, 1);

    assert_eq!(
        space.handle_fault(start + 16, false, false, &mut alloc),
        FaultResolution::AlreadyMapped
    );

    space.munmap(start, 3 * PAGE, &mut alloc).unwrap();
    assert!(space.areas.is_empty());
    assert!(space.page_table.query(start).is_none());
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
    assert_eq!(space.usage.anon_resident_pages, 0);
}

#[test]
fn anon_permission_and_flag_validation() {
    let (mut space, mut alloc) = new_space();
    let gen0 = space.vma_gen;
    assert_eq!(space.map_anon(0, PAGE, 0), Err(-EINVAL));
    assert_eq!(space.map_anon(0, PAGE, PTE_W), Err(-EINVAL));
    assert_eq!(space.map_anon(0, PAGE, PTE_R | PTE_U), Err(-EINVAL));
    assert_eq!(space.map_anon(0, 0, PTE_R), Err(-EINVAL));
    assert_eq!(space.vma_gen, gen0);
    assert!(space.areas.is_empty());

    let start = space.map_anon(0, 2 * PAGE, PTE_R).unwrap();
    assert_eq!(
        space.handle_fault(start, true, false, &mut alloc),
        FaultResolution::PermissionDenied
    );
    assert_eq!(
        space.handle_fault(start, false, true, &mut alloc),
        FaultResolution::PermissionDenied
    );
    assert_eq!(alloc.live_count(), 0);
    assert!(space.page_table.query(start).is_none());

    expect_handled(space.handle_fault(start + PAGE, false, false, &mut alloc));
    assert_eq!(
        space.page_table.query(start + PAGE).unwrap().flags,
        PTE_R | PTE_U
    );

    let rx = space.map_anon(0, PAGE, PTE_R | PTE_X).unwrap();
    expect_handled(space.handle_fault(rx, false, true, &mut alloc));
    assert_eq!(
        space.page_table.query(rx).unwrap().flags,
        PTE_R | PTE_X | PTE_U
    );
}

#[test]
fn file_two_phase_fault_and_gen_invalidation() {
    let (mut space, mut alloc) = new_space();
    let hint = 0x7000_0000;
    // file_size = 0x2000 + 0x1500 = 0x3500
    let start = space
        .map_file(hint, 2 * PAGE, PTE_R, 42, 0x2000, 0x1500, false)
        .unwrap();
    assert_eq!(start, hint);

    let req = expect_async(space.handle_fault(start + 0x10, false, false, &mut alloc));
    assert_eq!(req.page_va, start);
    assert_eq!(req.file_id, 42);
    assert_eq!(req.file_off, 0x2000);
    assert_eq!(req.valid_bytes, 0x1000);
    assert_eq!(req.vma_flags, PTE_R);
    assert_eq!(req.vma_gen, space.vma_gen);
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
    assert_eq!(space.usage.file_faults, 0);

    // Simulate PageFS I/O allocating the page frame, then a concurrent VMA mutation.
    let stale_frame = alloc.alloc_zeroed_frame().unwrap();
    let gen_before = space.vma_gen;
    space.mprotect(start, PAGE, PTE_R, &mut alloc).unwrap();
    assert_ne!(space.vma_gen, gen_before);
    assert_eq!(
        space.complete_file_fault(&req, stale_frame, &mut alloc),
        Err(-EAGAIN)
    );
    assert!(!alloc.is_live(stale_frame));
    assert_eq!(alloc.live_count(), 0);
    assert!(space.page_table.query(start).is_none());
    assert_eq!(space.usage.resident_pages, 0);
    assert_eq!(space.usage.file_faults, 0);

    // A fresh classification uses the new generation and completes cleanly.
    let req2 = expect_async(space.handle_fault(start, false, false, &mut alloc));
    assert_eq!(req2.vma_gen, space.vma_gen);
    let frame = alloc.alloc_zeroed_frame().unwrap();
    space.complete_file_fault(&req2, frame, &mut alloc).unwrap();
    let mapping = space.page_table.query(start).unwrap();
    assert_eq!(mapping.pa, frame);
    assert_eq!(mapping.flags, PTE_R | PTE_U);
    assert!(alloc.is_live(frame));
    assert_eq!(space.usage.resident_pages, 1);
    assert_eq!(space.usage.file_resident_pages, 1);
    assert_eq!(space.usage.clean_file_pages, 1);
    assert_eq!(space.usage.file_faults, 1);
    assert_eq!(space.clean_pages().len(), 1);
    assert_eq!(space.clean_pages()[0].va, start);
    assert!(space.clean_pages()[0].referenced);
    assert_eq!(
        space.handle_fault(start, false, false, &mut alloc),
        FaultResolution::AlreadyMapped
    );

    // Second page has only 0x500 valid file bytes at EOF.
    let req3 = expect_async(space.handle_fault(start + PAGE, false, false, &mut alloc));
    assert_eq!(req3.file_off, 0x3000);
    assert_eq!(req3.valid_bytes, 0x500);
    let frame2 = alloc.alloc_zeroed_frame().unwrap();
    space
        .complete_file_fault(&req3, frame2, &mut alloc)
        .unwrap();
    assert_eq!(space.usage.resident_pages, 2);
    assert_eq!(space.usage.clean_file_pages, 2);

    // Double completion while already mapped frees the duplicate frame and retries.
    let dup = alloc.alloc_zeroed_frame().unwrap();
    assert_eq!(
        space.complete_file_fault(&req3, dup, &mut alloc),
        Err(-EAGAIN)
    );
    assert!(!alloc.is_live(dup));
    assert_eq!(space.page_table.query(start + PAGE).unwrap().pa, frame2);
}

#[test]
fn file_zero_tail_and_stale_after_munmap() {
    let (mut space, mut alloc) = new_space();
    let hint = 0x7100_0000;
    let start = space
        .map_file(hint, 2 * PAGE, PTE_R, 7, 0, 0x100, false)
        .unwrap();
    let req0 = expect_async(space.handle_fault(start, false, false, &mut alloc));
    assert_eq!(req0.valid_bytes, 0x100);
    let req1 = expect_async(space.handle_fault(start + PAGE, false, false, &mut alloc));
    assert_eq!(req1.file_off, PAGE);
    assert_eq!(req1.valid_bytes, 0);

    let frame1 = alloc.alloc_zeroed_frame().unwrap();
    space
        .complete_file_fault(&req1, frame1, &mut alloc)
        .unwrap();
    assert!(space.page_table.query(start + PAGE).is_some());

    // Unmap invalidates a still-pending request and completion frees its frame.
    let frame0 = alloc.alloc_zeroed_frame().unwrap();
    space.munmap(start, 2 * PAGE, &mut alloc).unwrap();
    assert_eq!(
        space.complete_file_fault(&req0, frame0, &mut alloc),
        Err(-EAGAIN)
    );
    assert!(!alloc.is_live(frame0));
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
    assert_eq!(space.usage.clean_file_pages, 0);
    assert!(space.clean_pages().is_empty());
}

#[test]
fn private_dirty_file_pages_are_not_clean_reclaimable() {
    let (mut space, mut alloc) = new_space();
    let hint = 0x7200_0000;
    let start = space
        .map_file(hint, PAGE, PTE_R | PTE_W, 9, 0, PAGE, true)
        .unwrap();
    let req = expect_async(space.handle_fault(start, true, false, &mut alloc));
    let frame = alloc.alloc_zeroed_frame().unwrap();
    space.complete_file_fault(&req, frame, &mut alloc).unwrap();
    assert_eq!(space.usage.resident_pages, 1);
    assert_eq!(space.usage.file_resident_pages, 1);
    assert_eq!(space.usage.private_dirty_file_pages, 1);
    assert_eq!(space.usage.clean_file_pages, 0);
    assert!(space.clean_pages().is_empty());
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 1), 0);
    assert!(space.page_table.query(start).is_some());
    assert!(alloc.is_live(frame));

    // Writable VMA flags also prevent clean classification even if backing flag is false.
    let dirty_by_flags = space
        .map_file(0x7200_1000, PAGE, PTE_R | PTE_W, 10, 0, PAGE, false)
        .unwrap();
    let req2 = expect_async(space.handle_fault(dirty_by_flags, true, false, &mut alloc));
    let frame2 = alloc.alloc_zeroed_frame().unwrap();
    space
        .complete_file_fault(&req2, frame2, &mut alloc)
        .unwrap();
    assert_eq!(space.usage.private_dirty_file_pages, 2);
    assert_eq!(space.usage.clean_file_pages, 0);
    assert!(space.clean_pages().is_empty());

    // Protecting a resident clean RO file page writable demotes it out of the clean list.
    let clean = space
        .map_file(0x7200_2000, PAGE, PTE_R, 11, 0, PAGE, false)
        .unwrap();
    let req3 = expect_async(space.handle_fault(clean, false, false, &mut alloc));
    let frame3 = alloc.alloc_zeroed_frame().unwrap();
    space
        .complete_file_fault(&req3, frame3, &mut alloc)
        .unwrap();
    assert_eq!(space.usage.clean_file_pages, 1);
    assert_eq!(space.clean_pages().len(), 1);
    space
        .mprotect(clean, PAGE, PTE_R | PTE_W, &mut alloc)
        .unwrap();
    assert_eq!(space.usage.clean_file_pages, 0);
    assert_eq!(space.usage.private_dirty_file_pages, 3);
    assert!(space.clean_pages().is_empty());
    assert_eq!(
        space.page_table.query(clean).unwrap().flags,
        PTE_R | PTE_W | PTE_U
    );
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 1), 0);
    assert!(space.page_table.query(clean).is_some());
}

#[test]
fn partial_munmap_splits_anon_vma_and_frees_only_covered_pages() {
    let (mut space, mut alloc) = new_space();
    let hint = 0x6000_0000;
    let start = space.map_anon(hint, 4 * PAGE, PTE_R | PTE_W).unwrap();
    expect_handled(space.handle_fault(start, true, false, &mut alloc));
    expect_handled(space.handle_fault(start + PAGE, true, false, &mut alloc));
    expect_handled(space.handle_fault(start + 2 * PAGE, true, false, &mut alloc));
    assert_eq!(alloc.live_count(), 3);

    space.munmap(start + PAGE, PAGE, &mut alloc).unwrap();
    assert!(space.page_table.query(start + PAGE).is_none());
    assert!(space.page_table.query(start).is_some());
    assert!(space.page_table.query(start + 2 * PAGE).is_some());
    assert_eq!(alloc.live_count(), 2);
    assert_eq!(space.usage.resident_pages, 2);
    assert_eq!(space.usage.anon_resident_pages, 2);
    assert_eq!(space.areas.len(), 2);

    let left = space.find_vma(start).unwrap();
    assert_eq!(left.range, VirtRange::new(start, PAGE).unwrap());
    assert_eq!(left.flags, PTE_R | PTE_W);
    let right = space.find_vma(start + 2 * PAGE).unwrap();
    assert_eq!(
        right.range,
        VirtRange::new(start + 2 * PAGE, 2 * PAGE).unwrap()
    );
    assert_eq!(right.flags, PTE_R | PTE_W);

    // Hole no longer has a VMA; remaining pages fault normally.
    assert_eq!(
        space.handle_fault(start + PAGE, false, false, &mut alloc),
        FaultResolution::NotMapped
    );
    expect_handled(space.handle_fault(start + 3 * PAGE, true, false, &mut alloc));
    assert_eq!(alloc.live_count(), 3);

    space.munmap(start, 4 * PAGE, &mut alloc).unwrap();
    assert!(space.areas.is_empty());
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
}

#[test]
fn partial_munmap_splits_file_vma_and_adjusts_offset() {
    let (mut space, mut alloc) = new_space();
    let hint = 0x7300_0000;
    let start = space
        .map_file(hint, 4 * PAGE, PTE_R, 13, 0x1000, 4 * PAGE, false)
        .unwrap();
    space.munmap(start + PAGE, PAGE, &mut alloc).unwrap();
    assert_eq!(space.areas.len(), 2);

    let left = space.find_vma(start).unwrap();
    assert_eq!(left.range, VirtRange::new(start, PAGE).unwrap());
    assert_eq!(left.offset, 0x1000);
    let right = space.find_vma(start + 2 * PAGE).unwrap();
    assert_eq!(
        right.range,
        VirtRange::new(start + 2 * PAGE, 2 * PAGE).unwrap()
    );
    assert_eq!(right.offset, 0x1000 + 2 * PAGE);

    let hole = space.handle_fault(start + PAGE, false, false, &mut alloc);
    assert_eq!(hole, FaultResolution::NotMapped);
    let req = expect_async(space.handle_fault(start + 2 * PAGE, false, false, &mut alloc));
    assert_eq!(req.file_off, 0x1000 + 2 * PAGE);
    let req_last = expect_async(space.handle_fault(start + 3 * PAGE, false, false, &mut alloc));
    assert_eq!(req_last.file_off, 0x1000 + 3 * PAGE);
}

#[test]
fn adjacent_anon_mappings_coalesce_into_one_vma() {
    let (mut space, mut alloc) = new_space();
    let a = space.map_anon(0, 3 * PAGE, PTE_R | PTE_W).unwrap();
    let b = space.map_anon(0, 4 * PAGE, PTE_R | PTE_W).unwrap();
    assert_eq!(b, a + 3 * PAGE);
    assert_eq!(space.areas.len(), 1);
    let vma = space.find_vma(a + 6 * PAGE).unwrap();
    assert_eq!(vma.range.start, a);
    assert_eq!(vma.range.end, a + 7 * PAGE);

    // Different flags must not coalesce.
    let c = space.map_anon(0, PAGE, PTE_R).unwrap();
    assert_eq!(c, a + 7 * PAGE);
    assert_eq!(space.areas.len(), 2);

    // Coalesced range still splits cleanly on partial munmap.
    expect_handled(space.handle_fault(a, true, false, &mut alloc));
    expect_handled(space.handle_fault(a + PAGE, true, false, &mut alloc));
    space.munmap(a, PAGE, &mut alloc).unwrap();
    assert!(space.find_vma(a).is_none());
    assert!(space.find_vma(a + PAGE).is_some());
    assert_eq!(alloc.live_count(), 1);
}

#[test]
fn mprotect_updates_resident_ptes_and_splits_vmas() {
    let (mut space, mut alloc) = new_space();

    // Resident pages: update in place without reallocating frames.
    let start = space
        .map_anon(0x6000_0000, 3 * PAGE, PTE_R | PTE_W)
        .unwrap();
    for page in 0..3 {
        expect_handled(space.handle_fault(start + page * PAGE, true, false, &mut alloc));
    }
    let pas: Vec<u64> = (0..3)
        .map(|i| space.page_table.query(start + i * PAGE).unwrap().pa)
        .collect();
    space.mprotect(start, 3 * PAGE, PTE_R, &mut alloc).unwrap();
    assert_eq!(space.areas.len(), 1);
    for (i, pa) in pas.iter().enumerate() {
        let m = space.page_table.query(start + (i as u64) * PAGE).unwrap();
        assert_eq!(m.pa, *pa);
        assert_eq!(m.flags, PTE_R | PTE_U);
    }
    assert_eq!(space.find_vma(start).unwrap().flags, PTE_R);
    assert_eq!(alloc.live_count(), 3);

    // Middle-page mprotect splits into three VMAs and controls future fault flags.
    let split = space
        .map_anon(0x6100_0000, 3 * PAGE, PTE_R | PTE_W)
        .unwrap();
    let gen_before = space.vma_gen;
    space
        .mprotect(split + PAGE, PAGE, PTE_R, &mut alloc)
        .unwrap();
    assert_ne!(space.vma_gen, gen_before);
    assert_eq!(space.areas.len(), 4); // 1 previous + 3 split pieces
    assert_eq!(space.find_vma(split).unwrap().flags, PTE_R | PTE_W);
    assert_eq!(space.find_vma(split + PAGE).unwrap().flags, PTE_R);
    assert_eq!(
        space.find_vma(split + 2 * PAGE).unwrap().flags,
        PTE_R | PTE_W
    );
    assert_eq!(
        space.handle_fault(split + PAGE, true, false, &mut alloc),
        FaultResolution::PermissionDenied
    );
    expect_handled(space.handle_fault(split + PAGE, false, false, &mut alloc));
    assert_eq!(
        space.page_table.query(split + PAGE).unwrap().flags,
        PTE_R | PTE_U
    );
    expect_handled(space.handle_fault(split, true, false, &mut alloc));
    assert_eq!(
        space.page_table.query(split).unwrap().flags,
        PTE_R | PTE_W | PTE_U
    );

    // Invalid protect flags reject before mutating generation or VMAs.
    let gen = space.vma_gen;
    assert_eq!(space.mprotect(split, PAGE, 0, &mut alloc), Err(-EINVAL));
    assert_eq!(space.mprotect(split, PAGE, PTE_W, &mut alloc), Err(-EINVAL));
    assert_eq!(space.vma_gen, gen);
    assert_eq!(space.find_vma(split).unwrap().flags, PTE_R | PTE_W);
}

#[test]
fn madvise_dontneed_frees_anon_only_and_keeps_vmas() {
    let (mut space, mut alloc) = new_space();
    let anon = space
        .map_anon(0x6000_0000, 2 * PAGE, PTE_R | PTE_W)
        .unwrap();
    let file = space
        .map_file(0x7400_0000, PAGE, PTE_R, 3, 0, PAGE, false)
        .unwrap();
    expect_handled(space.handle_fault(anon, true, false, &mut alloc));
    expect_handled(space.handle_fault(anon + PAGE, false, false, &mut alloc));
    let req = expect_async(space.handle_fault(file, false, false, &mut alloc));
    let file_frame = alloc.alloc_zeroed_frame().unwrap();
    space
        .complete_file_fault(&req, file_frame, &mut alloc)
        .unwrap();
    let first_anon_pa = space.page_table.query(anon).unwrap().pa;
    assert_eq!(alloc.live_count(), 3);

    space.madvise_dontneed(anon, 2 * PAGE, &mut alloc).unwrap();
    assert!(space.page_table.query(anon).is_none());
    assert!(space.page_table.query(anon + PAGE).is_none());
    assert!(space.page_table.query(file).is_some());
    assert!(space.find_vma(anon).is_some());
    assert!(space.find_vma(file).is_some());
    assert_eq!(space.usage.anon_resident_pages, 0);
    assert_eq!(space.usage.file_resident_pages, 1);
    assert_eq!(space.usage.clean_file_pages, 1);
    assert_eq!(alloc.live_count(), 1);

    // File pages are not dropped by MADV_DONTNEED.
    space.madvise_dontneed(file, PAGE, &mut alloc).unwrap();
    assert!(space.page_table.query(file).is_some());

    // Next anonymous touch gets a fresh frame and preserves VMA flags.
    expect_handled(space.handle_fault(anon, true, false, &mut alloc));
    let new_pa = space.page_table.query(anon).unwrap().pa;
    assert_ne!(new_pa, first_anon_pa);
    assert_eq!(
        space.page_table.query(anon).unwrap().flags,
        PTE_R | PTE_W | PTE_U
    );
    assert_eq!(alloc.live_count(), 2);
}

#[test]
fn clean_file_page_accounting_reclaim_and_boundaries() {
    let (mut space, mut alloc) = new_space();
    let file = space
        .map_file(0x6000_0000, 3 * PAGE, PTE_R, 5, 0, 3 * PAGE, false)
        .unwrap();
    let anon = space
        .map_anon(0x6100_0000, 2 * PAGE, PTE_R | PTE_W)
        .unwrap();
    for page in 0..3 {
        let req = expect_async(space.handle_fault(file + page * PAGE, false, false, &mut alloc));
        let frame = alloc.alloc_zeroed_frame().unwrap();
        space.complete_file_fault(&req, frame, &mut alloc).unwrap();
    }
    for page in 0..2 {
        expect_handled(space.handle_fault(anon + page * PAGE, true, false, &mut alloc));
    }
    assert_eq!(space.usage.resident_pages, 5);
    assert_eq!(space.usage.file_resident_pages, 3);
    assert_eq!(space.usage.clean_file_pages, 3);
    assert_eq!(space.usage.anon_resident_pages, 2);
    assert_eq!(space.usage.private_dirty_file_pages, 0);
    assert_eq!(space.clean_pages().len(), 3);
    assert_eq!(space.usage.file_faults, 3);
    assert_eq!(alloc.live_count(), 5);

    // target 0 is a no-op.
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 0), 0);
    assert_eq!(space.usage.clean_file_pages, 3);

    // Clock clears references then evicts the first clean page only.
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 1), 1);
    assert_eq!(space.usage.resident_pages, 4);
    assert_eq!(space.usage.file_resident_pages, 2);
    assert_eq!(space.usage.clean_file_pages, 2);
    assert_eq!(space.usage.anon_resident_pages, 2);
    assert_eq!(space.usage.reclaimed_file_pages, 1);
    assert_eq!(space.clean_pages().len(), 2);
    assert!(space.page_table.query(file).is_none());
    assert!(space.page_table.query(file + PAGE).is_some());
    assert!(space.page_table.query(file + 2 * PAGE).is_some());
    assert!(space.page_table.query(anon).is_some());
    assert!(space.page_table.query(anon + PAGE).is_some());
    assert_eq!(alloc.live_count(), 4);

    // Oversized target drains remaining clean file pages only.
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 10), 2);
    assert_eq!(space.usage.resident_pages, 2);
    assert_eq!(space.usage.file_resident_pages, 0);
    assert_eq!(space.usage.clean_file_pages, 0);
    assert_eq!(space.usage.anon_resident_pages, 2);
    assert_eq!(space.usage.reclaimed_file_pages, 3);
    assert!(space.clean_pages().is_empty());
    assert_eq!(alloc.live_count(), 2);
    assert!(space.page_table.query(anon).is_some());
    assert!(space.page_table.query(anon + PAGE).is_some());

    // Repeated reclaim boundary is a no-op.
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 5), 0);
    assert_eq!(space.usage.resident_pages, 2);
    assert_eq!(space.usage.reclaimed_file_pages, 3);
}

#[test]
fn clean_file_entry_and_referenced_tracking() {
    let (mut space, mut alloc) = new_space();
    let file = space
        .map_file(0x6050_0000, 2 * PAGE, PTE_R, 6, 0, 2 * PAGE, false)
        .unwrap();
    for page in 0..2 {
        let req = expect_async(space.handle_fault(file + page * PAGE, false, false, &mut alloc));
        let frame = alloc.alloc_zeroed_frame().unwrap();
        space.complete_file_fault(&req, frame, &mut alloc).unwrap();
    }
    assert_eq!(space.clean_pages().len(), 2);
    assert!(space.mark_clean_page_referenced(file));
    assert!(space.mark_clean_page_referenced(file + PAGE));
    assert!(!space.mark_clean_page_referenced(file + 2 * PAGE));
    assert!(space.clean_pages()[0].referenced);
    assert!(space.clean_pages()[1].referenced);

    // Unmapping a clean page removes its clean-list entry and accounting.
    space.munmap(file, PAGE, &mut alloc).unwrap();
    assert_eq!(space.clean_pages().len(), 1);
    assert_eq!(space.usage.clean_file_pages, 1);
    assert_eq!(space.usage.file_resident_pages, 1);
    assert_eq!(space.usage.resident_pages, 1);
    assert_eq!(space.clean_pages()[0].va, file + PAGE);
    assert_eq!(alloc.live_count(), 1);
}

#[test]
fn fault_failure_cleanup_and_allocator_oom() {
    let (mut space, mut alloc) = new_space();
    let start = space.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();

    // Page-table map failure frees the freshly allocated frame.
    space.page_table.fail_next_map = true;
    let res = space.handle_fault(start, true, false, &mut alloc);
    assert_eq!(res, FaultResolution::MapFailed(-ENOMEM));
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);
    assert!(space.page_table.query(start).is_none());

    // Frame allocation OOM leaves no mapping or accounting.
    alloc.fail_next_alloc = true;
    assert_eq!(
        space.handle_fault(start, true, false, &mut alloc),
        FaultResolution::OutOfMemory
    );
    assert_eq!(alloc.live_count(), 0);
    assert_eq!(space.usage.resident_pages, 0);

    // Reclaim unmap failure keeps the clean entry and accounting intact.
    let file = space
        .map_file(0x6500_0000, PAGE, PTE_R, 8, 0, PAGE, false)
        .unwrap();
    let req = expect_async(space.handle_fault(file, false, false, &mut alloc));
    let frame = alloc.alloc_zeroed_frame().unwrap();
    space.complete_file_fault(&req, frame, &mut alloc).unwrap();
    space.page_table.fail_next_unmap = true;
    assert_eq!(space.reclaim_clean_file_pages(&mut alloc, 1), 0);
    assert_eq!(space.clean_pages().len(), 1);
    assert_eq!(space.usage.clean_file_pages, 1);
    assert!(space.page_table.query(file).is_some());
    assert!(alloc.is_live(frame));
}

#[test]
fn invalid_address_and_overflow_rejections() {
    let (mut space, mut alloc) = new_space();
    let gen = space.vma_gen;
    let next = space.next_mmap_va();

    // Strict hint validation for anonymous mappings.
    assert_eq!(space.map_anon(0x6000_0001, PAGE, PTE_R), Err(-EINVAL));
    assert_eq!(space.map_anon(PAGE, PAGE, PTE_R), Err(-EINVAL));
    assert_eq!(space.map_anon(MAP_BASE - PAGE, PAGE, PTE_R), Err(-EINVAL));
    assert_eq!(space.map_anon(0x3000_0000, PAGE, PTE_R), Err(-EINVAL));
    assert_eq!(
        space.map_anon(MMAP_END - PAGE, 2 * PAGE, PTE_R),
        Err(-ENOMEM)
    );
    assert_eq!(space.map_anon(0, u64::MAX, PTE_R), Err(-ENOMEM));
    assert_eq!(space.map_anon(0, 0, PTE_R), Err(-EINVAL));

    // Strict hint/file offset validation for file mappings.
    assert_eq!(
        space.map_file(0x7000_0001, PAGE, PTE_R, 1, 0, PAGE, false),
        Err(-EINVAL)
    );
    assert_eq!(
        space.map_file(0x7000_0000, PAGE, PTE_R, 1, 1, PAGE, false),
        Err(-EINVAL)
    );
    assert_eq!(
        space.map_file(
            0x7000_0000,
            PAGE,
            PTE_R,
            1,
            u64::MAX & !0xFFF,
            0x2000,
            false
        ),
        Err(-ENOMEM)
    );
    assert_eq!(
        space.map_file(0x7000_0000, u64::MAX, PTE_R, 1, 0, 0, false),
        Err(-ENOMEM)
    );
    assert_eq!(space.vma_gen, gen);
    assert!(space.areas.is_empty());
    assert_eq!(space.next_mmap_va(), next);

    // munmap / mprotect / madvise validation.
    assert_eq!(space.munmap(0x6000_0001, PAGE, &mut alloc), Err(-EINVAL));
    assert_eq!(space.munmap(0x6000_0000, 0, &mut alloc), Err(-EINVAL));
    assert_eq!(
        space.munmap(0x6000_0000, u64::MAX, &mut alloc),
        Err(-ENOMEM)
    );
    assert_eq!(
        space.munmap(USER_VA_LIMIT - PAGE, 2 * PAGE, &mut alloc),
        Err(-ENOMEM)
    );
    assert_eq!(
        space.mprotect(0x6000_0001, PAGE, PTE_R, &mut alloc),
        Err(-EINVAL)
    );
    assert_eq!(
        space.mprotect(0x6000_0000, 0, PTE_R, &mut alloc),
        Err(-EINVAL)
    );
    assert_eq!(
        space.mprotect(USER_VA_LIMIT - PAGE, 2 * PAGE, PTE_R, &mut alloc),
        Err(-ENOMEM)
    );
    assert_eq!(
        space.madvise_dontneed(0x6000_0001, PAGE, &mut alloc),
        Err(-EINVAL)
    );
    assert_eq!(
        space.madvise_dontneed(0x6000_0000, 0, &mut alloc),
        Err(-EINVAL)
    );
    assert_eq!(
        space.madvise_dontneed(USER_VA_LIMIT - PAGE, 2 * PAGE, &mut alloc),
        Err(-ENOMEM)
    );
    assert_eq!(space.vma_gen, gen);

    // Fault classification boundaries.
    assert_eq!(
        space.handle_fault(0, false, false, &mut alloc),
        FaultResolution::NotMapped
    );
    assert_eq!(
        space.handle_fault(PAGE - 1, false, false, &mut alloc),
        FaultResolution::NotMapped
    );
    assert_eq!(
        space.handle_fault(USER_VA_LIMIT, false, false, &mut alloc),
        FaultResolution::NotMapped
    );
    assert_eq!(
        space.handle_fault(MAP_BASE, false, false, &mut alloc),
        FaultResolution::NotMapped
    );

    // Overlap rejection and first-fit auto allocation past a fixed mapping.
    let fixed = space.map_anon(MAP_BASE, PAGE, PTE_R).unwrap();
    assert_eq!(fixed, MAP_BASE);
    assert_eq!(space.map_anon(MAP_BASE, PAGE, PTE_R), Err(-EEXIST));
    assert_eq!(
        space.map_file(MAP_BASE, PAGE, PTE_R, 1, 0, 0, false),
        Err(-EEXIST)
    );
    let auto = space.map_anon(0, PAGE, PTE_R | PTE_W).unwrap();
    assert_eq!(auto, MAP_BASE + PAGE);
    assert_eq!(space.next_mmap_va(), MAP_BASE + 2 * PAGE);
}

#[test]
fn mock_page_table_and_frame_allocator_behavior() {
    // MockFrameAllocator boundaries.
    let mut alloc = MockFrameAllocator::with_limit(2);
    let p0 = alloc.alloc_zeroed_frame().unwrap();
    let p1 = alloc.alloc_zeroed_frame().unwrap();
    assert_ne!(p0, p1);
    assert_eq!(p0 % PAGE, 0);
    assert_eq!(p1 % PAGE, 0);
    assert!(alloc.is_live(p0) && alloc.is_live(p1));
    assert_eq!(alloc.alloc_zeroed_frame(), None);
    assert_eq!(alloc.live_count(), 2);
    assert_eq!(alloc.free_frame(p0), Ok(()));
    assert!(!alloc.is_live(p0));
    assert_eq!(alloc.free_frame(p0), Err(-EINVAL));
    assert_eq!(alloc.free_frame(0), Err(-EINVAL));
    assert_eq!(alloc.free_frame(p1 + 1), Err(-EINVAL));
    let p2 = alloc.alloc_zeroed_frame().unwrap();
    assert_ne!(p2, p0);
    assert_ne!(p2, p1);
    assert_eq!(alloc.free_frame(p1), Ok(()));
    assert_eq!(alloc.free_frame(p2), Ok(()));
    assert!(alloc.fail_next_alloc == false);
    alloc.fail_next_alloc = true;
    assert_eq!(alloc.alloc_zeroed_frame(), None);
    assert!(alloc.alloc_zeroed_frame().is_some());

    // MockPageTable operations.
    let mut pt = MockPageTable::default();
    let mut frames = MockFrameAllocator::default();
    let pa_a = frames.alloc_zeroed_frame().unwrap();
    let pa_b = frames.alloc_zeroed_frame().unwrap();
    let va_hi = 0x6000_2000;
    let va_lo = 0x6000_1000;
    assert_eq!(
        pt.map(0x6000_1001, pa_a, PTE_R | PTE_U, &mut frames),
        Err(-EINVAL)
    );
    assert_eq!(pt.map(va_lo, 0, PTE_R | PTE_U, &mut frames), Err(-EINVAL));
    assert_eq!(pt.map(va_lo, pa_a, 0, &mut frames), Err(-EINVAL));
    assert_eq!(
        pt.map(va_lo, pa_a, PTE_W | PTE_U, &mut frames),
        Err(-EINVAL)
    );
    assert_eq!(pt.map(va_hi, pa_b, PTE_R | PTE_U, &mut frames), Ok(()));
    assert_eq!(
        pt.map(va_hi, pa_a, PTE_R | PTE_U, &mut frames),
        Err(-EEXIST)
    );
    assert_eq!(
        pt.map(va_lo, pa_a, PTE_R | PTE_W | PTE_U, &mut frames),
        Ok(())
    );
    assert_eq!(
        pt.query(va_lo),
        Some(PageMapping {
            pa: pa_a,
            flags: PTE_R | PTE_W | PTE_U
        })
    );
    assert_eq!(pt.query(0x6000_3000), None);
    assert_eq!(pt.query(va_lo + 1), None);

    let mut walked = Vec::new();
    pt.walk(&mut |va, mapping| walked.push((va, mapping)))
        .unwrap();
    assert_eq!(
        walked,
        vec![
            (
                va_lo,
                PageMapping {
                    pa: pa_a,
                    flags: PTE_R | PTE_W | PTE_U
                }
            ),
            (
                va_hi,
                PageMapping {
                    pa: pa_b,
                    flags: PTE_R | PTE_U
                }
            ),
        ]
    );

    assert_eq!(
        pt.update(va_lo, PTE_R | PTE_U),
        Ok(PageMapping {
            pa: pa_a,
            flags: PTE_R | PTE_U
        })
    );
    assert_eq!(pt.update(0x6000_3000, PTE_R | PTE_U), Err(-ENOENT));
    assert_eq!(pt.update(va_lo, 0), Err(-EINVAL));

    // Failure injection leaves state unchanged where documented.
    pt.fail_next_map = true;
    assert_eq!(
        pt.map(0x6000_3000, pa_a, PTE_R | PTE_U, &mut frames),
        Err(-ENOMEM)
    );
    assert!(pt.query(0x6000_3000).is_none());
    pt.fail_next_update = true;
    assert_eq!(pt.update(va_lo, PTE_R | PTE_W | PTE_U), Err(-EIO));
    assert_eq!(pt.query(va_lo).unwrap().flags, PTE_R | PTE_U);
    pt.fail_next_unmap = true;
    assert_eq!(pt.unmap(va_lo, &mut frames), Err(-EIO));
    assert!(pt.query(va_lo).is_some());
    assert!(frames.is_live(pa_a));
    pt.fail_next_walk.set(true);
    assert_eq!(pt.walk(&mut |_, _| {}), Err(-EIO));
    assert!(pt.walk(&mut |_, _| {}).is_ok());
    assert_eq!(pt.walk_calls(), 3);

    // Unmap frees through the allocator and clears the leaf.
    assert_eq!(pt.unmap(0x6000_3000, &mut frames), Ok(None));
    assert_eq!(
        pt.unmap(va_lo, &mut frames),
        Ok(Some(PageMapping {
            pa: pa_a,
            flags: PTE_R | PTE_U
        }))
    );
    assert!(!frames.is_live(pa_a));
    assert!(pt.query(va_lo).is_none());
    assert_eq!(
        pt.unmap(va_hi, &mut frames),
        Ok(Some(PageMapping {
            pa: pa_b,
            flags: PTE_R | PTE_U
        }))
    );
    assert_eq!(frames.live_count(), 0);
}
