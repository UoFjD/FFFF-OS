//! 512 MiB 4 KiB physical frame Buddy allocator.
//!
//! Metadata (1 byte per 4 KiB frame = 128 KiB for 512 MiB RAM) is placed in physical DDR right
//! after the reserved kernel/BootInfo region and accessed via the kernel linear direct map,
//! keeping the kernel image `.bss` well below `BOOTINFO_PA`.
//! Free list links live intrusively in the first 16 bytes of each free physical page.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use core::ptr;

use crate::arch::IrqLock;
use crate::bootinfo::{self, BootInfo};
use crate::bsp::{self, PAGE_SHIFT, PAGE_SIZE};

/// Orders 0..MAX_ORDER (order 0 = 4 KiB .. order 14 = 64 MiB).
pub const MAX_ORDER: usize = 15;

const NONE_PFN: usize = usize::MAX;

const META_FREE_INTERIOR: u8 = 0xFC;
const META_ALLOC_INTERIOR: u8 = 0xFD;
const META_RESERVED: u8 = 0xFF;
const META_ALLOC_BASE: u8 = 0x80; // 0x80 | order

#[repr(C)]
struct FreeNode {
    prev: usize,
    next: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct BuddyStats {
    pub ram_base: u64,
    pub ram_size: u64,
    pub total_pages: usize,
    pub reserved_pages: usize,
    pub free_pages: usize,
    pub used_pages: usize,
}

struct BuddyInner {
    initialized: bool,
    ram_base: u64,
    ram_size: u64,
    total_pages: usize,
    reserved_pages: usize,
    free_pages: usize,
    meta_ptr: *mut u8,
    free_lists: [usize; MAX_ORDER],
}

unsafe impl Send for BuddyInner {}

impl BuddyInner {
    const fn empty() -> Self {
        Self {
            initialized: false,
            ram_base: 0,
            ram_size: 0,
            total_pages: 0,
            reserved_pages: 0,
            free_pages: 0,
            meta_ptr: ptr::null_mut(),
            free_lists: [NONE_PFN; MAX_ORDER],
        }
    }

    #[inline]
    fn pfn_to_pa(&self, pfn: usize) -> u64 {
        self.ram_base + ((pfn as u64) << PAGE_SHIFT)
    }

    #[inline]
    fn pa_to_pfn(&self, pa: u64) -> Option<usize> {
        if pa < self.ram_base || (pa & (PAGE_SIZE as u64 - 1)) != 0 {
            return None;
        }
        let pfn = ((pa - self.ram_base) >> PAGE_SHIFT) as usize;
        if pfn < self.total_pages {
            Some(pfn)
        } else {
            None
        }
    }

    #[inline]
    fn node_ptr(&self, pfn: usize) -> *mut FreeNode {
        bsp::pa_to_phys_va(self.pfn_to_pa(pfn)) as *mut FreeNode
    }

    #[inline]
    fn get_meta(&self, pfn: usize) -> u8 {
        unsafe { *self.meta_ptr.add(pfn) }
    }

    #[inline]
    fn set_meta(&mut self, pfn: usize, val: u8) {
        unsafe {
            *self.meta_ptr.add(pfn) = val;
        }
    }

    fn list_push(&mut self, order: usize, pfn: usize) {
        let old_head = self.free_lists[order];
        unsafe {
            let node = self.node_ptr(pfn);
            (*node).prev = NONE_PFN;
            (*node).next = old_head;
            if old_head != NONE_PFN {
                (*self.node_ptr(old_head)).prev = pfn;
            }
        }
        self.free_lists[order] = pfn;
        self.set_meta(pfn, order as u8);
        let count = 1usize << order;
        for i in 1..count {
            self.set_meta(pfn + i, META_FREE_INTERIOR);
        }
    }

    fn list_pop(&mut self, order: usize) -> Option<usize> {
        let head = self.free_lists[order];
        if head == NONE_PFN {
            return None;
        }
        unsafe {
            let next = (*self.node_ptr(head)).next;
            self.free_lists[order] = next;
            if next != NONE_PFN {
                (*self.node_ptr(next)).prev = NONE_PFN;
            }
        }
        Some(head)
    }

    fn list_remove(&mut self, order: usize, pfn: usize) {
        unsafe {
            let node = self.node_ptr(pfn);
            let prev = (*node).prev;
            let next = (*node).next;
            if prev != NONE_PFN {
                (*self.node_ptr(prev)).next = next;
            } else {
                debug_assert_eq!(self.free_lists[order], pfn);
                self.free_lists[order] = next;
            }
            if next != NONE_PFN {
                (*self.node_ptr(next)).prev = prev;
            }
        }
    }

    fn add_free_range(&mut self, mut pfn: usize, end_pfn: usize) {
        while pfn < end_pfn {
            let mut order = 0usize;
            while order + 1 < MAX_ORDER {
                let next_size = 1usize << (order + 1);
                if (pfn & (next_size - 1)) == 0 && pfn + next_size <= end_pfn {
                    order += 1;
                } else {
                    break;
                }
            }
            let block_pages = 1usize << order;
            self.list_push(order, pfn);
            self.free_pages += block_pages;
            pfn += block_pages;
        }
    }

