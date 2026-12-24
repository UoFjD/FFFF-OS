//! Isolated user-mode FP context save/restore (`f0..f31` + `fcsr`).
//!
//! The kernel itself is compiled with `--target riscv64imac-unknown-none-elf` so Rust never emits
//! any hardware FP instructions. The ONLY FP instructions permitted in the M1 kernel binary reside
//! strictly inside the two explicit assembly symbols `fp_ctx_save` and `fp_ctx_restore` below,
//! using `.option push; .option arch, +f, +d; ... .option pop` so `.riscv.attributes` remains pure
//! soft-float RV64IMAC and S-mode executes with `sstatus.FS = Off` everywhere else.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use core::arch::global_asm;
use core::mem::{offset_of, size_of};

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct FpContext {
    pub f: [u64; 32], // offset 0..256 (f0..f31)
    pub fcsr: u32,    // offset 256 (frm[7:5] | fflags[4:0])
    pub _pad: [u32; 3],
}

const _: () = {
    assert!(offset_of!(FpContext, f) == 0);
    assert!(offset_of!(FpContext, fcsr) == 256);
    assert!(size_of::<FpContext>() == 272);
};

impl FpContext {
    pub const fn zeroed() -> Self {
        Self {
            f: [0; 32],
            fcsr: 0,
            _pad: [0; 3],
        }
    }
}

extern "C" {
    /// Save `f0..f31` and `fcsr` into `ctx` and leave `sstatus.FS = Off`.
    pub fn fp_ctx_save(ctx: *mut FpContext);

    /// Restore `fcsr` and `f0..f31` from `ctx` and leave `sstatus.FS = Off`.
    pub fn fp_ctx_restore(ctx: *const FpContext);
}

global_asm!(
    r#"
.section .text, "ax"

.globl fp_ctx_save
.type fp_ctx_save, @function
.balign 4
fp_ctx_save:
    # Enable sstatus.FS = Initial (0x2000) strictly for this save sequence
    li t0, 0x2000
    csrs sstatus, t0
.option push
.option arch, +f, +d
    fsd f0,    0*8(a0)
    fsd f1,    1*8(a0)
    fsd f2,    2*8(a0)
    fsd f3,    3*8(a0)
    fsd f4,    4*8(a0)
    fsd f5,    5*8(a0)
    fsd f6,    6*8(a0)
    fsd f7,    7*8(a0)
    fsd f8,    8*8(a0)
    fsd f9,    9*8(a0)
    fsd f10,  10*8(a0)
    fsd f11,  11*8(a0)
    fsd f12,  12*8(a0)
    fsd f13,  13*8(a0)
    fsd f14,  14*8(a0)
    fsd f15,  15*8(a0)
    fsd f16,  16*8(a0)
    fsd f17,  17*8(a0)
    fsd f18,  18*8(a0)
    fsd f19,  19*8(a0)
    fsd f20,  20*8(a0)
    fsd f21,  21*8(a0)
    fsd f22,  22*8(a0)
    fsd f23,  23*8(a0)
    fsd f24,  24*8(a0)
    fsd f25,  25*8(a0)
    fsd f26,  26*8(a0)
    fsd f27,  27*8(a0)
    fsd f28,  28*8(a0)
    fsd f29,  29*8(a0)
    fsd f30,  30*8(a0)
    fsd f31,  31*8(a0)
    csrr t1, fcsr
    sw t1, 256(a0)
.option pop
    # Turn sstatus.FS back Off (0x0000) for all remaining S-mode kernel execution
    li t0, 0x6000
    csrc sstatus, t0
    ret
.size fp_ctx_save, .-fp_ctx_save

.globl fp_ctx_restore
.type fp_ctx_restore, @function
.balign 4
fp_ctx_restore:
    # Enable sstatus.FS = Initial (0x2000) strictly for this restore sequence
    li t0, 0x2000
    csrs sstatus, t0
.option push
.option arch, +f, +d
    lw t1, 256(a0)
    csrw fcsr, t1
    fld f0,    0*8(a0)
    fld f1,    1*8(a0)
    fld f2,    2*8(a0)
    fld f3,    3*8(a0)
    fld f4,    4*8(a0)
    fld f5,    5*8(a0)
    fld f6,    6*8(a0)
    fld f7,    7*8(a0)
    fld f8,    8*8(a0)
    fld f9,    9*8(a0)
    fld f10,  10*8(a0)
    fld f11,  11*8(a0)
    fld f12,  12*8(a0)
    fld f13,  13*8(a0)
    fld f14,  14*8(a0)
    fld f15,  15*8(a0)
    fld f16,  16*8(a0)
    fld f17,  17*8(a0)
    fld f18,  18*8(a0)
    fld f19,  19*8(a0)
    fld f20,  20*8(a0)
    fld f21,  21*8(a0)
    fld f22,  22*8(a0)
    fld f23,  23*8(a0)
    fld f24,  24*8(a0)
    fld f25,  25*8(a0)
    fld f26,  26*8(a0)
    fld f27,  27*8(a0)
    fld f28,  28*8(a0)
    fld f29,  29*8(a0)
    fld f30,  30*8(a0)
    fld f31,  31*8(a0)
.option pop
    # Turn sstatus.FS back Off; enter_user_mode loads tf.sstatus with FS=Clean on sret
    li t0, 0x6000
    csrc sstatus, t0
    ret
.size fp_ctx_restore, .-fp_ctx_restore
"#
);
