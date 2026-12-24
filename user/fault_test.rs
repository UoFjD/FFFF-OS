//! User ELF #4 (`fault_test`): deliberately triggers controlled U-mode faults or background spin
//! to prove kernel/shell isolation (guard page, LPF, SPF, M->S illegal insn, M->S misaligned AMO, `stop`).

#![no_std]
#![no_main]

extern crate libffff;

use core::arch::asm;

use libffff::{cstr_as_str, uprintln, yield_now};

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 2 {
        uprintln!("[fault_test] usage: fault_test <lpf|spf|guard|illegal|misaligned|spin>");
        return 2;
    }
    let mode = unsafe { cstr_as_str(*argv.add(1)) };
    uprintln!("[fault_test] triggering mode={}", mode);

    match mode {
        "lpf" => {
            let bad = 0x0000_0000_0080_0000usize as *const u64;
            let _ = unsafe { core::ptr::read_volatile(bad) };
        }
        "spf" => {
            let ro_code = user_main as *const () as usize as *mut u64;
            unsafe { core::ptr::write_volatile(ro_code, 0) };
        }
        "guard" => {
            let sp: usize;
            unsafe {
                asm!("mv {}, sp", out(reg) sp, options(nomem, nostack));
            }
            // Stack slot is 16 MiB aligned; bottom 4 KiB page is the unmapped guard page.
            let guard_va = sp & !(16 * 1024 * 1024 - 1);
            unsafe {
                core::ptr::write_volatile(guard_va as *mut u64, 0xDEAD);
            }
        }
        "illegal" => unsafe {
            asm!(".word 0x00000000", options(nomem, nostack));
        },
        "misaligned" => {
            let mut slot = [0u64; 2];
            let base = slot.as_mut_ptr() as *mut u8;
            let old = 0x1122_3344_5566_7788u64;
            let unaligned = (base as usize) + 1;
            unsafe {
                let mut i = 0;
                while i < 8 {
                    core::ptr::write_volatile(base.add(1 + i), (old >> (i * 8)) as u8);
                    i += 1;
                }
                asm!(
                    "li t1, 1",
                    "amoadd.d t0, t1, ({addr})",
                    addr = in(reg) unaligned,
                    out("t0") _,
                    out("t1") _,
                    options(nostack)
                );
                let mut new = 0u64;
                let mut j = 0;
                while j < 8 {
                    new |= (core::ptr::read_volatile(base.add(1 + j)) as u64) << (j * 8);
                    j += 1;
                }
                let got = {
                    let v: u64;
                    asm!("mv {}, t0", out(reg) v, options(nostack));
                    v
                };
                if got != old || new != old.wrapping_add(1) {
                    uprintln!(
                        "[fault_test] misaligned emulation FAIL got={:#x} new={:#x}",
                        got,
                        new
                    );
                    return 1;
                }
                uprintln!(
                    "[fault_test] misaligned emulation ok old={:#x} new={:#x}",
                    got,
                    new
                );
            }
            return 0;
        }
        "spin" => loop {
            yield_now();
        },
        other => {
            uprintln!("[fault_test] unknown mode={}", other);
            return 3;
        }
    }
    // Should never reach here for faulting modes!
    uprintln!("[fault_test] ERROR: fault did not trap!");
    99
}