    fn alloc_frames(&mut self, order: usize) -> Option<u64> {
        if !self.initialized || order >= MAX_ORDER {
            return None;
        }
        let mut cur_order = order;
        while cur_order < MAX_ORDER && self.free_lists[cur_order] == NONE_PFN {
            cur_order += 1;
        }
        if cur_order >= MAX_ORDER {
            return None;
        }
        let pfn = self.list_pop(cur_order)?;
        while cur_order > order {
            cur_order -= 1;
            let buddy_pfn = pfn + (1usize << cur_order);
            self.list_push(cur_order, buddy_pfn);
        }
        let count = 1usize << order;
        self.set_meta(pfn, META_ALLOC_BASE | (order as u8));
        for i in 1..count {
            self.set_meta(pfn + i, META_ALLOC_INTERIOR);
        }
        self.free_pages -= count;
        Some(self.pfn_to_pa(pfn))
    }

    fn free_frames(&mut self, pa: u64, order: usize) {
        assert!(self.initialized, "buddy not initialized");
        assert!(order < MAX_ORDER, "buddy free order out of bounds");
        let mut pfn = self.pa_to_pfn(pa).expect("buddy free invalid pa");
        let count = 1usize << order;
        assert!((pfn & (count - 1)) == 0, "buddy free misaligned pfn");
        let expected_tag = META_ALLOC_BASE | (order as u8);
        let actual_tag = self.get_meta(pfn);
        assert!(
            actual_tag == expected_tag,
            "buddy double-free or order mismatch at pa={:#x}: expected={:#x} got={:#x}",
            pa,
            expected_tag,
            actual_tag
        );

        self.free_pages += count;
        let mut cur_order = order;
        while cur_order + 1 < MAX_ORDER {
            let buddy_pfn = pfn ^ (1usize << cur_order);
            let block_pages = 1usize << cur_order;
            if buddy_pfn + block_pages <= self.total_pages
                && self.get_meta(buddy_pfn) == (cur_order as u8)
            {
                self.list_remove(cur_order, buddy_pfn);
                pfn = pfn.min(buddy_pfn);
                cur_order += 1;
            } else {
                break;
            }
        }
        self.list_push(cur_order, pfn);
    }

