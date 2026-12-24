//! Fast, low-fragmentation user-space allocator for Factorio 2.1.24 (~230 MiB dynamic heap)
//! and Rust `#[global_allocator]`.
//!
//! Design:
//! - Small allocations (<= 2016 B): O(1) 4 KiB page-aligned slabs (20 classes, 16-byte aligned).
//!   Page offset 0 stores a 32-byte `SlabHeader` with `MAGIC_SMALL`, so per-object header overhead is 0 bytes!
//!   Empty slabs are retained briefly (up to 4 per class) and freed back to the kernel via `SYS_VM_UNMAP`.
//! - Large / over-aligned allocations (> 2016 B or align > 16): direct `SYS_VM_MMAP` with a 32-byte
//!   header directly preceding the returned pointer (`MAGIC_LARGE`), returned immediately via `SYS_VM_UNMAP`
//!   on `free` (zero fragmentation, instant physical page release!).

#![allow(dead_code)]

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::sys::{sys_vm_mmap, sys_vm_unmap, sys_yield, PROT_READ, PROT_WRITE};

const PAGE_SIZE: usize = 4096;
const SLAB_HDR_SIZE: usize = 32;
const MAGIC_SMALL: u64 = 0x534C_4142_4646_4631;
const MAGIC_LARGE: u64 = 0x4C41_5247_4646_4631;

const NUM_CLASSES: usize = 20;
const CLASS_SIZES: [usize; NUM_CLASSES] = [
    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 672, 800, 1008, 2016,
];

#[repr(C, align(16))]
struct SlabHeader {
    magic: u64,
    class_idx: u16,
    used: u16,
    capacity: u16,
    free_head: u16, // byte offset inside page (0 = empty list)
    next: *mut SlabHeader,
    prev: *mut SlabHeader,
}

#[repr(C, align(16))]
struct LargeHeader {
    magic: u64,
    mmap_base: u64,
    mmap_len: usize,
    usable_size: usize,
}

struct SpinLock {
    flag: AtomicBool,
}

impl SpinLock {
    const fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
        }
    }
    #[inline]
    fn lock(&self) {
        while self
            .flag
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            sys_yield();
        }
    }
    #[inline]
    fn unlock(&self) {
        self.flag.store(false, Ordering::Release);
    }
}

struct HeapState {
    /// Doubly-linked list of slabs with at least 1 free slot per size class.
    partial: [*mut SlabHeader; NUM_CLASSES],
    /// Doubly-linked list of completely full slabs (detached from partial for O(1) alloc).
    full: [*mut SlabHeader; NUM_CLASSES],
    /// Small cache of empty 4 KiB pages ready for instant reuse (freed on `malloc_trim`).
    empty_pages: [*mut u8; 64],
    empty_count: usize,
    live_small_slabs: usize,
    live_large_bytes: usize,
}

impl HeapState {
    const fn new() -> Self {
        Self {
            partial: [ptr::null_mut(); NUM_CLASSES],
            full: [ptr::null_mut(); NUM_CLASSES],
            empty_pages: [ptr::null_mut(); 64],
            empty_count: 0,
            live_small_slabs: 0,
            live_large_bytes: 0,
        }
    }

    unsafe fn list_remove(head: &mut *mut SlabHeader, node: *mut SlabHeader) {
        let p = (*node).prev;
        let n = (*node).next;
        if !p.is_null() {
            (*p).next = n;
        } else if *head == node {
            *head = n;
        }
        if !n.is_null() {
            (*n).prev = p;
        }
        (*node).prev = ptr::null_mut();
        (*node).next = ptr::null_mut();
    }

    unsafe fn list_push(head: &mut *mut SlabHeader, node: *mut SlabHeader) {
        let h = *head;
        (*node).prev = ptr::null_mut();
        (*node).next = h;
        if !h.is_null() {
            (*h).prev = node;
        }
        *head = node;
    }

    unsafe fn alloc_page(&mut self) -> *mut u8 {
        if self.empty_count > 0 {
            self.empty_count -= 1;
            return self.empty_pages[self.empty_count];
        }
        // Batch-map 16 pages (64 KiB) at once to slash syscall overhead during Factorio boot!
        let batch = 16;
        let r = sys_vm_mmap(0, batch * PAGE_SIZE, PROT_READ | PROT_WRITE);
        if r < 0 {
            let r1 = sys_vm_mmap(0, PAGE_SIZE, PROT_READ | PROT_WRITE);
            if r1 < 0 {
                return ptr::null_mut();
            }
            return r1 as usize as *mut u8;
        }
        let base = r as usize as *mut u8;
        for i in 1..batch {
            let p = base.add(i * PAGE_SIZE);
            if self.empty_count < self.empty_pages.len() {
                self.empty_pages[self.empty_count] = p;
                self.empty_count += 1;
            } else {
                sys_vm_unmap(p as u64, PAGE_SIZE);
            }
        }
        base
    }

    unsafe fn release_page(&mut self, page: *mut u8) {
        if self.empty_count < self.empty_pages.len() {
            self.empty_pages[self.empty_count] = page;
            self.empty_count += 1;
        } else {
            sys_vm_unmap(page as u64, PAGE_SIZE);
        }
    }

