//! Kernel Slab + Buddy-backed `#[global_allocator]`.
//!
//! - Small objects (`<= 1024 B`) are served from 7 power-of-two slab classes (`16..=1024 B`),
//!   each backed by 4 KiB Buddy frames with an embedded `SlabHeader` at page offset 0.
//! - Larger allocations (`> 1024 B`) are served directly by Buddy order blocks.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use core::alloc::{GlobalAlloc, Layout};
use core::mem::size_of;
use core::ptr;

use crate::arch::IrqLock;
use crate::bsp::{self, PAGE_SIZE};
use crate::mm::buddy;

const NUM_CLASSES: usize = 7;
const CLASS_SIZES: [usize; NUM_CLASSES] = [16, 32, 64, 128, 256, 512, 1024];
const SLAB_MAGIC: u32 = 0x534C_4142; // "SLAB"

#[repr(C)]
struct SlabHeader {
    magic: u32,
    class_idx: u16,
    in_use: u16,
    free_head: *mut u8,
    prev: *mut SlabHeader,
    next: *mut SlabHeader,
}

#[derive(Clone, Copy, Debug)]
pub struct HeapStats {
    pub live_allocs: usize,
    pub live_bytes: usize,
    pub slab_pages: usize,
    pub large_pages: usize,
}

struct HeapInner {
    slabs: [*mut SlabHeader; NUM_CLASSES],
    live_allocs: usize,
    live_bytes: usize,
    slab_pages: usize,
    large_pages: usize,
}

unsafe impl Send for HeapInner {}

impl HeapInner {
    const fn new() -> Self {
        Self {
            slabs: [ptr::null_mut(); NUM_CLASSES],
            live_allocs: 0,
            live_bytes: 0,
            slab_pages: 0,
            large_pages: 0,
        }
    }

    fn size_to_class(size: usize) -> Option<usize> {
        for (idx, &cls) in CLASS_SIZES.iter().enumerate() {
            if size <= cls {
                return Some(idx);
            }
        }
        None
    }

    fn bytes_to_order(size: usize) -> usize {
        let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
        let mut order = 0usize;
        while (1usize << order) < pages {
            order += 1;
        }
        order
    }

    fn new_slab(&mut self, class_idx: usize) -> *mut SlabHeader {
        let pa = match buddy::alloc_frames(0) {
            Some(p) => p,
            None => return ptr::null_mut(),
        };
        let page_va = bsp::pa_to_phys_va(pa);
        let obj_size = CLASS_SIZES[class_idx];
        let hdr_size = size_of::<SlabHeader>();
        let first_off = (hdr_size + obj_size - 1) & !(obj_size - 1);

        let hdr = page_va as *mut SlabHeader;
        unsafe {
            // Link all aligned object slots in this 4 KiB page.
            let mut free_head: *mut u8 = ptr::null_mut();
            let mut off = first_off;
            while off + obj_size <= PAGE_SIZE {
                let slot = (page_va + off) as *mut *mut u8;
                *slot = free_head;
                free_head = slot as *mut u8;
                off += obj_size;
            }
            let old_head = self.slabs[class_idx];
            (*hdr).magic = SLAB_MAGIC;
            (*hdr).class_idx = class_idx as u16;
            (*hdr).in_use = 0;
            (*hdr).free_head = free_head;
            (*hdr).prev = ptr::null_mut();
            (*hdr).next = old_head;
            if !old_head.is_null() {
                (*old_head).prev = hdr;
            }
        }
        self.slabs[class_idx] = hdr;
        self.slab_pages += 1;
        hdr
    }

    fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let eff = layout.size().max(layout.align()).max(16);
        if let Some(cls) = Self::size_to_class(eff) {
            let mut cur = self.slabs[cls];
            while !cur.is_null() {
                unsafe {
                    if !(*cur).free_head.is_null() {
                        let ptr_out = (*cur).free_head;
                        (*cur).free_head = *(ptr_out as *const *mut u8);
                        (*cur).in_use += 1;
                        self.live_allocs += 1;
                        self.live_bytes += CLASS_SIZES[cls];
                        return ptr_out;
                    }
                    cur = (*cur).next;
                }
            }
            let fresh = self.new_slab(cls);
            if fresh.is_null() {
                return ptr::null_mut();
            }
            unsafe {
                let ptr_out = (*fresh).free_head;
                (*fresh).free_head = *(ptr_out as *const *mut u8);
                (*fresh).in_use += 1;
                self.live_allocs += 1;
                self.live_bytes += CLASS_SIZES[cls];
                ptr_out
            }
        } else {
            let order = Self::bytes_to_order(eff);
            match buddy::alloc_frames(order) {
                Some(pa) => {
                    let pages = 1usize << order;
                    self.live_allocs += 1;
                    self.live_bytes += pages * PAGE_SIZE;
                    self.large_pages += pages;
                    bsp::pa_to_phys_va(pa) as *mut u8
                }
                None => ptr::null_mut(),
            }
        }
    }

    fn dealloc(&mut self, ptr_in: *mut u8, layout: Layout) {
        if ptr_in.is_null() {
            return;
        }
        let eff = layout.size().max(layout.align()).max(16);
        if let Some(cls) = Self::size_to_class(eff) {
            let page_va = (ptr_in as usize) & !(PAGE_SIZE - 1);
            let hdr = page_va as *mut SlabHeader;
            unsafe {
                assert_eq!((*hdr).magic, SLAB_MAGIC, "corrupted slab header on dealloc");
                assert_eq!((*hdr).class_idx as usize, cls, "slab class mismatch");
                *(ptr_in as *mut *mut u8) = (*hdr).free_head;
                (*hdr).free_head = ptr_in;
                (*hdr).in_use -= 1;
                self.live_allocs -= 1;
                self.live_bytes -= CLASS_SIZES[cls];

                // Return completely empty slab page to Buddy if another slab exists for this class.
                if (*hdr).in_use == 0 && (!(*hdr).prev.is_null() || !(*hdr).next.is_null()) {
                    let prev = (*hdr).prev;
                    let next = (*hdr).next;
                    if !prev.is_null() {
                        (*prev).next = next;
                    } else {
                        self.slabs[cls] = next;
                    }
                    if !next.is_null() {
                        (*next).prev = prev;
                    }
                    (*hdr).magic = 0;
                    self.slab_pages -= 1;
                    buddy::free_frames(bsp::phys_va_to_pa(page_va), 0);
                }
            }
        } else {
            let order = Self::bytes_to_order(eff);
            let pages = 1usize << order;
            let pa = bsp::phys_va_to_pa(ptr_in as usize);
            self.live_allocs -= 1;
            self.live_bytes -= pages * PAGE_SIZE;
            self.large_pages -= pages;
            buddy::free_frames(pa, order);
        }
    }

    fn stats(&self) -> HeapStats {
        HeapStats {
            live_allocs: self.live_allocs,
            live_bytes: self.live_bytes,
            slab_pages: self.slab_pages,
            large_pages: self.large_pages,
        }
    }
}

pub struct KernelAllocator;

static HEAP: IrqLock<HeapInner> = IrqLock::new(HeapInner::new());

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HEAP.lock().alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HEAP.lock().dealloc(ptr, layout);
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: KernelAllocator = KernelAllocator;

pub fn stats() -> HeapStats {
    HEAP.lock().stats()
}

/// Boot-time Slab + `alloc` (`Vec`, `Box`, `BTreeMap`, `String`) self-test.
pub fn self_test() -> bool {
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;

    let before = stats();
    {
        let mut v: Vec<u64> = Vec::new();
        for i in 0..512u64 {
            v.push(i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        if v[255] != 255u64.wrapping_mul(0x9E37_79B9_7F4A_7C15) {
            return false;
        }
        // Large allocation (> 4 KiB) exercising direct Buddy path
        let mut big: Vec<u8> = Vec::with_capacity(16384);
        big.resize(16384, 0xA5);
        if big[0] != 0xA5 || big[16383] != 0xA5 {
            return false;
        }
        let mut map = BTreeMap::new();
        for i in 0..32u32 {
            let mut s = String::from("item_");
            s.push((b'a' + (i % 26) as u8) as char);
            map.insert(i, Box::new(s));
        }
        if map.len() != 32 {
            return false;
        }
    }
    let after = stats();
    after.live_allocs == before.live_allocs
        && after.live_bytes == before.live_bytes
        && after.large_pages == before.large_pages
}
