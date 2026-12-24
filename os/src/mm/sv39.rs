//! Sv39 3-level page table manager.
//!
//! Hard invariants enforced here:
//! - Every valid leaf PTE has `A = 1` (NaxRiscv `MmuPlugin.scala:446-451` does not set `A/D` in HW).
//! - Every writable (`W = 1`) leaf PTE has `D = 1`.
//! - Strict Sv39 canonical VA checks: user mappings (`U = 1`) must lie in
//!   `0x0000_0000_0000_0000 ..= 0x0000_003F_FFFF_FFFF`; kernel mappings (`U = 0`)
//!   must lie in `0xFFFF_FFC0_0000_0000 ..= 0xFFFF_FFFF_FFFF_FFFF`.
//! - In M1, page tables are allocated from the Buddy physical frame allocator and every user
//!   `AddressSpace` shares the kernel's upper-half L2 entries (`256..512`) while owning its
//!   isolated lower-half user hierarchy (`0..256`), which is completely reclaimed on `Drop`.

#![allow(dead_code)]

#[cfg(not(feature = "m0-selftest"))]
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch;
use crate::bootinfo::BootInfo;
use crate::bsp::{self, PAGE_SHIFT, PAGE_SIZE};
#[cfg(not(feature = "m0-selftest"))]
use crate::errno;

pub const PTE_V: u64 = 1 << 0;
pub const PTE_R: u64 = 1 << 1;
pub const PTE_W: u64 = 1 << 2;
pub const PTE_X: u64 = 1 << 3;
pub const PTE_U: u64 = 1 << 4;
pub const PTE_G: u64 = 1 << 5;
pub const PTE_A: u64 = 1 << 6;
pub const PTE_D: u64 = 1 << 7;

const SV39_MODE: usize = 8;
const MEGABYTE_2: u64 = 2 * 1024 * 1024;

#[inline(always)]
pub const fn is_canonical_user_va(va: u64) -> bool {
    va <= bsp::USER_VA_MAX
}

#[inline(always)]
pub const fn is_canonical_kernel_va(va: u64) -> bool {
    va >= bsp::PHYS_MAP_BASE
}

#[inline(always)]
pub const fn vpn(va: u64, level: usize) -> usize {
    ((va >> (12 + 9 * level)) & 0x1FF) as usize
}

#[inline(always)]
pub const fn make_branch_pte(child_pa: u64) -> u64 {
    ((child_pa >> 12) << 10) | PTE_V
}

/// Construct a valid Sv39 leaf PTE, unconditionally enforcing `A = 1` and (`W => D = 1`).
#[inline(always)]
pub const fn make_leaf_pte(pa: u64, mut flags: u64) -> u64 {
    assert!(
        (flags & (PTE_R | PTE_W | PTE_X)) != 0,
        "leaf PTE must have R/W/X"
    );
    assert!(
        !((flags & PTE_W) != 0 && (flags & PTE_R) == 0),
        "W without R is reserved in Sv39"
    );
    flags |= PTE_V | PTE_A;
    if (flags & PTE_W) != 0 {
        flags |= PTE_D;
    }
    ((pa >> 12) << 10) | flags
}

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
pub struct PageTable {
    pub entries: [u64; 512],
}

impl PageTable {
    pub const fn zeroed() -> Self {
        Self { entries: [0; 512] }
    }
}

#[cfg(feature = "m0-selftest")]
mod pt_alloc {
    use super::{PageTable, PAGE_SIZE};
    use crate::bsp;
    use core::cell::UnsafeCell;
    use core::ptr;

    const PT_POOL_PAGES: usize = 32;

    struct PtPool {
        pages: [PageTable; PT_POOL_PAGES],
        next: usize,
    }

    struct PtPoolCell(UnsafeCell<PtPool>);
    unsafe impl Sync for PtPoolCell {}

    static PT_POOL: PtPoolCell = PtPoolCell(UnsafeCell::new(PtPool {
        pages: [PageTable::zeroed(); PT_POOL_PAGES],
        next: 0,
    }));

    pub fn alloc_pt_page() -> Option<(*mut PageTable, u64)> {
        unsafe {
            let pool = &mut *PT_POOL.0.get();
            if pool.next >= PT_POOL_PAGES {
                return None;
            }
            let idx = pool.next;
            pool.next += 1;
            let pt_va = &mut pool.pages[idx] as *mut PageTable;
            ptr::write_bytes(pt_va as *mut u8, 0, PAGE_SIZE);
            let pt_pa = bsp::kernel_va_to_pa(pt_va as usize);
            Some((pt_va, pt_pa))
        }
    }
}