    unsafe fn alloc_small(&mut self, class_idx: usize) -> *mut u8 {
        let obj_size = CLASS_SIZES[class_idx];
        let mut slab = self.partial[class_idx];
        if slab.is_null() {
            let page = self.alloc_page();
            if page.is_null() {
                return ptr::null_mut();
            }
            slab = page as *mut SlabHeader;
            let cap = (PAGE_SIZE - SLAB_HDR_SIZE) / obj_size;
            (*slab).magic = MAGIC_SMALL;
            (*slab).class_idx = class_idx as u16;
            (*slab).used = 0;
            (*slab).capacity = cap as u16;
            (*slab).next = ptr::null_mut();
            (*slab).prev = ptr::null_mut();

            // Build intrusive singly-linked free list using u16 offsets inside page.
            let mut off = SLAB_HDR_SIZE;
            (*slab).free_head = off as u16;
            for i in 0..cap {
                let next_off = if i + 1 < cap {
                    (off + obj_size) as u16
                } else {
                    0
                };
                *(page.add(off) as *mut u16) = next_off;
                off += obj_size;
            }
            Self::list_push(&mut self.partial[class_idx], slab);
            self.live_small_slabs += 1;
        }

        let off = (*slab).free_head as usize;
        let page = slab as *mut u8;
        let ptr = page.add(off);
        (*slab).free_head = *(ptr as *const u16);
        (*slab).used += 1;
        if (*slab).free_head == 0 {
            Self::list_remove(&mut self.partial[class_idx], slab);
            Self::list_push(&mut self.full[class_idx], slab);
        }
        ptr
    }

    unsafe fn free_small(&mut self, slab: *mut SlabHeader, ptr: *mut u8) {
        let class_idx = (*slab).class_idx as usize;
        let was_full = (*slab).free_head == 0;
        let off = (ptr as usize) - (slab as usize);
        *(ptr as *mut u16) = (*slab).free_head;
        (*slab).free_head = off as u16;
        (*slab).used -= 1;

        if was_full {
            Self::list_remove(&mut self.full[class_idx], slab);
            if (*slab).used == 0 {
                (*slab).magic = 0;
                self.live_small_slabs -= 1;
                self.release_page(slab as *mut u8);
            } else {
                Self::list_push(&mut self.partial[class_idx], slab);
            }
        } else if (*slab).used == 0 {
            Self::list_remove(&mut self.partial[class_idx], slab);
            (*slab).magic = 0;
            self.live_small_slabs -= 1;
            self.release_page(slab as *mut u8);
        }
    }

    unsafe fn trim(&mut self) {
        while self.empty_count > 0 {
            self.empty_count -= 1;
            let p = self.empty_pages[self.empty_count];
            sys_vm_unmap(p as u64, PAGE_SIZE);
        }
    }
}

static HEAP_LOCK: SpinLock = SpinLock::new();
static mut HEAP: HeapState = HeapState::new();

#[inline]
fn class_for_size(size: usize) -> Option<usize> {
    if size <= 128 {
        return Some((size.saturating_sub(1)) >> 4);
    }
    for (i, &cs) in CLASS_SIZES.iter().enumerate().skip(8) {
        if size <= cs {
            return Some(i);
        }
    }
    None
}

