//! User ELF #2 (`fp_race`): 4-thread bit-exact FP (`f0..f31` + `fcsr.frm` + `fcsr.fflags`)
//! isolation stress test under 4 ms preemptive round-robin scheduling.

#![no_std]
#![no_main]

extern crate libffff;

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use libffff::{clock_info, thread_create, thread_exit, thread_join, uprintln};

const NUM_WORKERS: usize = 3; // + main thread = 4 concurrent FP threads
const RUN_DURATION_NS: u64 = 48_000_000; // 48 ms (~12 preemptive 4 ms slices!)

static START_NS: AtomicU64 = AtomicU64::new(0);
static TOTAL_ITERS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static MISMATCHES: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Distinct `fcsr` values per thread:
/// - Thread 0: frm = 0 (RNE), fflags = 0x01 (NX)
/// - Thread 1: frm = 1 (RTZ), fflags = 0x05 (OF | NX)
/// - Thread 2: frm = 2 (RDN), fflags = 0x09 (DZ | NX)
/// - Thread 3: frm = 3 (RUP), fflags = 0x13 (NV | UF | NX)
const THREAD_FCSR: [u32; 4] = [
    (0 << 5) | 0x01,
    (1 << 5) | 0x05,
    (2 << 5) | 0x09,
    (3 << 5) | 0x13,
];

#[inline(always)]
fn expected_freg_bits(tid_idx: usize, reg: usize) -> u64 {
    // Mix normal doubles, negative numbers, subnormal-like patterns, and quiet NaN payloads
    // unique to each (tid_idx, reg) pair.
    let base = 0x3FF0_0000_0000_0000u64 ^ ((tid_idx as u64 + 1) << 56);
    let mix = ((tid_idx as u64 + 1) * 0x0101_0101_0101_0101u64)
        ^ ((reg as u64 + 1) * 0x0013_579B_DF02_468Au64);
    base ^ mix
}