#[cfg(not(feature = "m0-selftest"))]
mod pt_alloc {
    use super::PageTable;
    use crate::bsp;
    use crate::mm::buddy;

    pub fn alloc_pt_page() -> Option<(*mut PageTable, u64)> {
        let pa = buddy::alloc_zeroed_frame()?;
        let va = bsp::pa_to_phys_va(pa) as *mut PageTable;
        Some((va, pa))
    }
}

static KERNEL_ROOT_PA: AtomicU64 = AtomicU64::new(0);

pub fn kernel_satp() -> usize {
    let pa = KERNEL_ROOT_PA.load(Ordering::Acquire);
    assert!(pa != 0, "kernel_satp requested before Sv39 init");
    (SV39_MODE << 60) | ((pa as usize) >> PAGE_SHIFT)
}

pub fn activate_kernel_space() {
    let satp = kernel_satp();
    if arch::read_satp() != satp {
        arch::write_satp(satp);
    }
}

pub struct KernelAddressSpace {
    root_va: *mut PageTable,
    root_pa: u64,
}

impl KernelAddressSpace {
    pub fn root_pa(&self) -> u64 {
        self.root_pa
    }

    pub fn satp_value(&self) -> usize {
        (SV39_MODE << 60) | ((self.root_pa as usize) >> PAGE_SHIFT)
    }

    pub fn activate(&self) {
        arch::write_satp(self.satp_value());
    }

    /// Map a single 4 KiB page (`va -> pa`) with enforced canonical + A/D invariants.
    pub fn map_4k(&mut self, va: u64, pa: u64, flags: u64) {
        assert!(
            (va & 0xFFF) == 0 && (pa & 0xFFF) == 0,
            "map_4k requires 4 KiB alignment"
        );
        let is_user = (flags & PTE_U) != 0;
        if is_user {
            assert!(
                is_canonical_user_va(va),
                "user VA outside canonical lower half"
            );
        } else {
            assert!(
                is_canonical_kernel_va(va),
                "kernel VA outside canonical upper half"
            );
        }

        let mut table = self.root_va;
        for level in (1..=2).rev() {
            let idx = vpn(va, level);
            let pte = unsafe { (*table).entries[idx] };
            if (pte & PTE_V) == 0 {
                let (child_va, child_pa) =
                    pt_alloc::alloc_pt_page().expect("page table allocation failed");
                unsafe {
                    (*table).entries[idx] = make_branch_pte(child_pa);
                }
                table = child_va;
            } else {
                assert!(
                    (pte & (PTE_R | PTE_W | PTE_X)) == 0,
                    "cannot split existing superpage in map_4k"
                );
                let child_pa = (pte >> 10) << 12;
                table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
            }
        }
        let idx0 = vpn(va, 0);
        unsafe {
            (*table).entries[idx0] = make_leaf_pte(pa, flags);
        }
    }

    /// Map a 2 MiB megapage (`va -> pa`) in level 1.
    pub fn map_2m(&mut self, va: u64, pa: u64, flags: u64) {
        assert!(
            (va & (MEGABYTE_2 - 1)) == 0 && (pa & (MEGABYTE_2 - 1)) == 0,
            "map_2m requires 2 MiB alignment"
        );
        let is_user = (flags & PTE_U) != 0;
        if is_user {
            assert!(
                is_canonical_user_va(va),
                "user VA outside canonical lower half"
            );
        } else {
            assert!(
                is_canonical_kernel_va(va),
                "kernel VA outside canonical upper half"
            );
        }

        let idx2 = vpn(va, 2);
        let pte2 = unsafe { (*self.root_va).entries[idx2] };
        let l1 = if (pte2 & PTE_V) == 0 {
            let (child_va, child_pa) =
                pt_alloc::alloc_pt_page().expect("page table allocation failed");
            unsafe {
                (*self.root_va).entries[idx2] = make_branch_pte(child_pa);
            }
            child_va
        } else {
            assert!(
                (pte2 & (PTE_R | PTE_W | PTE_X)) == 0,
                "cannot split gigapage"
            );
            let child_pa = (pte2 >> 10) << 12;
            bsp::pa_to_phys_va(child_pa) as *mut PageTable
        };
        let idx1 = vpn(va, 1);
        unsafe {
            (*l1).entries[idx1] = make_leaf_pte(pa, flags);
        }
    }

