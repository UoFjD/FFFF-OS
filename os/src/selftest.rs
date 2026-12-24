//! M0 automated bare-metal & U-mode isolation self-test suite.

use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::ptr;

use crate::arch::{
    self,
    trap::{self, TrapFrame},
    EXC_ILLEGAL_INSN, EXC_LOAD_PAGE_FAULT, EXC_STORE_PAGE_FAULT, EXC_USER_ECALL,
    SCAUSE_INTERRUPT_BIT, SIE_SEIE, SIE_STIE, SSTATUS_SIE, SSTATUS_SPIE, SSTATUS_SPP,
};
use crate::bootinfo::{BootInfo, FLAG_PMP_SUPPORTED};
use crate::bsp::{self, PAGE_SIZE};
use crate::drivers::plic;
use crate::kprintln;
use crate::mm::sv39::{KernelAddressSpace, PTE_R, PTE_U, PTE_W, PTE_X};

/// Canonical lower-half virtual addresses for the embedded M0 U-mode self-test.
const USER_CODE_VA: u64 = 0x0000_0000_0040_0000;
const USER_DATA_VA: u64 = 0x0000_0000_0041_0000;
const USER_UNMAPPED_VA: u64 = 0x0000_0000_0042_0000;
const USER_STACK_TOP: u64 = USER_DATA_VA + PAGE_SIZE as u64 - 16;

#[repr(C, align(4096))]
struct AlignedPage([u8; PAGE_SIZE]);

struct PageCell(UnsafeCell<AlignedPage>);
unsafe impl Sync for PageCell {}

static USER_CODE_PAGE: PageCell = PageCell(UnsafeCell::new(AlignedPage([0; PAGE_SIZE])));
static USER_DATA_PAGE: PageCell = PageCell(UnsafeCell::new(AlignedPage([0; PAGE_SIZE])));

// Embedded minimal U-mode test routines placed in `.user_selftest` and copied to USER_CODE_VA.
// Each entry point is at a known symbol offset relative to `_user_selftest_base`.
global_asm!(
    r#"
.section .user_selftest, "a"
.balign 4096
.globl _user_selftest_base
_user_selftest_base:

# Entry 0: test U-mode `rdtime` monotonicity + U-mode `ecall` (a7 = 0x100)
.globl _user_entry_rdtime_ecall
.balign 4
_user_entry_rdtime_ecall:
    rdtime s0
    li t0, 4096
1:
    addi t0, t0, -1
    bnez t0, 1b
    rdtime s1
    mv a0, s0
    mv a1, s1
    li a7, 0x100
    ecall
    j .

# Entry 1: test U-mode load page fault (reads unmapped VA passed in a0)
.globl _user_entry_lpf
.balign 4
_user_entry_lpf:
    ld t0, 0(a0)
    li a7, 0xBAD1
    ecall
    j .

# Entry 2: test U-mode store page fault (writes RO code VA passed in a0)
.globl _user_entry_spf
.balign 4
_user_entry_spf:
    sd zero, 0(a0)
    li a7, 0xBAD2
    ecall
    j .

# Entry 3: test U-mode illegal instruction (M->S synthetic trap injection, scause = 2)
.globl _user_entry_illegal_insn
.balign 4
_user_entry_illegal_insn:
    .word 0x00000000        # Permanent architectural illegal instruction (unimp)
    li a7, 0xBAD3
    ecall
    j .

# Entry 4: test U-mode misaligned AMO emulation in M-mode.
# Under RISC-V A-extension spec, misaligned AMO raises Store/AMO Address Misaligned
# (cause 6) on both QEMU virt and NaxRiscv; the M-mode emulator must execute it.
.globl _user_entry_misaligned_amo
.balign 4
_user_entry_misaligned_amo:
    li t1, 1
    amoadd.d t0, t1, (a0)
    mv a0, t0
    li a7, 0x103
.globl _user_entry_misaligned_amo_ecall
_user_entry_misaligned_amo_ecall:
    ecall
    j .

# Entry 5: post-fault recovery verification U-mode ecall (a7 = 0x101, returns a0 ^ 0x5A5A)
.globl _user_entry_recovery
.balign 4
_user_entry_recovery:
    li t0, 0x5A5A
    xor a0, a0, t0
    li a7, 0x101
    ecall
    j .
"#
);