    fn stats(&self) -> BuddyStats {
        let usable = self.total_pages.saturating_sub(self.reserved_pages);
        BuddyStats {
            ram_base: self.ram_base,
            ram_size: self.ram_size,
            total_pages: self.total_pages,
            reserved_pages: self.reserved_pages,
            free_pages: self.free_pages,
            used_pages: usable.saturating_sub(self.free_pages),
        }
    }
}

static BUDDY: IrqLock<BuddyInner> = IrqLock::new(BuddyInner::empty());

#[inline]
const fn align_up(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

#[inline]
const fn align_down(v: u64, align: u64) -> u64 {
    v & !(align - 1)
}

extern "C" {
    static _kernel_bss_end: u8;
}

/// Initialize the 512 MiB physical frame Buddy allocator from `BootInfo`.
pub fn init(info: &BootInfo) -> BuddyStats {
    let mut b = BUDDY.lock();
    assert!(!b.initialized, "buddy::init called twice");

    let ram_base = align_up(info.ram_base, PAGE_SIZE as u64);
    let ram_end = align_down(info.ram_base + info.ram_size, PAGE_SIZE as u64);
    assert!(ram_end > ram_base, "empty RAM range");

    let ram_size = ram_end - ram_base;
    let total_pages = (ram_size >> PAGE_SHIFT) as usize;
    let meta_bytes = align_up(total_pages as u64, PAGE_SIZE as u64);

    // Collect reserved physical ranges:
    // 1. Kernel image + M-boot [ram_base, _kernel_end_pa)
    // 2. BootInfo reserved region [reserved_base, reserved_base + reserved_size)
    // 3. BootInfo fixed page [BOOTINFO_PA, BOOTINFO_PA + 4096)
    // 4. QEMU DTB region (if present)
    let kernel_end_pa = align_up(
        bsp::kernel_va_to_pa((&raw const _kernel_bss_end) as usize),
        PAGE_SIZE as u64,
    );
    let mut reserved_ranges: [(u64, u64); 5] = [(0, 0); 5];
    let mut rcount = 0usize;

    let add_res = |ranges: &mut [(u64, u64); 5], cnt: &mut usize, start: u64, end: u64| {
        let s = align_down(start, PAGE_SIZE as u64).max(ram_base);
        let e = align_up(end, PAGE_SIZE as u64).min(ram_end);
        if s < e && *cnt < ranges.len() {
            ranges[*cnt] = (s, e);
            *cnt += 1;
        }
    };

    add_res(&mut reserved_ranges, &mut rcount, ram_base, kernel_end_pa);
    if info.reserved_size > 0 {
        add_res(
            &mut reserved_ranges,
            &mut rcount,
            info.reserved_base,
            info.reserved_base + info.reserved_size,
        );
    }
    add_res(
        &mut reserved_ranges,
        &mut rcount,
        bsp::BOOTINFO_PA,
        bsp::BOOTINFO_PA + PAGE_SIZE as u64,
    );
    if let Some((dtb_pa, dtb_sz)) = bootinfo::dtb_region() {
        add_res(&mut reserved_ranges, &mut rcount, dtb_pa, dtb_pa + dtb_sz);
    }

    // Place buddy metadata array at the first non-overlapping page after kernel/reserved area.
    let mut meta_pa = kernel_end_pa.max(info.reserved_base + info.reserved_size);
    meta_pa = align_up(meta_pa, PAGE_SIZE as u64);
    loop {
        let mut bumped = false;
        for &(rs, re) in &reserved_ranges[..rcount] {
            if meta_pa < re && meta_pa + meta_bytes > rs {
                meta_pa = align_up(re, PAGE_SIZE as u64);
                bumped = true;
            }
        }
        if !bumped {
            break;
        }
    }
    assert!(
        meta_pa + meta_bytes <= ram_end,
        "no space for buddy metadata"
    );
    add_res(
        &mut reserved_ranges,
        &mut rcount,
        meta_pa,
        meta_pa + meta_bytes,
    );

    let meta_ptr = bsp::pa_to_phys_va(meta_pa) as *mut u8;
    unsafe {
        ptr::write_bytes(meta_ptr, META_RESERVED, total_pages);
    }

    b.ram_base = ram_base;
    b.ram_size = ram_size;
    b.total_pages = total_pages;
    b.meta_ptr = meta_ptr;
    b.free_lists = [NONE_PFN; MAX_ORDER];
    b.free_pages = 0;

    // Sort & merge reserved ranges to determine clean free spans.
    let mut spans = [(0u64, 0u64); 5];
    spans[..rcount].copy_from_slice(&reserved_ranges[..rcount]);
    for i in 0..rcount {
        for j in (i + 1)..rcount {
            if spans[j].0 < spans[i].0 {
                spans.swap(i, j);
            }
        }
    }

    let mut cursor = ram_base;
    let mut reserved_pages = 0usize;
    for &(rs, re) in &spans[..rcount] {
        let s = rs.max(cursor);
        if s > cursor {
            let pfn_s = ((cursor - ram_base) >> PAGE_SHIFT) as usize;
            let pfn_e = ((s - ram_base) >> PAGE_SHIFT) as usize;
            b.add_free_range(pfn_s, pfn_e);
        }
        if re > cursor {
            let res_s = rs.max(cursor);
            reserved_pages += ((re - res_s) >> PAGE_SHIFT) as usize;
            cursor = re;
        }
    }
    if cursor < ram_end {
        let pfn_s = ((cursor - ram_base) >> PAGE_SHIFT) as usize;
        let pfn_e = ((ram_end - ram_base) >> PAGE_SHIFT) as usize;
        b.add_free_range(pfn_s, pfn_e);
    }

    b.reserved_pages = reserved_pages;
    b.initialized = true;
    b.stats()
}

pub fn alloc_frames(order: usize) -> Option<u64> {
    BUDDY.lock().alloc_frames(order)
}

pub fn alloc_zeroed_frame() -> Option<u64> {
    let pa = alloc_frames(0)?;
    unsafe {
        ptr::write_bytes(bsp::pa_to_phys_va(pa) as *mut u8, 0, PAGE_SIZE);
    }
    Some(pa)
}

pub fn alloc_zeroed_frames(order: usize) -> Option<u64> {
    let pa = alloc_frames(order)?;
    unsafe {
        ptr::write_bytes(bsp::pa_to_phys_va(pa) as *mut u8, 0, PAGE_SIZE << order);
    }
    Some(pa)
}

pub fn free_frames(pa: u64, order: usize) {
    BUDDY.lock().free_frames(pa, order);
}

pub fn stats() -> BuddyStats {
    BUDDY.lock().stats()
}

/// Boot-time Buddy allocation, splitting, and coalescing regression check.
pub fn self_test() -> bool {
    let before = stats();
    let a0 = match alloc_frames(0) {
        Some(p) => p,
        None => return false,
    };
    let a1 = match alloc_frames(0) {
        Some(p) => p,
        None => return false,
    };
    let a4 = match alloc_frames(4) {
        Some(p) => p,
        None => return false,
    };
    let a8 = match alloc_frames(8) {
        Some(p) => p,
        None => return false,
    };
    if a0 == a1
        || (a4 & ((PAGE_SIZE << 4) as u64 - 1)) != 0
        || (a8 & ((PAGE_SIZE << 8) as u64 - 1)) != 0
    {
        return false;
    }
    // Touch first/last bytes via linear direct map to confirm valid writable RAM.
    unsafe {
        let p0 = bsp::pa_to_phys_va(a0) as *mut u64;
        ptr::write_volatile(p0, 0xCAFE_BABE_1234_5678);
        if ptr::read_volatile(p0) != 0xCAFE_BABE_1234_5678 {
            return false;
        }
    }
    free_frames(a1, 0);
    free_frames(a0, 0);
    free_frames(a4, 4);
    free_frames(a8, 8);
    let after = stats();
    after.free_pages == before.free_pages && after.used_pages == before.used_pages
}