/// Load all 32 FP registers + fcsr from `pats`, spin for a short burst without yielding
/// (forcing hardware 4 ms timer preemption to hit right in the middle of live FP registers!),
/// then read back all 32 FP registers + fcsr into `out` and check bit-for-bit equality.
#[inline(never)]
fn fp_stress_round(pats: &[u64; 32], expected_fcsr: u32, spin_count: u64) -> (u32, u64) {
    let mut out = [0u64; 32];
    let mut saved_fs = [0u64; 12];
    let got_fcsr: u32;
    unsafe {
        asm!(
            // Preserve callee-saved FP registers fs0..fs11 per lp64d ABI
            "fsd fs0,   0*8({sfs})",
            "fsd fs1,   1*8({sfs})",
            "fsd fs2,   2*8({sfs})",
            "fsd fs3,   3*8({sfs})",
            "fsd fs4,   4*8({sfs})",
            "fsd fs5,   5*8({sfs})",
            "fsd fs6,   6*8({sfs})",
            "fsd fs7,   7*8({sfs})",
            "fsd fs8,   8*8({sfs})",
            "fsd fs9,   9*8({sfs})",
            "fsd fs10, 10*8({sfs})",
            "fsd fs11, 11*8({sfs})",
            // Set thread's fcsr (frm + fflags)
            "csrw fcsr, {fcsr_in}",
            // Load all 32 f0..f31 registers from pats
            "fld f0,    0*8({pats})",
            "fld f1,    1*8({pats})",
            "fld f2,    2*8({pats})",
            "fld f3,    3*8({pats})",
            "fld f4,    4*8({pats})",
            "fld f5,    5*8({pats})",
            "fld f6,    6*8({pats})",
            "fld f7,    7*8({pats})",
            "fld f8,    8*8({pats})",
            "fld f9,    9*8({pats})",
            "fld f10,  10*8({pats})",
            "fld f11,  11*8({pats})",
            "fld f12,  12*8({pats})",
            "fld f13,  13*8({pats})",
            "fld f14,  14*8({pats})",
            "fld f15,  15*8({pats})",
            "fld f16,  16*8({pats})",
            "fld f17,  17*8({pats})",
            "fld f18,  18*8({pats})",
            "fld f19,  19*8({pats})",
            "fld f20,  20*8({pats})",
            "fld f21,  21*8({pats})",
            "fld f22,  22*8({pats})",
            "fld f23,  23*8({pats})",
            "fld f24,  24*8({pats})",
            "fld f25,  25*8({pats})",
            "fld f26,  26*8({pats})",
            "fld f27,  27*8({pats})",
            "fld f28,  28*8({pats})",
            "fld f29,  29*8({pats})",
            "fld f30,  30*8({pats})",
            "fld f31,  31*8({pats})",
            // Pure integer spin while all 32 FP regs & fcsr remain live across timer IRQs
            "mv t0, {spin}",
            "1:",
            "addi t0, t0, -1",
            "bnez t0, 1b",
            // Capture fcsr and all 32 FP registers back
            "csrr {fcsr_out}, fcsr",
            "fsd f0,    0*8({out})",
            "fsd f1,    1*8({out})",
            "fsd f2,    2*8({out})",
            "fsd f3,    3*8({out})",
            "fsd f4,    4*8({out})",
            "fsd f5,    5*8({out})",
            "fsd f6,    6*8({out})",
            "fsd f7,    7*8({out})",
            "fsd f8,    8*8({out})",
            "fsd f9,    9*8({out})",
            "fsd f10,  10*8({out})",
            "fsd f11,  11*8({out})",
            "fsd f12,  12*8({out})",
            "fsd f13,  13*8({out})",
            "fsd f14,  14*8({out})",
            "fsd f15,  15*8({out})",
            "fsd f16,  16*8({out})",
            "fsd f17,  17*8({out})",
            "fsd f18,  18*8({out})",
            "fsd f19,  19*8({out})",
            "fsd f20,  20*8({out})",
            "fsd f21,  21*8({out})",
            "fsd f22,  22*8({out})",
            "fsd f23,  23*8({out})",
            "fsd f24,  24*8({out})",
            "fsd f25,  25*8({out})",
            "fsd f26,  26*8({out})",
            "fsd f27,  27*8({out})",
            "fsd f28,  28*8({out})",
            "fsd f29,  29*8({out})",
            "fsd f30,  30*8({out})",
            "fsd f31,  31*8({out})",
            // Restore callee-saved FP registers fs0..fs11
            "fld fs0,   0*8({sfs})",
            "fld fs1,   1*8({sfs})",
            "fld fs2,   2*8({sfs})",
            "fld fs3,   3*8({sfs})",
            "fld fs4,   4*8({sfs})",
            "fld fs5,   5*8({sfs})",
            "fld fs6,   6*8({sfs})",
            "fld fs7,   7*8({sfs})",
            "fld fs8,   8*8({sfs})",
            "fld fs9,   9*8({sfs})",
            "fld fs10, 10*8({sfs})",
            "fld fs11, 11*8({sfs})",
            pats = in(reg) pats.as_ptr(),
            out = in(reg) out.as_mut_ptr(),
            sfs = in(reg) saved_fs.as_mut_ptr(),
            fcsr_in = in(reg) expected_fcsr as usize,
            fcsr_out = out(reg) got_fcsr,
            spin = in(reg) spin_count,
            out("t0") _,
            out("ft0") _, out("ft1") _, out("ft2") _, out("ft3") _,
            out("ft4") _, out("ft5") _, out("ft6") _, out("ft7") _,
            out("ft8") _, out("ft9") _, out("ft10") _, out("ft11") _,
            out("fa0") _, out("fa1") _, out("fa2") _, out("fa3") _,
            out("fa4") _, out("fa5") _, out("fa6") _, out("fa7") _,
            options(nostack)
        );
    }

    let mut bad = 0u64;
    if (got_fcsr & 0xFF) != expected_fcsr {
        bad += 1;
    }
    for i in 0..32 {
        if out[i] != pats[i] {
            bad += 1;
        }
    }
    (got_fcsr & 0xFF, bad)
}

