//! M-mode physical FP register bridge for misaligned FLW/FLD/FSW/FSD emulation.
//!
//! Only register moves via aligned M-mode scratch memory are used; no FP arithmetic and no FP
//! memory accesses to guest pages.  The audit whitelist permits these exact instructions only
//! inside `m_misaligned_fp_save` / `m_misaligned_fp_restore`.

#![cfg(not(feature = "m0-selftest"))]

use core::arch::global_asm;

global_asm!(
    r#"
.section .text.mboot, "ax"

.globl m_misaligned_fp_save
.type m_misaligned_fp_save, @function
.balign 4
m_misaligned_fp_save:
    # a0 = M-mode scratch buffer (ctx + 64*8); ensure FS is enabled.
    li t0, 0x2000
    csrs mstatus, t0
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
    ret
.size m_misaligned_fp_save, .-m_misaligned_fp_save

.globl m_misaligned_fp_restore
.type m_misaligned_fp_restore, @function
.balign 4
m_misaligned_fp_restore:
    # a0 = M-mode scratch buffer (ctx + 64*8)
    li t0, 0x2000
    csrs mstatus, t0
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
    ret
.size m_misaligned_fp_restore, .-m_misaligned_fp_restore
"#
);