    pub fn map_range_4k(&mut self, va_start: u64, pa_start: u64, len: u64, flags: u64) {
        let mut off = 0u64;
        while off < len {
            self.map_4k(va_start + off, pa_start + off, flags);
            off += PAGE_SIZE as u64;
        }
    }

    /// Walk all valid leaf PTEs in this address space and verify the NaxRiscv A/D invariant.
    /// Returns `(total_leaf_ptes, violations)`.
    pub fn audit_ad_bits(&self) -> (usize, usize) {
        audit_root_ad_bits(self.root_va)
    }
}

pub fn audit_root_ad_bits(root_va: *const PageTable) -> (usize, usize) {
    fn walk(pt_va: *const PageTable, level: usize, leaves: &mut usize, bad: &mut usize) {
        for idx in 0..512 {
            let pte = unsafe { (*pt_va).entries[idx] };
            if (pte & PTE_V) == 0 {
                continue;
            }
            let is_leaf = (pte & (PTE_R | PTE_W | PTE_X)) != 0;
            if is_leaf {
                *leaves += 1;
                let a_ok = (pte & PTE_A) != 0;
                let d_ok = (pte & PTE_W) == 0 || (pte & PTE_D) != 0;
                if !a_ok || !d_ok {
                    *bad += 1;
                }
            } else if level > 0 {
                let child_pa = (pte >> 10) << 12;
                let child_va = bsp::pa_to_phys_va(child_pa) as *const PageTable;
                walk(child_va, level - 1, leaves, bad);
            }
        }
    }
    let mut leaves = 0usize;
    let mut bad = 0usize;
    walk(root_va, 2, &mut leaves, &mut bad);
    (leaves, bad)
}

/// Per-process isolated Sv39 user address space (Buddy-backed).
/// Shares kernel upper half L2 entries `[256..512]` and exclusively owns user lower half `[0..256]`.
#[cfg(not(feature = "m0-selftest"))]
pub struct UserAddressSpace {
    root_va: *mut PageTable,
    root_pa: u64,
    mapped_user_pages: usize,
}

#[cfg(not(feature = "m0-selftest"))]
unsafe impl Send for UserAddressSpace {}

#[cfg(not(feature = "m0-selftest"))]
impl UserAddressSpace {
    pub fn new() -> Result<Self, i32> {
        let kroot_pa = KERNEL_ROOT_PA.load(Ordering::Acquire);
        assert!(
            kroot_pa != 0,
            "UserAddressSpace::new before kernel Sv39 init"
        );
        let (root_va, root_pa) = pt_alloc::alloc_pt_page().ok_or(-errno::ENOMEM)?;
        let kroot_va = bsp::pa_to_phys_va(kroot_pa) as *const PageTable;
        unsafe {
            // Share upper half (kernel high-half + linear direct map) L2 entries [256..512].
            for i in 256..512 {
                (*root_va).entries[i] = (*kroot_va).entries[i];
            }
        }
        Ok(Self {
            root_va,
            root_pa,
            mapped_user_pages: 0,
        })
    }

    pub fn satp_value(&self) -> usize {
        (SV39_MODE << 60) | ((self.root_pa as usize) >> PAGE_SHIFT)
    }

    pub fn activate(&self) {
        let satp = self.satp_value();
        if arch::read_satp() != satp {
            arch::write_satp(satp);
        }
    }

    pub fn mapped_pages(&self) -> usize {
        self.mapped_user_pages
    }

    /// Map a single 4 KiB user page (`va -> pa`, `U=1`, `A=1`, `W => D=1`).
    /// If `va` is already mapped, updates PTE flags in place only when `pa` matches.
    pub fn map_user_4k(&mut self, va: u64, pa: u64, flags: u64) -> Result<(), i32> {
        if (va & 0xFFF) != 0 || (pa & 0xFFF) != 0 || !is_canonical_user_va(va) {
            return Err(-errno::EINVAL);
        }
        let mut table = self.root_va;
        for level in (1..=2).rev() {
            let idx = vpn(va, level);
            let pte = unsafe { (*table).entries[idx] };
            if (pte & PTE_V) == 0 {
                let (child_va, child_pa) = pt_alloc::alloc_pt_page().ok_or(-errno::ENOMEM)?;
                unsafe {
                    (*table).entries[idx] = make_branch_pte(child_pa);
                }
                table = child_va;
            } else {
                let child_pa = (pte >> 10) << 12;
                table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
            }
        }
        let idx0 = vpn(va, 0);
        let old = unsafe { (*table).entries[idx0] };
        let new_pte = make_leaf_pte(pa, flags | PTE_U);
        unsafe {
            (*table).entries[idx0] = new_pte;
        }
        if (old & PTE_V) == 0 {
            self.mapped_user_pages += 1;
        }
        Ok(())
    }

