//! RISC-V RV64 privilege CSR helpers, M-mode minimal call interface, IRQ guard, and trap/boot assembly.

#![allow(dead_code)]

use core::arch::asm;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(feature = "m0-selftest"))]
pub mod fp;
pub mod mboot;
pub mod mboot_emul;
#[cfg(not(feature = "m0-selftest"))]
pub mod mboot_emul_fp;
#[cfg(not(feature = "m0-selftest"))]
pub mod switch;
pub mod trap;

// sstatus / mstatus bits
pub const SSTATUS_SIE: usize = 1 << 1;
pub const SSTATUS_SPIE: usize = 1 << 5;
pub const SSTATUS_SPP: usize = 1 << 8;
pub const SSTATUS_FS_OFF: usize = 0 << 13;
pub const SSTATUS_FS_INITIAL: usize = 1 << 13;
pub const SSTATUS_FS_CLEAN: usize = 2 << 13;
pub const SSTATUS_FS_DIRTY: usize = 3 << 13;
pub const SSTATUS_FS_MASK: usize = 3 << 13;
pub const SSTATUS_SUM: usize = 1 << 18;

// sie / sip bits
pub const SIE_SSIE: usize = 1 << 1;
pub const SIE_STIE: usize = 1 << 5;
pub const SIE_SEIE: usize = 1 << 9;

// scause codes
pub const SCAUSE_INTERRUPT_BIT: usize = 1usize << 63;
pub const IRQ_S_SOFT: usize = 1;
pub const IRQ_S_TIMER: usize = 5;
pub const IRQ_S_EXT: usize = 9;

pub const EXC_INST_MISALIGNED: usize = 0;
pub const EXC_INST_ACCESS_FAULT: usize = 1;
pub const EXC_ILLEGAL_INSN: usize = 2;
pub const EXC_BREAKPOINT: usize = 3;
pub const EXC_LOAD_MISALIGNED: usize = 4;
pub const EXC_LOAD_ACCESS_FAULT: usize = 5;
pub const EXC_STORE_MISALIGNED: usize = 6;
pub const EXC_STORE_ACCESS_FAULT: usize = 7;
pub const EXC_USER_ECALL: usize = 8;
pub const EXC_SUPERVISOR_ECALL: usize = 9;
pub const EXC_INST_PAGE_FAULT: usize = 12;
pub const EXC_LOAD_PAGE_FAULT: usize = 13;
pub const EXC_STORE_PAGE_FAULT: usize = 15;

// M-mode minimal S-ecall IDs (SPEC §2.5 #5)
pub const MCALL_SET_TIMER: usize = 0;
pub const MCALL_CONSOLE_PUTCHAR: usize = 1;
pub const MCALL_SHUTDOWN: usize = 2;

