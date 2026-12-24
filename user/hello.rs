//! User ELF #1 (`hello`): verifies argv passing, stdout write, rdtime, RV64GC FP + B + Zicond, and exit code.

#![no_std]
#![no_main]

extern crate libffff;

use libffff::{cstr_as_str, getpid, gettid, rdtime, uprintln};

#[inline(never)]
fn compute_gc_zicond(x: f64, y: f64, mask: u64) -> (f64, u64) {
    let pop = mask.count_ones() as u64; // Zbb cpop
    let sel = if (mask & 1) != 0 { pop + 100 } else { 0 }; // Zicond czero
    let f = (x * y) + (sel as f64) * 0.25; // RV64FD
    (f, sel)
}

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let pid = getpid();
    let tid = gettid();
    uprintln!("[hello] pid={} tid={} argc={}", pid, tid, argc);

    let mut custom_code: Option<i32> = None;
    for i in 0..argc {
        let arg = unsafe { cstr_as_str(*argv.add(i)) };
        uprintln!("[hello] argv[{}]={}", i, arg);
        if i > 0 {
            let prev = unsafe { cstr_as_str(*argv.add(i - 1)) };
            if prev == "--code" {
                let mut val = 0i32;
                for b in arg.bytes() {
                    if b.is_ascii_digit() {
                        val = val * 10 + (b - b'0') as i32;
                    }
                }
                custom_code = Some(val);
            }
        }
    }

    let t0 = rdtime();
    let mut acc = 1.5_f64;
    let mut sel_sum = 0u64;
    for i in 0..2000u64 {
        let (f, s) = compute_gc_zicond(acc, 1.0001, i | 1);
        acc = f * 0.5 + 1.0;
        sel_sum = sel_sum.wrapping_add(s);
    }
    let t1 = rdtime();
    if t1 <= t0 {
        uprintln!("[hello] FAIL rdtime did not advance t0={} t1={}", t0, t1);
        return 1;
    }

    uprintln!(
        "[hello] PASS fp_bits={:#x} sel_sum={} rdtime_delta={}",
        acc.to_bits(),
        sel_sum,
        t1 - t0
    );
    custom_code.unwrap_or(0)
}