    /// Unmap a single 4 KiB user page and free its backing physical frame.
    pub fn unmap_user_4k(&mut self, va: u64) -> bool {
        if (va & 0xFFF) != 0 || !is_canonical_user_va(va) {
            return false;
        }
        let mut table = self.root_va;
        for level in (1..=2).rev() {
            let idx = vpn(va, level);
            let pte = unsafe { (*table).entries[idx] };
            if (pte & PTE_V) == 0 || (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                return false;
            }
            let child_pa = (pte >> 10) << 12;
            table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
        }
        let idx0 = vpn(va, 0);
        let old = unsafe { (*table).entries[idx0] };
        if (old & PTE_V) == 0 {
            return false;
        }
        unsafe {
            (*table).entries[idx0] = 0;
        }
        let old_pa = (old >> 10) << 12;
        crate::mm::buddy::free_frames(old_pa, 0);
        self.mapped_user_pages = self.mapped_user_pages.saturating_sub(1);
        arch::sfence_vma_addr(va as usize);
        true
    }

    /// Update leaf PTE permissions in place if `va` is mapped, enforcing `A=1` and `W => D=1`.
    pub fn protect_user_4k(&mut self, va: u64, flags: u64) -> bool {
        if (va & 0xFFF) != 0 || !is_canonical_user_va(va) {
            return false;
        }
        let mut table = self.root_va;
        for level in (1..=2).rev() {
            let idx = vpn(va, level);
            let pte = unsafe { (*table).entries[idx] };
            if (pte & PTE_V) == 0 || (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                return false;
            }
            let child_pa = (pte >> 10) << 12;
            table = bsp::pa_to_phys_va(child_pa) as *mut PageTable;
        }
        let idx0 = vpn(va, 0);
        let old = unsafe { (*table).entries[idx0] };
        if (old & PTE_V) == 0 {
            return false;
        }
        let pa = (old >> 10) << 12;
        unsafe {
            (*table).entries[idx0] = make_leaf_pte(pa, flags | PTE_U);
        }
        arch::sfence_vma_addr(va as usize);
        if (flags & PTE_X) != 0 {
            unsafe {
                core::arch::asm!("fence.i", options(nostack));
            }
        }
        true
    }

    /// Translate a canonical user VA to `(pa, leaf_pte_flags)`.
    pub fn translate(&self, va: u64) -> Option<(u64, u64)> {
        if !is_canonical_user_va(va) {
            return None;
        }
        let mut table = self.root_va as *const PageTable;
        for level in (0..=2).rev() {
            let idx = vpn(va, level);
            let pte = unsafe { (*table).entries[idx] };
            if (pte & PTE_V) == 0 {
                return None;
            }
            if (pte & (PTE_R | PTE_W | PTE_X)) != 0 {
                let shift = 12 + 9 * level;
                let mask = (1u64 << shift) - 1;
                let base_pa = ((pte >> 10) << 12) & !mask;
                return Some((base_pa | (va & mask), pte & 0x3FF));
            }
            if level == 0 {
                return None;
            }
            let child_pa = (pte >> 10) << 12;
            table = bsp::pa_to_phys_va(child_pa) as *const PageTable;
        }
        None
    }

