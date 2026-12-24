//! S-mode trap entry (`s_trap_entry`), U-mode trampoline (`enter_user_mode`),
//! and S-mode interrupt/exception dispatch.

use core::arch::global_asm;
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::arch::{
    self, mcall_set_timer, mcall_shutdown, IRQ_S_EXT, IRQ_S_TIMER, SCAUSE_INTERRUPT_BIT,
};
use crate::drivers::{plic, uart};
use crate::kprintln;

/// Full integer + CSR trap frame shared between S-mode traps and U-mode execution.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct TrapFrame {
    pub regs: [usize; 32], // offset 0..256 (x0..x31)
    pub sstatus: usize,    // offset 256
    pub sepc: usize,       // offset 264
    pub scause: usize,     // offset 272
    pub stval: usize,      // offset 280
    pub kernel_sp: usize,  // offset 288 (saved S-mode sp while running U-mode)
    pub _pad: usize,       // offset 296 (keep 16-byte aligned size = 304)
}

pub const TRAP_FRAME_SIZE: usize = size_of::<TrapFrame>();

const _: () = {
    assert!(offset_of!(TrapFrame, regs) == 0);
    assert!(offset_of!(TrapFrame, sstatus) == 256);
    assert!(offset_of!(TrapFrame, sepc) == 264);
    assert!(offset_of!(TrapFrame, scause) == 272);
    assert!(offset_of!(TrapFrame, stval) == 280);
    assert!(offset_of!(TrapFrame, kernel_sp) == 288);
    assert!(TRAP_FRAME_SIZE == 304);
};

impl TrapFrame {
    pub const fn zeroed() -> Self {
        Self {
            regs: [0; 32],
            sstatus: 0,
            sepc: 0,
            scause: 0,
            stval: 0,
            kernel_sp: 0,
            _pad: 0,
        }
    }
}

static TIMER_TICKS: AtomicU64 = AtomicU64::new(0);
static TIMER_PERIOD_TICKS: AtomicU64 = AtomicU64::new(0);
static LAST_TIMER_TIME: AtomicU64 = AtomicU64::new(0);
static TIMER_MONOTONIC_ERRS: AtomicU64 = AtomicU64::new(0);
static EXT_IRQS: AtomicU64 = AtomicU64::new(0);
static UART_IRQ_NUM: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Set by every 4 ms timer interrupt, including those taken while executing
/// S-mode syscall/page-fault code on behalf of a user thread.  The safe point
/// in `user_thread_entry` consumes it before re-entering U-mode so a timer
/// tick is never silently lost to preemption just because it landed in the
/// kernel path.
static PREEMPT_PENDING: AtomicBool = AtomicBool::new(false);

#[allow(dead_code)]
pub fn set_uart_irq(irq: u32) {
    UART_IRQ_NUM.store(irq, Ordering::Release);
}

pub fn timer_ticks() -> u64 {
    TIMER_TICKS.load(Ordering::Acquire)
}

pub fn timer_monotonic_errors() -> u64 {
    TIMER_MONOTONIC_ERRS.load(Ordering::Acquire)
}

pub fn ext_irqs() -> u64 {
    EXT_IRQS.load(Ordering::Acquire)
}

/// Consume a pending timer preemption request (single winner).
pub fn take_preempt_request() -> bool {
    PREEMPT_PENDING.swap(false, Ordering::AcqRel)
}

/// Arm periodic S-mode timer ticks via M-mode S-ecall `set_timer`.
pub fn start_periodic_timer(period_ticks: u64) {
    TIMER_TICKS.store(0, Ordering::Release);
    TIMER_MONOTONIC_ERRS.store(0, Ordering::Release);
    TIMER_PERIOD_TICKS.store(period_ticks, Ordering::Release);
    let now = arch::rdtime();
    LAST_TIMER_TIME.store(now, Ordering::Release);
    mcall_set_timer(now.wrapping_add(period_ticks));
}

pub fn stop_periodic_timer() {
    TIMER_PERIOD_TICKS.store(0, Ordering::Release);
    mcall_set_timer(u64::MAX);
}

/// Handle S-mode interrupts (STIP / SEIP), callable both from kernel-mode traps and
/// from the U-mode trap loop.
pub fn handle_s_interrupt(cause_code: usize) -> bool {
    match cause_code {
        IRQ_S_TIMER => {
            let now = arch::rdtime();
            let prev = LAST_TIMER_TIME.swap(now, Ordering::AcqRel);
            if now < prev {
                TIMER_MONOTONIC_ERRS.fetch_add(1, Ordering::Relaxed);
            }
            TIMER_TICKS.fetch_add(1, Ordering::Release);
            PREEMPT_PENDING.store(true, Ordering::Release);
            let period = TIMER_PERIOD_TICKS.load(Ordering::Acquire);
            if period != 0 {
                mcall_set_timer(now.wrapping_add(period));
            } else {
                mcall_set_timer(u64::MAX);
            }
            true
        }
        IRQ_S_EXT => {
            let irq = plic::claim();
            if irq != 0 {
                EXT_IRQS.fetch_add(1, Ordering::Relaxed);
                let uart_irq = UART_IRQ_NUM.load(Ordering::Acquire);
                if uart_irq != 0 && irq == uart_irq {
                    let got_rx = uart::handle_irq();
                    plic::complete(irq);
                    #[cfg(not(feature = "m0-selftest"))]
                    if got_rx {
                        crate::task::notify_uart_rx();
                    }
                } else {
                    #[cfg(not(feature = "m0-selftest"))]
                    {
                        let net_irq = crate::drivers::net::net_irq_num();
                        if net_irq != 0 && irq == net_irq {
                            crate::drivers::net::ack_irq_from_trap();
                            plic::complete(irq);
                            crate::net::notify_irq();
                        } else {
                            plic::complete(irq);
                        }
                    }
                    #[cfg(feature = "m0-selftest")]
                    {
                        plic::complete(irq);
                    }
                }
            }
            true
        }
        _ => false,
    }
}

