//! Single-source-of-truth BSP constants imported from `build/gen/minisys_v1/bsp_gen.rs`
//! plus Sv39 canonical address layout constants from SPEC §2.3 & §5.2.

#![allow(dead_code)]

include!(concat!(env!("OUT_DIR"), "/bsp_gen.rs"));

/// Sv39 page size (4 KiB).
pub const PAGE_SIZE: usize = 4096;
pub const PAGE_SHIFT: usize = 12;

/// Sv39 canonical user half upper limit (256 GiB: 0x0000_0000_0000_0000 ..= 0x0000_003F_FFFF_FFFF).
pub const USER_VA_MAX: u64 = 0x0000_003F_FFFF_FFFF;

/// User virtual address space layout.
/// Sv39 user half is 256 GiB (`0x00_0000_0000 ..= 0x3F_FFFF_FFFF`):
/// - `0x00_6000_0000 .. 0x30_0000_0000`: 190.5 GiB anonymous & file mmap arena
/// - `0x30_0000_0000 .. 0x3F_F000_0000`: 63.75 GiB thread stack pool (4,080 × 16 MiB slots)
pub const USER_MMAP_BASE: u64 = 0x0000_0000_6000_0000;
pub const USER_MMAP_END: u64 = 0x0000_0030_0000_0000;
pub const USER_STACK_POOL_TOP: u64 = 0x0000_003F_F000_0000;
pub const USER_STACK_SLOT_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB per thread stack slot
pub const USER_STACK_GUARD_SIZE: u64 = PAGE_SIZE as u64; // 4 KiB unmapped bottom guard page
pub const USER_STACK_INIT_PAGES: usize = 2; // Eagerly map top 8 KiB at thread creation

/// Sv39 canonical kernel linear direct-map base (`0xFFFF_FFC0_0000_0000 + pa`).
pub const PHYS_MAP_BASE: u64 = 0xFFFF_FFC0_0000_0000;

/// Sv39 canonical kernel high-half text/data base (`0xFFFF_FFFF_8000_0000`).
pub const KERNEL_VA_BASE: u64 = 0xFFFF_FFFF_8000_0000;

/// Constant offset between kernel high-half VA and physical DDR base.
pub const KERNEL_VA_OFFSET: u64 = KERNEL_VA_BASE - DDR_BASE;

/// CLINT register offsets (identical on QEMU `virt` and MinisysSoC, 64-bit).
pub const CLINT_MSIP_OFF: u64 = 0x0000;
pub const CLINT_MTIMECMP_OFF: u64 = 0x4000;
pub const CLINT_MTIME_OFF: u64 = 0xBFF8;

/// QEMU `virt` platform-specific constants (used only when platform_id == PLATFORM_QEMU_VIRT).
pub const QEMU_TEST_FINISHER_PA: u64 = 0x0010_0000;
pub const QEMU_TEST_FINISHER_PASS: u32 = 0x5555;
pub const QEMU_TEST_FINISHER_FAIL: u32 = 0x3333;
pub const QEMU_UART_IRQ: u32 = 10;
pub const QEMU_DEFAULT_MTIME_HZ: u64 = 10_000_000;

/// SysCtrl CSR offsets (MinisysSoC `SYSCTRL_BASE = 0x1002_0000`).
pub const SYSCTRL_MAGIC_EXPECTED: u32 = 0x4646_4631; // "FFF1"
pub const SYSCTRL_LED_OFF: u64 = 0x0010;

/// BootInfo & DTB discovery magic numbers (little-endian u32 in memory).
pub const BOOTINFO_MAGIC: u32 = 0x4646_4249; // "FFBI"
pub const BOOTINFO_VERSION: u32 = 1;
pub const DTB_MAGIC_LE: u32 = 0xEDFE_0DD0; // big-endian 0xD00D_FEED

pub const PLATFORM_QEMU_VIRT: u32 = 1;
pub const PLATFORM_MINISYS_SOC: u32 = 2;

/// Convert a physical address into its kernel linear direct-map virtual address.
#[inline(always)]
pub const fn pa_to_phys_va(pa: u64) -> usize {
    (PHYS_MAP_BASE.wrapping_add(pa)) as usize
}

/// Convert a kernel linear direct-map virtual address back to its physical address.
#[inline(always)]
pub const fn phys_va_to_pa(va: usize) -> u64 {
    (va as u64).wrapping_sub(PHYS_MAP_BASE)
}

/// Convert a kernel high-half virtual address into its physical address.
#[inline(always)]
pub const fn kernel_va_to_pa(va: usize) -> u64 {
    (va as u64).wrapping_sub(KERNEL_VA_OFFSET)
}