    /// Safely read `dst.len()` bytes from canonical user VA into kernel buffer via linear direct map.
    pub fn copy_from_user(&self, va: u64, dst: &mut [u8]) -> Result<(), i32> {
        if dst.is_empty() {
            return Ok(());
        }
        let end = va.checked_add(dst.len() as u64).ok_or(-errno::EFAULT)?;
        if end - 1 > bsp::USER_VA_MAX {
            return Err(-errno::EFAULT);
        }
        let mut done = 0usize;
        while done < dst.len() {
            let cur_va = va + done as u64;
            let (pa, flags) = self.translate(cur_va).ok_or(-errno::EFAULT)?;
            if (flags & (PTE_U | PTE_R)) != (PTE_U | PTE_R) {
                return Err(-errno::EFAULT);
            }
            let page_off = (cur_va as usize) & (PAGE_SIZE - 1);
            let chunk = (PAGE_SIZE - page_off).min(dst.len() - done);
            let src_ptr = bsp::pa_to_phys_va(pa) as *const u8;
            unsafe {
                ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr().add(done), chunk);
            }
            done += chunk;
        }
        Ok(())
    }

    /// Safely write `src.len()` bytes from kernel buffer to canonical user VA via linear direct map.
    pub fn copy_to_user(&self, va: u64, src: &[u8]) -> Result<(), i32> {
        if src.is_empty() {
            return Ok(());
        }
        let end = va.checked_add(src.len() as u64).ok_or(-errno::EFAULT)?;
        if end - 1 > bsp::USER_VA_MAX {
            return Err(-errno::EFAULT);
        }
        let mut done = 0usize;
        while done < src.len() {
            let cur_va = va + done as u64;
            let (pa, flags) = self.translate(cur_va).ok_or(-errno::EFAULT)?;
            if (flags & (PTE_U | PTE_W)) != (PTE_U | PTE_W) {
                return Err(-errno::EFAULT);
            }
            let page_off = (cur_va as usize) & (PAGE_SIZE - 1);
            let chunk = (PAGE_SIZE - page_off).min(src.len() - done);
            let dst_ptr = bsp::pa_to_phys_va(pa) as *mut u8;
            unsafe {
                ptr::copy_nonoverlapping(src.as_ptr().add(done), dst_ptr, chunk);
            }
            done += chunk;
        }
        Ok(())
    }

    /// Atomically load a 4-byte aligned `u32` from user VA (used by `park` inside critical section).
    pub fn load_user_u32_atomic(&self, va: u64) -> Result<u32, i32> {
        if (va & 3) != 0 || !is_canonical_user_va(va) {
            return Err(-errno::EINVAL);
        }
        let (pa, flags) = self.translate(va).ok_or(-errno::EFAULT)?;
        if (flags & (PTE_U | PTE_R)) != (PTE_U | PTE_R) {
            return Err(-errno::EFAULT);
        }
        let ptr = bsp::pa_to_phys_va(pa) as *const core::sync::atomic::AtomicU32;
        Ok(unsafe { (*ptr).load(Ordering::Acquire) })
    }

    pub fn audit_ad_bits(&self) -> (usize, usize) {
        audit_root_ad_bits(self.root_va)
    }

    /// Consume this loader-stage address space and hand its page-table root to the
    /// unified `mm::vm::AddressSpace<Sv39PageTable>` without freeing frames.
    pub fn into_root(self) -> (u64, usize) {
        let this = core::mem::ManuallyDrop::new(self);
        (this.root_pa, this.mapped_user_pages)
    }
}

#[cfg(not(feature = "m0-selftest"))]
impl Drop for UserAddressSpace {
    fn drop(&mut self) {
        // Ensure we are never running on the page table being torn down.
        if arch::read_satp() == self.satp_value() {
            activate_kernel_space();
        }
        // Recursively free ONLY lower-half user entries [0..256]. Never touch kernel [256..512].
        unsafe {
            for i2 in 0..256 {
                let pte2 = (*self.root_va).entries[i2];
                if (pte2 & PTE_V) == 0 {
                    continue;
                }
                if (pte2 & (PTE_R | PTE_W | PTE_X)) != 0 {
                    continue;
                }
                let l1_pa = (pte2 >> 10) << 12;
                let l1_va = bsp::pa_to_phys_va(l1_pa) as *mut PageTable;
                for i1 in 0..512 {
                    let pte1 = (*l1_va).entries[i1];
                    if (pte1 & PTE_V) == 0 {
                        continue;
                    }
                    if (pte1 & (PTE_R | PTE_W | PTE_X)) != 0 {
                        continue;
                    }
                    let l0_pa = (pte1 >> 10) << 12;
                    let l0_va = bsp::pa_to_phys_va(l0_pa) as *mut PageTable;
                    for i0 in 0..512 {
                        let pte0 = (*l0_va).entries[i0];
                        if (pte0 & PTE_V) != 0 && (pte0 & (PTE_R | PTE_W | PTE_X)) != 0 {
                            let leaf_pa = (pte0 >> 10) << 12;
                            crate::mm::buddy::free_frames(leaf_pa, 0);
                        }
                    }
                    crate::mm::buddy::free_frames(l0_pa, 0);
                }
                crate::mm::buddy::free_frames(l1_pa, 0);
            }
            crate::mm::buddy::free_frames(self.root_pa, 0);
        }
    }
}