/// Also verify that dynamic rounding mode (`frm`) actually takes effect on hardware FP instructions:
/// computing `1.0 + 1e-17` with dynamic rounding (`dyn`) yields `> 1.0` ONLY under RUP (frm=3)
/// and `== 1.0` under RNE (0), RTZ (1), RDN (2).
#[inline(never)]
fn check_dynamic_rounding(frm_idx: usize) -> bool {
    let a = 1.0_f64.to_bits();
    let b = 1.0e-17_f64.to_bits();
    let res_bits: u64;
    unsafe {
        asm!(
            "csrw frm, {frm}",
            "fmv.d.x fa0, {a}",
            "fmv.d.x fa1, {b}",
            "fadd.d fa0, fa0, fa1, dyn",
            "fmv.x.d {res}, fa0",
            frm = in(reg) frm_idx,
            a = in(reg) a,
            b = in(reg) b,
            res = out(reg) res_bits,
            out("fa0") _,
            out("fa1") _,
            options(nostack)
        );
    }
    if frm_idx == 3 {
        // RUP rounds 1.0 + 1e-17 up to next representable f64 (0x3ff0_0000_0000_0001)
        res_bits == 0x3FF0_0000_0000_0001
    } else {
        // RNE / RTZ / RDN round 1.0 + 1e-17 down to exact 1.0 (0x3ff0_0000_0000_0000)
        res_bits == 0x3FF0_0000_0000_0000
    }
}

fn run_thread_stress(idx: usize) -> i32 {
    let mut pats = [0u64; 32];
    for r in 0..32 {
        pats[r] = expected_freg_bits(idx, r);
    }
    let fcsr = THREAD_FCSR[idx];
    let deadline = START_NS.load(Ordering::Acquire) + RUN_DURATION_NS;

    let mut iters = 0u64;
    let mut bad = 0u64;
    while clock_info().monotonic_ns < deadline {
        let (_, errs) = fp_stress_round(&pats, fcsr, 4000);
        bad += errs;
        if !check_dynamic_rounding(idx) {
            bad += 1;
        }
        iters += 1;
    }
    TOTAL_ITERS[idx].store(iters, Ordering::Release);
    MISMATCHES[idx].store(bad, Ordering::Release);
    if bad == 0 {
        0
    } else {
        1
    }
}

extern "C" fn worker_entry(idx: usize) -> ! {
    let rc = run_thread_stress(idx);
    thread_exit(rc)
}

#[no_mangle]
fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let t0 = clock_info().monotonic_ns;
    START_NS.store(t0, Ordering::Release);

    let mut tids = [0u64; NUM_WORKERS];
    for i in 0..NUM_WORKERS {
        let tid = thread_create(worker_entry, i + 1);
        if tid < 0 {
            uprintln!("[fp_race] FAIL thread_create({}) err={}", i + 1, tid);
            return 1;
        }
        tids[i] = tid as u64;
    }

    // Main thread participates as thread index 0.
    let rc0 = run_thread_stress(0);

    let mut join_fail = false;
    for i in 0..NUM_WORKERS {
        let mut code = -1i32;
        let jr = thread_join(tids[i], &mut code);
        if jr != 0 || code != 0 {
            uprintln!(
                "[fp_race] FAIL join tid={} jr={} code={}",
                tids[i],
                jr,
                code
            );
            join_fail = true;
        }
    }

    let elapsed_ms = (clock_info().monotonic_ns.saturating_sub(t0)) / 1_000_000;
    let mut sum_iters = 0u64;
    let mut sum_bad = 0u64;
    for i in 0..4 {
        sum_iters += TOTAL_ITERS[i].load(Ordering::Acquire);
        sum_bad += MISMATCHES[i].load(Ordering::Acquire);
    }

    if rc0 != 0 || join_fail || sum_bad != 0 || sum_iters < 4 {
        uprintln!(
            "[fp_race] FAIL iters={} elapsed_ms={} mismatches={}",
            sum_iters,
            elapsed_ms,
            sum_bad
        );
        return 1;
    }

    uprintln!(
        "[fp_race] PASS threads=4 iters={} elapsed_ms={} mismatches=0",
        sum_iters,
        elapsed_ms
    );
    0
}
