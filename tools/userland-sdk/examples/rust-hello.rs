//! FFFF-OS Rust `no_std` SDK example.
//!
//! Build: tools/userland-sdk/build-app --lang rust \
//!          --src tools/userland-sdk/examples/rust-hello.rs --name rust-hello

#![no_std]
#![no_main]

extern crate libffff;

use libffff::{cstr_as_str, getpid, gettid, rdtime, uprintln};

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut code = 0i32;
    uprintln!("[sdk-rust] pid={} tid={} argc={}", getpid(), gettid(), argc);
    for i in 0..argc {
        let arg = unsafe { cstr_as_str(*argv.add(i)) };
        uprintln!("[sdk-rust] argv[{}]={}", i, arg);
        if i > 0 {
            let prev = unsafe { cstr_as_str(*argv.add(i - 1)) };
            if prev == "--code" {
                let mut val = 0i32;
                for b in arg.bytes() {
                    if b.is_ascii_digit() {
                        val = val * 10 + (b - b'0') as i32;
                    }
                }
                code = val;
            }
        }
    }
    let t0 = rdtime();
    let mut acc = 1.5f64;
    for i in 0..1000u64 {
        acc = acc * 1.0001 + (i & 1) as f64 * 0.25;
    }
    let t1 = rdtime();
    if t1 < t0 {
        uprintln!("[sdk-rust] FAIL rdtime regressed");
        return 1;
    }
    uprintln!(
        "[sdk-rust] PASS abi={} fp_bits={:#x} rdtime_delta={}",
        libffff::ABI_VERSION,
        acc.to_bits(),
        t1 - t0
    );
    code
}