extern "C" {
    static _user_selftest_base: u8;
    static _user_selftest_end: u8;
    static _user_entry_rdtime_ecall: u8;
    static _user_entry_lpf: u8;
    static _user_entry_spf: u8;
    static _user_entry_illegal_insn: u8;
    static _user_entry_misaligned_amo: u8;
    static _user_entry_misaligned_amo_ecall: u8;
    static _user_entry_recovery: u8;
}

fn user_entry_va(sym: *const u8) -> u64 {
    let base = (&raw const _user_selftest_base) as usize;
    let off = (sym as usize)
        .checked_sub(base)
        .expect("bad user entry symbol");
    USER_CODE_VA + off as u64
}

/// Run a U-mode snippet until it triggers a synchronous exception.
/// Any S-mode timer/external interrupts arriving while in U-mode are serviced transparently.
fn run_user_until_exception(entry_va: u64, arg0: usize) -> TrapFrame {
    let mut tf = TrapFrame::zeroed();
    tf.sepc = entry_va as usize;
    tf.regs[2] = USER_STACK_TOP as usize; // sp
    tf.regs[10] = arg0; // a0
                        // SPP = 0 (U-mode), SPIE = 1 (enable S-interrupts upon sret), SIE = 0, FS = 0, SUM = 0
    tf.sstatus = SSTATUS_SPIE;

    loop {
        unsafe {
            trap::enter_user_mode(&mut tf);
        }
        if (tf.scause & SCAUSE_INTERRUPT_BIT) != 0 {
            let code = tf.scause & !SCAUSE_INTERRUPT_BIT;
            assert!(
                trap::handle_s_interrupt(code),
                "unexpected U-mode interrupt cause={:#x}",
                tf.scause
            );
            // Resume U-mode cleanly with SPP=0, SPIE=1
            tf.sstatus = (tf.sstatus & !(SSTATUS_SPP | SSTATUS_SIE)) | SSTATUS_SPIE;
            continue;
        }
        return tf;
    }
}