/// Called from `s_trap_entry` when a trap occurs while executing in S-mode (`sscratch == 0`).
#[no_mangle]
extern "C" fn s_kernel_trap_handler(tf: &mut TrapFrame) {
    if (tf.scause & SCAUSE_INTERRUPT_BIT) != 0 {
        let code = tf.scause & !SCAUSE_INTERRUPT_BIT;
        if handle_s_interrupt(code) {
            return;
        }
    }
    kprintln!(
        "[S-PANIC] unexpected S-mode trap: scause={:#x} sepc={:#x} stval={:#x} sstatus={:#x}",
        tf.scause,
        tf.sepc,
        tf.stval,
        tf.sstatus
    );
    mcall_shutdown(2);
}

extern "C" {
    /// Enter U-mode using `tf` and return when ANY U-mode trap returns to S-mode.
    /// Upon return, `tf` holds the full captured U-mode register + CSR state.
    pub fn enter_user_mode(tf: &mut TrapFrame);
}

global_asm!(
    r#"
.section .text, "ax"

# ----------------------------------------------------------------------
# S-mode Direct trap entry (`stvec`).
# Invariant:
#   - While in S-mode: `sscratch == 0`
#   - While in U-mode: `sscratch == &TrapFrame`
# ----------------------------------------------------------------------
.globl s_trap_entry
.balign 4
s_trap_entry:
    csrrw sp, sscratch, sp
    bnez sp, .Ltrap_from_user

    # ---- Path A: Trap from S-mode (sp == 0, sscratch == kernel_sp) ----
    csrrw sp, sscratch, sp      # Restore kernel_sp; keep sscratch == 0
    addi sp, sp, -{TF_SIZE}

    sd x1,    1*8(sp)
    sd x3,    3*8(sp)
    sd x4,    4*8(sp)
    sd x5,    5*8(sp)
    sd x6,    6*8(sp)
    sd x7,    7*8(sp)
    sd x8,    8*8(sp)
    sd x9,    9*8(sp)
    sd x10,  10*8(sp)
    sd x11,  11*8(sp)
    sd x12,  12*8(sp)
    sd x13,  13*8(sp)
    sd x14,  14*8(sp)
    sd x15,  15*8(sp)
    sd x16,  16*8(sp)
    sd x17,  17*8(sp)
    sd x18,  18*8(sp)
    sd x19,  19*8(sp)
    sd x20,  20*8(sp)
    sd x21,  21*8(sp)
    sd x22,  22*8(sp)
    sd x23,  23*8(sp)
    sd x24,  24*8(sp)
    sd x25,  25*8(sp)
    sd x26,  26*8(sp)
    sd x27,  27*8(sp)
    sd x28,  28*8(sp)
    sd x29,  29*8(sp)
    sd x30,  30*8(sp)
    sd x31,  31*8(sp)

    addi t0, sp, {TF_SIZE}
    sd t0,    2*8(sp)           # Original kernel sp
    csrr t0, sstatus
    sd t0,  256(sp)
    csrr t0, sepc
    sd t0,  264(sp)
    csrr t0, scause
    sd t0,  272(sp)
    csrr t0, stval
    sd t0,  280(sp)

    mv a0, sp
    call s_kernel_trap_handler

    ld t0,  256(sp)
    csrw sstatus, t0
    ld t0,  264(sp)
    csrw sepc, t0

    ld x1,    1*8(sp)
    ld x3,    3*8(sp)
    ld x4,    4*8(sp)
    ld x5,    5*8(sp)
    ld x6,    6*8(sp)
    ld x7,    7*8(sp)
    ld x8,    8*8(sp)
    ld x9,    9*8(sp)
    ld x10,  10*8(sp)
    ld x11,  11*8(sp)
    ld x12,  12*8(sp)
    ld x13,  13*8(sp)
    ld x14,  14*8(sp)
    ld x15,  15*8(sp)
    ld x16,  16*8(sp)
    ld x17,  17*8(sp)
    ld x18,  18*8(sp)
    ld x19,  19*8(sp)
    ld x20,  20*8(sp)
    ld x21,  21*8(sp)
    ld x22,  22*8(sp)
    ld x23,  23*8(sp)
    ld x24,  24*8(sp)
    ld x25,  25*8(sp)
    ld x26,  26*8(sp)
    ld x27,  27*8(sp)
    ld x28,  28*8(sp)
    ld x29,  29*8(sp)
    ld x30,  30*8(sp)
    ld x31,  31*8(sp)

    addi sp, sp, {TF_SIZE}
    sret

    # ---- Path B: Trap from U-mode (sp == &TrapFrame, sscratch == user_sp) ----
.Ltrap_from_user:
    sd x1,    1*8(sp)
    sd x3,    3*8(sp)
    sd x4,    4*8(sp)
    sd x5,    5*8(sp)
    sd x6,    6*8(sp)
    sd x7,    7*8(sp)
    sd x8,    8*8(sp)
    sd x9,    9*8(sp)
    sd x10,  10*8(sp)
    sd x11,  11*8(sp)
    sd x12,  12*8(sp)
    sd x13,  13*8(sp)
    sd x14,  14*8(sp)
    sd x15,  15*8(sp)
    sd x16,  16*8(sp)
    sd x17,  17*8(sp)
    sd x18,  18*8(sp)
    sd x19,  19*8(sp)
    sd x20,  20*8(sp)
    sd x21,  21*8(sp)
    sd x22,  22*8(sp)
    sd x23,  23*8(sp)
    sd x24,  24*8(sp)
    sd x25,  25*8(sp)
    sd x26,  26*8(sp)
    sd x27,  27*8(sp)
    sd x28,  28*8(sp)
    sd x29,  29*8(sp)
    sd x30,  30*8(sp)
    sd x31,  31*8(sp)

    # Atomically fetch user_sp and restore sscratch = 0 (S-mode invariant)
    csrrw t0, sscratch, zero
    sd t0,    2*8(sp)

    csrr t0, sstatus
    sd t0,  256(sp)
    csrr t0, sepc
    sd t0,  264(sp)
    csrr t0, scause
    sd t0,  272(sp)
    csrr t0, stval
    sd t0,  280(sp)

    # Restore S-mode kernel stack & callee-saved registers, return to enter_user_mode caller
    ld sp,  288(sp)
    ld ra,    0(sp)
    ld s0,    8(sp)
    ld s1,   16(sp)
    ld s2,   24(sp)
    ld s3,   32(sp)
    ld s4,   40(sp)
    ld s5,   48(sp)
    ld s6,   56(sp)
    ld s7,   64(sp)
    ld s8,   72(sp)
    ld s9,   80(sp)
    ld s10,  88(sp)
    ld s11,  96(sp)
    addi sp, sp, 112
    ret

# ----------------------------------------------------------------------
# pub extern "C" fn enter_user_mode(tf: &mut TrapFrame)
# a0 = &mut TrapFrame
# ----------------------------------------------------------------------
.globl enter_user_mode
.balign 4
enter_user_mode:
    # Disable S-mode interrupts across sscratch/CSR switch
    csrci sstatus, 2

    # Save kernel callee-saved registers
    addi sp, sp, -112
    sd ra,    0(sp)
    sd s0,    8(sp)
    sd s1,   16(sp)
    sd s2,   24(sp)
    sd s3,   32(sp)
    sd s4,   40(sp)
    sd s5,   48(sp)
    sd s6,   56(sp)
    sd s7,   64(sp)
    sd s8,   72(sp)
    sd s9,   80(sp)
    sd s10,  88(sp)
    sd s11,  96(sp)

    # Record kernel_sp in TrapFrame and point sscratch -> TrapFrame
    sd sp,  288(a0)
    csrw sscratch, a0

    # Program sstatus (SPP=0 U-mode, SPIE=1, SIE=0, SUM=0, FS=0) & sepc
    ld t0,  256(a0)
    csrw sstatus, t0
    ld t0,  264(a0)
    csrw sepc, t0

    # Restore all user GPRs (restore a0 last)
    ld x1,    1*8(a0)
    ld x2,    2*8(a0)
    ld x3,    3*8(a0)
    ld x4,    4*8(a0)
    ld x5,    5*8(a0)
    ld x6,    6*8(a0)
    ld x7,    7*8(a0)
    ld x8,    8*8(a0)
    ld x9,    9*8(a0)
    ld x11,  11*8(a0)
    ld x12,  12*8(a0)
    ld x13,  13*8(a0)
    ld x14,  14*8(a0)
    ld x15,  15*8(a0)
    ld x16,  16*8(a0)
    ld x17,  17*8(a0)
    ld x18,  18*8(a0)
    ld x19,  19*8(a0)
    ld x20,  20*8(a0)
    ld x21,  21*8(a0)
    ld x22,  22*8(a0)
    ld x23,  23*8(a0)
    ld x24,  24*8(a0)
    ld x25,  25*8(a0)
    ld x26,  26*8(a0)
    ld x27,  27*8(a0)
    ld x28,  28*8(a0)
    ld x29,  29*8(a0)
    ld x30,  30*8(a0)
    ld x31,  31*8(a0)
    ld x10,  10*8(a0)
    sret
"#,
    TF_SIZE = const TRAP_FRAME_SIZE,
);