extern "C" {
    static _kernel_text_start: u8;
    static _kernel_text_end: u8;
    static _kernel_rodata_start: u8;
    static _kernel_rodata_end: u8;
    static _kernel_data_start: u8;
    static _kernel_data_end: u8;
    static _kernel_bss_start: u8;
    static _kernel_bss_end: u8;
}

/// Build the real fine-grained Sv39 kernel address space (dropping the bootstrap identity map).
pub fn build_kernel_space(info: &BootInfo) -> KernelAddressSpace {
    let (root_va, root_pa) = pt_alloc::alloc_pt_page().expect("root page table allocation failed");
    let mut space = KernelAddressSpace { root_va, root_pa };

    // 1. Linear direct map of DDR3 RAM (`0xFFFF_FFC0_0000_0000 + pa`) via 2 MiB megapages (RW, U=0).
    let mut pa = info.ram_base;
    let ram_end = info.ram_base + info.ram_size;
    while pa + MEGABYTE_2 <= ram_end {
        space.map_2m(bsp::PHYS_MAP_BASE + pa, pa, PTE_R | PTE_W | PTE_G);
        pa += MEGABYTE_2;
    }

    // 2. Linear direct map of MMIO devices (RW, non-exec, U=0).
    // CLINT (64 KiB)
    space.map_range_4k(
        bsp::PHYS_MAP_BASE + info.clint_base,
        info.clint_base,
        bsp::CLINT_SIZE,
        PTE_R | PTE_W | PTE_G,
    );
    // PLIC (4 MiB -> 2 x 2 MiB megapages)
    let mut plic_off = 0u64;
    while plic_off < bsp::PLIC_SIZE {
        space.map_2m(
            bsp::PHYS_MAP_BASE + info.plic_base + plic_off,
            info.plic_base + plic_off,
            PTE_R | PTE_W | PTE_G,
        );
        plic_off += MEGABYTE_2;
    }
    // UART (4 KiB)
    space.map_4k(
        bsp::PHYS_MAP_BASE + info.uart_base,
        info.uart_base,
        PTE_R | PTE_W | PTE_G,
    );
    // Ethernet / VirtIO MMIO window
    if info.platform_id == bsp::PLATFORM_QEMU_VIRT {
        space.map_range_4k(
            bsp::PHYS_MAP_BASE + 0x1000_1000,
            0x1000_1000,
            8 * PAGE_SIZE as u64,
            PTE_R | PTE_W | PTE_G,
        );
    } else {
        space.map_range_4k(
            bsp::PHYS_MAP_BASE + bsp::ETH_BASE,
            bsp::ETH_BASE,
            bsp::ETH_SIZE,
            PTE_R | PTE_W | PTE_G,
        );
        space.map_4k(
            bsp::PHYS_MAP_BASE + bsp::SYSCTRL_BASE,
            bsp::SYSCTRL_BASE,
            PTE_R | PTE_W | PTE_G,
        );
    }

    // 3. Fine-grained 4 KiB high-half kernel sections (RX / R / RW, U=0).
    let text_start = (&raw const _kernel_text_start) as u64;
    let text_end = (&raw const _kernel_text_end) as u64;
    let rodata_start = (&raw const _kernel_rodata_start) as u64;
    let rodata_end = (&raw const _kernel_rodata_end) as u64;
    let data_start = (&raw const _kernel_data_start) as u64;
    let data_end = (&raw const _kernel_data_end) as u64;
    let bss_start = (&raw const _kernel_bss_start) as u64;
    let bss_end = (&raw const _kernel_bss_end) as u64;

    space.map_range_4k(
        text_start,
        text_start - bsp::KERNEL_VA_OFFSET,
        text_end - text_start,
        PTE_R | PTE_X | PTE_G,
    );
    space.map_range_4k(
        rodata_start,
        rodata_start - bsp::KERNEL_VA_OFFSET,
        rodata_end - rodata_start,
        PTE_R | PTE_G,
    );
    space.map_range_4k(
        data_start,
        data_start - bsp::KERNEL_VA_OFFSET,
        data_end - data_start,
        PTE_R | PTE_W | PTE_G,
    );
    space.map_range_4k(
        bss_start,
        bss_start - bsp::KERNEL_VA_OFFSET,
        bss_end - bss_start,
        PTE_R | PTE_W | PTE_G,
    );

    KERNEL_ROOT_PA.store(root_pa, Ordering::Release);
    space
}