#[inline(always)]
pub fn rdtime() -> u64 {
    let val: u64;
    unsafe {
        asm!("rdtime {}", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn rdcycle() -> u64 {
    let val: u64;
    unsafe {
        asm!("rdcycle {}", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn read_sstatus() -> usize {
    let val: usize;
    unsafe {
        asm!("csrr {}, sstatus", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn set_sstatus_bits(bits: usize) {
    unsafe {
        asm!("csrs sstatus, {}", in(reg) bits, options(nomem, nostack));
    }
}

#[inline(always)]
pub fn clear_sstatus_bits(bits: usize) {
    unsafe {
        asm!("csrc sstatus, {}", in(reg) bits, options(nomem, nostack));
    }
}

/// Disable S-mode interrupts and return whether SIE was previously enabled.
#[inline(always)]
pub fn irq_disable() -> bool {
    let prev: usize;
    unsafe {
        asm!("csrrci {}, sstatus, 2", out(reg) prev, options(nomem, nostack));
    }
    (prev & SSTATUS_SIE) != 0
}

/// Restore S-mode interrupt enable state from a previous `irq_disable()` call.
#[inline(always)]
pub fn irq_restore(was_enabled: bool) {
    if was_enabled {
        set_sstatus_bits(SSTATUS_SIE);
    }
}

/// Single-core IRQ-safe mutex: disables S-mode interrupts while locked and restores prior SIE on drop.
pub struct IrqLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for IrqLock<T> {}
unsafe impl<T: Send> Send for IrqLock<T> {}

pub struct IrqLockGuard<'a, T> {
    lock: &'a IrqLock<T>,
    prev_sie: bool,
}

impl<T> IrqLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    #[inline]
    pub fn lock(&self) -> IrqLockGuard<'_, T> {
        let prev_sie = irq_disable();
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            panic!("IrqLock recursive lock detected on single core");
        }
        IrqLockGuard {
            lock: self,
            prev_sie,
        }
    }
}

impl<T> Deref for IrqLockGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqLockGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for IrqLockGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        irq_restore(self.prev_sie);
    }
}

#[inline(always)]
pub fn read_sie() -> usize {
    let val: usize;
    unsafe {
        asm!("csrr {}, sie", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn set_sie_bits(bits: usize) {
    unsafe {
        asm!("csrs sie, {}", in(reg) bits, options(nomem, nostack));
    }
}

#[inline(always)]
pub fn clear_sie_bits(bits: usize) {
    unsafe {
        asm!("csrc sie, {}", in(reg) bits, options(nomem, nostack));
    }
}

#[inline(always)]
pub fn read_sip() -> usize {
    let val: usize;
    unsafe {
        asm!("csrr {}, sip", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn write_scounteren(val: usize) {
    unsafe {
        asm!("csrw scounteren, {}", in(reg) val, options(nomem, nostack));
    }
}

#[inline(always)]
pub fn read_scounteren() -> usize {
    let val: usize;
    unsafe {
        asm!("csrr {}, scounteren", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn read_stvec() -> usize {
    let val: usize;
    unsafe {
        asm!("csrr {}, stvec", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn write_satp(val: usize) {
    unsafe {
        asm!(
            "csrw satp, {}",
            "sfence.vma zero, zero",
            in(reg) val,
            options(nostack)
        );
    }
}

#[inline(always)]
pub fn read_satp() -> usize {
    let val: usize;
    unsafe {
        asm!("csrr {}, satp", out(reg) val, options(nomem, nostack));
    }
    val
}

#[inline(always)]
pub fn sfence_vma_all() {
    unsafe {
        asm!("sfence.vma zero, zero", options(nostack));
    }
}

#[inline(always)]
pub fn sfence_vma_addr(va: usize) {
    unsafe {
        asm!("sfence.vma {}, zero", in(reg) va, options(nostack));
    }
}

#[inline(always)]
pub fn fence_i() {
    unsafe {
        asm!("fence.i", options(nostack));
    }
}

#[inline(always)]
pub fn wfi() {
    unsafe {
        asm!("wfi", options(nomem, nostack));
    }
}

#[inline(always)]
fn mcall(id: usize, arg0: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") arg0 as isize => ret,
            in("a7") id,
            options(nostack)
        );
    }
    ret
}

/// S-ecall `a7 = 0`: program CLINT `mtimecmp` deadline and clear pending STIP.
#[inline(always)]
pub fn mcall_set_timer(deadline: u64) {
    let _ = mcall(MCALL_SET_TIMER, deadline as usize);
}

/// S-ecall `a7 = 1`: emit one byte via M-mode UART fallback.
#[inline(always)]
pub fn mcall_console_putchar(ch: u8) {
    let _ = mcall(MCALL_CONSOLE_PUTCHAR, ch as usize);
}

/// S-ecall `a7 = 2`: shut down platform (QEMU test finisher or Minisys SysCtrl LED + halt).
#[inline(always)]
pub fn mcall_shutdown(code: u32) -> ! {
    let _ = mcall(MCALL_SHUTDOWN, code as usize);
    loop {
        wfi();
    }
}

static M_CTX_PA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub fn set_m_ctx_pa(pa: u64) {
    M_CTX_PA.store(pa, core::sync::atomic::Ordering::Release);
}

/// Read the M-mode synthetic U->S trap injection counter (stored at `M_CTX[34]`).
pub fn m_inject_count() -> u64 {
    let base_pa = M_CTX_PA.load(core::sync::atomic::Ordering::Acquire);
    if base_pa == 0 {
        return 0;
    }
    unsafe {
        let va = crate::bsp::pa_to_phys_va(base_pa + 34 * 8) as *const u64;
        core::ptr::read_volatile(va)
    }
}