pub fn run_m0_suite(info: &BootInfo, space: &mut KernelAddressSpace) -> bool {
    let pmp_str = if (info.flags & FLAG_PMP_SUPPORTED) != 0 {
        "enabled"
    } else {
        "skipped"
    };
    kprintln!(
        "[M0] bootinfo: platform={} ram={:#x}+{:#x} mtime_hz={} uart_irq={} pmp={}",
        info.platform_name(),
        info.ram_base,
        info.ram_size,
        info.mtime_hz,
        info.uart_irq,
        pmp_str
    );

    // Verify Direct-mode stvec and scounteren = 0x7
    let stvec = arch::read_stvec();
    let scounteren = arch::read_scounteren();
    if (stvec & 0x3) != 0 || (scounteren & 0x7) != 0x7 {
        kprintln!(
            "[M0] FAIL: bad CSR state stvec={:#x} scounteren={:#x}",
            stvec,
            scounteren
        );
        return false;
    }

    // Populate U-mode test code page + data page and map them in Sv39
    let src_base = (&raw const _user_selftest_base) as *const u8;
    let src_len = ((&raw const _user_selftest_end) as usize) - (src_base as usize);
    assert!(src_len <= PAGE_SIZE, "user selftest exceeds 1 page");
    unsafe {
        let code_dst = (*USER_CODE_PAGE.0.get()).0.as_mut_ptr();
        ptr::write_bytes(code_dst, 0, PAGE_SIZE);
        ptr::copy_nonoverlapping(src_base, code_dst, src_len);
        let data_dst = (*USER_DATA_PAGE.0.get()).0.as_mut_ptr();
        ptr::write_bytes(data_dst, 0, PAGE_SIZE);
    }

    let user_code_pa = bsp::kernel_va_to_pa(USER_CODE_PAGE.0.get() as usize);
    let user_data_pa = bsp::kernel_va_to_pa(USER_DATA_PAGE.0.get() as usize);
    space.map_4k(USER_CODE_VA, user_code_pa, PTE_R | PTE_X | PTE_U);
    space.map_4k(USER_DATA_VA, user_data_pa, PTE_R | PTE_W | PTE_U);

    // Audit all leaf PTEs for NaxRiscv software A/D invariant BEFORE activating
    let (leaf_count, ad_violations) = space.audit_ad_bits();
    if ad_violations != 0 || leaf_count == 0 {
        kprintln!(
            "[M0] FAIL: sv39 A/D audit failed leaves={} violations={}",
            leaf_count,
            ad_violations
        );
        return false;
    }

    // Activate fine-grained Sv39 root table (dropping bootstrap identity mapping) + fence.i
    space.activate();
    arch::fence_i();
    kprintln!(
        "[M0] sv39: ok satp={:#x} leaves={} ad_violations=0 high_half={:#x} phys_map={:#x}",
        arch::read_satp(),
        leaf_count,
        bsp::KERNEL_VA_BASE,
        bsp::PHYS_MAP_BASE
    );

    // 0. Exercise M-mode S-ecall `a7 = 1` (console_putchar)
    for &b in b"[M0] mcall_putchar: ok\r\n" {
        arch::mcall_console_putchar(b);
    }

    // 1. PLIC initialization check
    plic::init(info.plic_base, info.uart_irq);
    let prio_ok = plic::get_priority(info.uart_irq) == 1;
    let thresh_ok = plic::get_threshold() == 0;
    let en_ok = plic::is_enabled(info.uart_irq);
    if !(prio_ok && thresh_ok && en_ok) {
        kprintln!(
            "[M0] FAIL: plic readback mismatch prio={} thresh={} enabled={}",
            plic::get_priority(info.uart_irq),
            plic::get_threshold(),
            en_ok
        );
        return false;
    }
    arch::set_sie_bits(SIE_SEIE | SIE_STIE);
    kprintln!(
        "[M0] plic: ok uart_irq={} prio=1 threshold=0",
        info.uart_irq
    );

    // 2. CLINT continuous timer interrupts (M->S MTIP -> STIP loop)
    let period_ticks = (info.mtime_hz / 500).max(1000); // ~2 ms
    const TARGET_TICKS: u64 = 5;
    trap::start_periodic_timer(period_ticks);
    arch::set_sstatus_bits(SSTATUS_SIE);
    while trap::timer_ticks() < TARGET_TICKS {
        arch::wfi();
    }
    arch::clear_sstatus_bits(SSTATUS_SIE);
    let ticks_seen = trap::timer_ticks();
    let mono_errs = trap::timer_monotonic_errors();
    if ticks_seen < TARGET_TICKS || mono_errs != 0 {
        kprintln!(
            "[M0] FAIL: timer ticks={} mono_errs={}",
            ticks_seen,
            mono_errs
        );
        return false;
    }
    kprintln!(
        "[M0] timer: ok ticks={} period_ticks={} mono_errs=0",
        ticks_seen,
        period_ticks
    );

    // 3. U-mode rdtime monotonicity + U-mode ecall (hardware delegated cause 8)
    let tf = run_user_until_exception(user_entry_va(&raw const _user_entry_rdtime_ecall), 0);
    let t0 = tf.regs[10] as u64;
    let t1 = tf.regs[11] as u64;
    let a7 = tf.regs[17];
    let from_u = (tf.sstatus & SSTATUS_SPP) == 0;
    if tf.scause != EXC_USER_ECALL || !from_u || a7 != 0x100 || t1 <= t0 {
        kprintln!(
            "[M0] FAIL: umode_rdtime_ecall scause={:#x} spp={} a7={:#x} t0={} t1={}",
            tf.scause,
            (tf.sstatus & SSTATUS_SPP) != 0,
            a7,
            t0,
            t1
        );
        return false;
    }
    kprintln!(
        "[M0] umode_rdtime_ecall: ok scause=8 t0={} t1={} delta={}",
        t0,
        t1,
        t1 - t0
    );

    // 4. U-mode controlled Page Faults: Load Page Fault (cause 13) + Store Page Fault (cause 15)
    let tf_lpf = run_user_until_exception(
        user_entry_va(&raw const _user_entry_lpf),
        USER_UNMAPPED_VA as usize,
    );
    if tf_lpf.scause != EXC_LOAD_PAGE_FAULT
        || (tf_lpf.sstatus & SSTATUS_SPP) != 0
        || tf_lpf.stval != USER_UNMAPPED_VA as usize
    {
        kprintln!(
            "[M0] FAIL: umode_lpf scause={:#x} stval={:#x} sepc={:#x}",
            tf_lpf.scause,
            tf_lpf.stval,
            tf_lpf.sepc
        );
        return false;
    }

    let tf_spf = run_user_until_exception(
        user_entry_va(&raw const _user_entry_spf),
        USER_CODE_VA as usize,
    );
    if tf_spf.scause != EXC_STORE_PAGE_FAULT
        || (tf_spf.sstatus & SSTATUS_SPP) != 0
        || tf_spf.stval != USER_CODE_VA as usize
    {
        kprintln!(
            "[M0] FAIL: umode_spf scause={:#x} stval={:#x} sepc={:#x}",
            tf_spf.scause,
            tf_spf.stval,
            tf_spf.sepc
        );
        return false;
    }
    kprintln!(
        "[M0] umode_page_fault: ok lpf_stval={:#x} spf_stval={:#x}",
        tf_lpf.stval,
        tf_spf.stval
    );

    // 5. U-mode controlled Illegal Instruction (M->S synthetic trap injection, cause 2)
    let inject_before_ill = arch::m_inject_count();
    let expected_ill_pc = user_entry_va(&raw const _user_entry_illegal_insn) as usize;
    let tf_ill = run_user_until_exception(expected_ill_pc as u64, 0);
    let inject_after_ill = arch::m_inject_count();
    if tf_ill.scause != EXC_ILLEGAL_INSN
        || (tf_ill.sstatus & SSTATUS_SPP) != 0
        || tf_ill.sepc != expected_ill_pc
        || inject_after_ill != inject_before_ill + 1
    {
        kprintln!(
            "[M0] FAIL: umode_illegal_insn scause={:#x} sepc={:#x} expected={:#x} m_inject={}->{}",
            tf_ill.scause,
            tf_ill.sepc,
            expected_ill_pc,
            inject_before_ill,
            inject_after_ill
        );
        return false;
    }
    kprintln!(
        "[M0] umode_illegal_insn: ok scause=2 sepc={:#x} m_inject={}",
        tf_ill.sepc,
        inject_after_ill
    );

    // 6. U-mode misaligned AMO must be emulated in M-mode (QEMU traps misaligned AMO).
    let inject_before_mis = arch::m_inject_count();
    let expected_mis_pc = user_entry_va(&raw const _user_entry_misaligned_amo) as usize;
    let expected_mis_ecall = user_entry_va(&raw const _user_entry_misaligned_amo_ecall) as usize;
    let unaligned_va = (USER_DATA_VA + 1) as usize;
    let old_value = 0x1122_3344_5566_7788u64;
    unsafe {
        let data = &mut (*USER_DATA_PAGE.0.get()).0;
        data[1..9].copy_from_slice(&old_value.to_le_bytes());
    }
    let tf_mis = run_user_until_exception(expected_mis_pc as u64, unaligned_va);
    let inject_after_mis = arch::m_inject_count();
    let new_value = unsafe {
        let data = &(*USER_DATA_PAGE.0.get()).0;
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&data[1..9]);
        u64::from_le_bytes(buf)
    };
    if tf_mis.scause != EXC_USER_ECALL
        || (tf_mis.sstatus & SSTATUS_SPP) != 0
        || tf_mis.sepc != expected_mis_ecall
        || tf_mis.regs[17] != 0x103
        || tf_mis.regs[10] != old_value as usize
        || new_value != old_value.wrapping_add(1)
        || inject_after_mis != inject_before_mis
    {
        kprintln!(
            "[M0] FAIL: umode_misaligned scause={:#x} sepc={:#x} a7={:#x} old={:#x} new={:#x} m_inject={}->{}",
            tf_mis.scause,
            tf_mis.sepc,
            tf_mis.regs[17],
            tf_mis.regs[10],
            new_value,
            inject_before_mis,
            inject_after_mis
        );
        return false;
    }
    kprintln!(
        "[M0] umode_misaligned: ok emulated old={:#x} new={:#x} m_inject={}",
        old_value,
        new_value,
        inject_after_mis
    );

    // 7. Post-fault kernel & U-mode recovery check
    let tf_rec = run_user_until_exception(user_entry_va(&raw const _user_entry_recovery), 0x1234);
    if tf_rec.scause != EXC_USER_ECALL
        || tf_rec.regs[17] != 0x101
        || tf_rec.regs[10] != (0x1234 ^ 0x5A5A)
    {
        kprintln!(
            "[M0] FAIL: recovery scause={:#x} a7={:#x} a0={:#x}",
            tf_rec.scause,
            tf_rec.regs[17],
            tf_rec.regs[10]
        );
        return false;
    }
    trap::stop_periodic_timer();
    kprintln!(
        "[M0] recovery: ok result={:#x} total_ticks={} total_m_inject={}",
        tf_rec.regs[10],
        trap::timer_ticks(),
        arch::m_inject_count()
    );
    kprintln!("[M0] ALL_PASS");
    true
}