unsafe fn alloc_large(size: usize, align: usize) -> *mut u8 {
    let eff_align = align.max(16);
    let hdr_size = core::mem::size_of::<LargeHeader>(); // 32
    let extra = eff_align.saturating_sub(1) + hdr_size;
    let total = ((size.saturating_add(extra)) + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let r = sys_vm_mmap(0, total, PROT_READ | PROT_WRITE);
    if r < 0 {
        return ptr::null_mut();
    }
    let base = r as usize;
    let user_addr = (base + hdr_size + eff_align - 1) & !(eff_align - 1);
    let hdr = (user_addr - hdr_size) as *mut LargeHeader;
    (*hdr).magic = MAGIC_LARGE;
    (*hdr).mmap_base = base as u64;
    (*hdr).mmap_len = total;
    (*hdr).usable_size = (base + total) - user_addr;
    HEAP_LOCK.lock();
    HEAP.live_large_bytes += total;
    HEAP_LOCK.unlock();
    user_addr as *mut u8
}

/// Allocate `size` bytes aligned to `align` (power of two).
pub unsafe fn alloc_aligned(size: usize, align: usize) -> *mut u8 {
    let req = size.max(1);
    let eff_align = align.max(16);
    if eff_align <= 16 {
        if let Some(c) = class_for_size(req) {
            HEAP_LOCK.lock();
            let p = HEAP.alloc_small(c);
            HEAP_LOCK.unlock();
            return p;
        }
    } else if eff_align <= 1024 && req <= 1024 {
        // Check if a slab class that is a multiple of `eff_align` fits cleanly
        // (note: SLAB_HDR_SIZE == 32, so only align <= 32 is guaranteed aligned at every slot!).
        if eff_align <= 32 {
            let aligned_req = (req + eff_align - 1) & !(eff_align - 1);
            if let Some(c) = class_for_size(aligned_req) {
                if CLASS_SIZES[c] % eff_align == 0 {
                    HEAP_LOCK.lock();
                    let p = HEAP.alloc_small(c);
                    HEAP_LOCK.unlock();
                    return p;
                }
            }
        }
    }
    alloc_large(req, eff_align)
}

unsafe fn usable_size(ptr: *mut u8) -> (usize, bool) {
    let addr = ptr as usize;
    let page = (addr & !(PAGE_SIZE - 1)) as *const SlabHeader;
    if (*page).magic == MAGIC_SMALL && addr >= (page as usize) + SLAB_HDR_SIZE {
        let c = (*page).class_idx as usize;
        if c < NUM_CLASSES {
            return (CLASS_SIZES[c], true);
        }
    }
    let hdr = (addr - core::mem::size_of::<LargeHeader>()) as *const LargeHeader;
    if (*hdr).magic == MAGIC_LARGE {
        return ((*hdr).usable_size, false);
    }
    (0, false)
}

pub unsafe fn free_ptr(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    let addr = ptr as usize;
    let page = (addr & !(PAGE_SIZE - 1)) as *mut SlabHeader;
    if (*page).magic == MAGIC_SMALL && addr >= (page as usize) + SLAB_HDR_SIZE {
        HEAP_LOCK.lock();
        HEAP.free_small(page, ptr);
        HEAP_LOCK.unlock();
        return;
    }
    let hdr = (addr - core::mem::size_of::<LargeHeader>()) as *mut LargeHeader;
    if (*hdr).magic == MAGIC_LARGE {
        let base = (*hdr).mmap_base;
        let len = (*hdr).mmap_len;
        (*hdr).magic = 0;
        HEAP_LOCK.lock();
        HEAP.live_large_bytes = HEAP.live_large_bytes.saturating_sub(len);
        HEAP_LOCK.unlock();
        sys_vm_unmap(base, len);
    }
}

pub unsafe fn realloc_ptr(ptr: *mut u8, new_size: usize) -> *mut u8 {
    if ptr.is_null() {
        return alloc_aligned(new_size, 16);
    }
    if new_size == 0 {
        free_ptr(ptr);
        return ptr::null_mut();
    }
    let (old_usable, is_small) = usable_size(ptr);
    if old_usable >= new_size && (is_small || new_size > old_usable / 2) {
        return ptr;
    }
    let new_p = alloc_aligned(new_size, 16);
    if new_p.is_null() {
        return ptr::null_mut();
    }
    let copy_n = old_usable.min(new_size);
    ptr::copy_nonoverlapping(ptr, new_p, copy_n);
    free_ptr(ptr);
    new_p
}

pub fn malloc_trim_impl() -> i32 {
    unsafe {
        HEAP_LOCK.lock();
        HEAP.trim();
        HEAP_LOCK.unlock();
    }
    1
}

// Rust `#[global_allocator]` backed by the exact same slab/mmap allocator.
pub struct NativeAllocator;

unsafe impl GlobalAlloc for NativeAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        alloc_aligned(layout.size(), layout.align())
    }
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        free_ptr(ptr);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if layout.align() <= 16 {
            realloc_ptr(ptr, new_size)
        } else {
            let new_p = alloc_aligned(new_size, layout.align());
            if !new_p.is_null() {
                ptr::copy_nonoverlapping(ptr, new_p, layout.size().min(new_size));
                free_ptr(ptr);
            }
            new_p
        }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: NativeAllocator = NativeAllocator;

// Exported C ABI functions for guest imports and C leaves.
#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut u8 {
    alloc_aligned(size, 16)
}

#[no_mangle]
pub unsafe extern "C" fn calloc(nmemb: usize, size: usize) -> *mut u8 {
    let total = match nmemb.checked_mul(size) {
        Some(t) => t,
        None => return ptr::null_mut(),
    };
    let p = alloc_aligned(total, 16);
    if !p.is_null() && total > 0 {
        ptr::write_bytes(p, 0, total);
    }
    p
}

#[no_mangle]
pub unsafe extern "C" fn realloc(ptr: *mut u8, size: usize) -> *mut u8 {
    realloc_ptr(ptr, size)
}

#[no_mangle]
pub unsafe extern "C" fn free(ptr: *mut u8) {
    free_ptr(ptr);
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(memptr: *mut *mut u8, align: usize, size: usize) -> i32 {
    if align < core::mem::size_of::<usize>() || !align.is_power_of_two() {
        return crate::abi::EINVAL;
    }
    let p = alloc_aligned(size, align);
    if p.is_null() {
        return crate::abi::ENOMEM;
    }
    *memptr = p;
    0
}

#[no_mangle]
pub unsafe extern "C" fn aligned_alloc(align: usize, size: usize) -> *mut u8 {
    if !align.is_power_of_two() {
        return ptr::null_mut();
    }
    alloc_aligned(size, align)
}

#[no_mangle]
pub extern "C" fn malloc_trim(_pad: usize) -> i32 {
    malloc_trim_impl()
}
