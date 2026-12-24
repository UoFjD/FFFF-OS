//! S-mode kernel context switch (`switch_context`) for cooperative/safe-point task switching.
//! Pure integer callee-saved registers (`ra`, `sp`, `s0..s11`) — zero FP instructions.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use core::arch::global_asm;
use core::mem::{offset_of, size_of};

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct TaskContext {
    pub ra: usize,
    pub sp: usize,
    pub s: [usize; 12], // s0..s11
}

const _: () = {
    assert!(offset_of!(TaskContext, ra) == 0);
    assert!(offset_of!(TaskContext, sp) == 8);
    assert!(offset_of!(TaskContext, s) == 16);
    assert!(size_of::<TaskContext>() == 112);
};

impl TaskContext {
    pub const fn zeroed() -> Self {
        Self {
            ra: 0,
            sp: 0,
            s: [0; 12],
        }
    }
}

extern "C" {
    /// Save current S-mode callee-saved state into `old` and restore from `new`.
    /// Must be called with `sstatus.SIE == 0`.
    pub fn switch_context(old: *mut TaskContext, new: *const TaskContext);
}

global_asm!(
    r#"
.section .text, "ax"

.globl switch_context
.type switch_context, @function
.balign 4
switch_context:
    sd ra,    0(a0)
    sd sp,    8(a0)
    sd s0,   16(a0)
    sd s1,   24(a0)
    sd s2,   32(a0)
    sd s3,   40(a0)
    sd s4,   48(a0)
    sd s5,   56(a0)
    sd s6,   64(a0)
    sd s7,   72(a0)
    sd s8,   80(a0)
    sd s9,   88(a0)
    sd s10,  96(a0)
    sd s11, 104(a0)

    ld ra,    0(a1)
    ld sp,    8(a1)
    ld s0,   16(a1)
    ld s1,   24(a1)
    ld s2,   32(a1)
    ld s3,   40(a1)
    ld s4,   48(a1)
    ld s5,   56(a1)
    ld s6,   64(a1)
    ld s7,   72(a1)
    ld s8,   80(a1)
    ld s9,   88(a1)
    ld s10,  96(a1)
    ld s11, 104(a1)
    ret
.size switch_context, .-switch_context

# Bootstrap trampoline for newly spawned tasks:
# TaskContext.s[0] = Rust entry fn(usize) -> !
# TaskContext.s[1] = argument (tid or opaque usize)
.globl task_bootstrap_trampoline
.type task_bootstrap_trampoline, @function
.balign 4
task_bootstrap_trampoline:
    mv a0, s1
    jr s0
.size task_bootstrap_trampoline, .-task_bootstrap_trampoline
"#
);

extern "C" {
    pub fn task_bootstrap_trampoline();
}
