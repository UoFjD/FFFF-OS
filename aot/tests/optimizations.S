.text
.global _start
.type _start, %function
_start:
    mov x5, x0
    ldr x1, [sp]
    add x2, sp, #8
    mov x6, sp
    adr x0, main
    mov x3, #0
    mov x4, #0
    bl __libc_start_main
.size _start, .-_start

.global main
.type main, %function
main:
    sub sp, sp, #48
    stp d8, d9, [sp]
    stp d10, d11, [sp, #16]
    stp x29, x30, [sp, #32]
    movi v0.16b, #1
    movi v1.16b, #2
.global zip_direct
zip_direct:
    zip1 v2.16b, v0.16b, v1.16b
.global zip_left_alias
zip_left_alias:
    zip1 v0.16b, v0.16b, v1.16b
.global zip_right_alias
zip_right_alias:
    zip1 v1.16b, v0.16b, v1.16b
.global zip_end
zip_end:
    umov x1, v2.d[1]
    umov x2, v0.d[1]
    cmp x1, x2
    b.ne fail
    umov w1, v1.s[0]
    movz w2, #0x0201
    movk w2, #0x0202, lsl #16
    cmp w1, w2
    b.ne fail
    mov x3, #-1
    cmp x3, #0
.global dead_adcs
dead_adcs:
    adcs x4, x3, xzr
.global dead_adcs_end
dead_adcs_end:
    cmp x4, #0
    b.ne fail
    mov x4, #0
    cmp x4, #0
    adcs x4, x3, xzr
    csel x5, xzr, x3, eq
    cmp x5, #0
    b.ne fail
    cmp x3, #0
    adcs x4, x3, xzr
    ccmp x5, #0, #0, eq
    b.ne fail
    cmp x3, #0
    adcs x4, x3, xzr
    b.ne fail
    cmp x3, #0
.global dead_ccmp
dead_ccmp:
    ccmp x3, #0, #0, eq
.global dead_ccmp_end
dead_ccmp_end:
    cmp x3, #0
    b.eq fail
.global dead_tst
dead_tst:
    tst x3, #3
.global dead_tst_end
dead_tst_end:
    cmp x3, #0
    b.eq fail
    fmov d0, #2.0
    fmov d1, #4.0
    mov w12, #0
    nop
.global scalar_start
scalar_start:
    fadd d2, d0, d1
.global scalar_middle
scalar_middle:
    fmul d3, d2, d1
    fsub d4, d3, d2
.global scalar_end
scalar_end:
    nop
    fmov x5, d4
    cmp w12, #0
    b.ne check_indirect
    movz x6, #0x4032, lsl #48 // 18.0
    cmp x5, x6
    b.ne fail
    fmov d2, #1.0
    mov w12, #1
    adr x9, scalar_middle
    br x9
check_indirect:
    movz x6, #0x4008, lsl #48 // 3.0
    cmp x5, x6
    b.ne fail
    fmov v0.2s, #2.0
    fmov v1.2s, #4.0
.global low_vector_start
low_vector_start:
    fadd v2.2s, v0.2s, v1.2s
    fmul v3.2s, v2.2s, v1.2s
.global low_vector_end
low_vector_end:
    umov x5, v3.d[0]
    movz x6, #0x41c0, lsl #16
    movk x6, #0x41c0, lsl #48
    cmp x5, x6
    b.ne fail
    umov x5, v3.d[1]
    cbnz x5, fail
    fmov d0, #2.0
    fmov d1, #4.0
    nop
.global long_scalar_start
long_scalar_start:
    fadd d2, d0, d1
    fmul d3, d2, d1
    fsub d4, d3, d2
    fadd d5, d4, d0
    fmul d6, d5, d1
    fsub d7, d6, d5
    fmadd d8, d7, d0, d1
    fnmadd d9, d8, d0, d1
    fadd d10, d8, d0
    fmul d11, d10, d1
    fadd d11, d11, d9
.global long_scalar_end
long_scalar_end:
    nop
    fmov x5, d11
    movz x6, #0
    movk x6, #0x8000, lsl #32
    movk x6, #0x406f, lsl #48
    cmp x5, x6
    b.ne fail
    fmov v0.2s, #2.0
    fmov v1.2s, #4.0
.global long_pair_start
long_pair_start:
    fadd v2.2s, v0.2s, v1.2s
    fmul v3.2s, v2.2s, v1.2s
    fsub v4.2s, v3.2s, v2.2s
    fadd v5.2s, v4.2s, v0.2s
    fmul v6.2s, v5.2s, v1.2s
    fsub v7.2s, v6.2s, v5.2s
.global long_pair_end
long_pair_end:
    umov x5, v7.d[0]
    movz x6, #0
    movk x6, #0x4270, lsl #16
    movk x6, #0x4270, lsl #48
    cmp x5, x6
    b.ne fail
    // FP-run FMAXNM/FMINNM: a lone qNaN returns the numeric operand, no IOC.
    adr x9, minmax_qnan
    ldp d0, d1, [x9]
    msr fpsr, xzr
.global minmax_scalar_start
minmax_scalar_start:
    fmaxnm d2, d0, d1
    fminnm d3, d1, d0
    fmaxnm d4, d0, d2
    fminnm d5, d2, d0
.global minmax_scalar_end
minmax_scalar_end:
    nop
    mov x6, #0x3ff8000000000000
    fmov x5, d2
    cmp x5, x6
    b.ne fail
    fmov x5, d3
    cmp x5, x6
    b.ne fail
    fmov x5, d4
    cmp x5, x6
    b.ne fail
    fmov x5, d5
    cmp x5, x6
    b.ne fail
    mrs x8, fpsr
    tbnz x8, #0, fail
    // Two NaNs with an sNaN: the quieted sNaN wins either order, IOC set.
    adr x9, minmax_snan
    ldp d0, d1, [x9]
    msr fpsr, xzr
.global minmax_snan_start
minmax_snan_start:
    fmaxnm d2, d0, d1
    fminnm d3, d1, d0
    fmaxnm d4, d0, d1
.global minmax_snan_end
minmax_snan_end:
    nop
    movz x6, #0x1234
    movk x6, #0x7ff8, lsl #48
    fmov x5, d2
    cmp x5, x6
    b.ne fail
    fmov x5, d3
    cmp x5, x6
    b.ne fail
    fmov x5, d4
    cmp x5, x6
    b.ne fail
    mrs x8, fpsr
    tbz x8, #0, fail
    // Signed zeros keep the RISC-V/ARM fmax/fmin signs.
    adr x9, minmax_zero
    ldp d0, d1, [x9]
    nop
.global minmax_zero_start
minmax_zero_start:
    fmaxnm d2, d0, d1
    fminnm d3, d0, d1
    fmaxnm d4, d1, d0
    fminnm d5, d1, d0
.global minmax_zero_end
minmax_zero_end:
    nop
    fmov x5, d2
    cmp x5, xzr
    b.ne fail
    mov x6, #0x8000000000000000
    fmov x5, d3
    cmp x5, x6
    b.ne fail
    fmov x5, d4
    cmp x5, xzr
    b.ne fail
    fmov x5, d5
    cmp x5, x6
    b.ne fail
    // Paired-lane runs take the same paths per lane.
    adr x9, minmax_pair
    ldp q0, q1, [x9]
    msr fpsr, xzr
.global minmax_pair_start
minmax_pair_start:
    fmaxnm v2.2s, v0.2s, v1.2s
    fminnm v3.2s, v0.2s, v1.2s
.global minmax_pair_end
minmax_pair_end:
    mov w6, #0x3fc00000
    umov w5, v2.s[0]
    cmp w5, w6
    b.ne fail
    umov w5, v2.s[1]
    cmp w5, wzr
    b.ne fail
    umov w5, v3.s[0]
    cmp w5, w6
    b.ne fail
    umov w5, v3.s[1]
    mov w6, #0x80000000
    cmp w5, w6
    b.ne fail
    mrs x8, fpsr
    tbnz x8, #0, fail
    adr x9, minmax_pair_snan
    ldp q0, q1, [x9]
    msr fpsr, xzr
.global minmax_pair_snan_start
minmax_pair_snan_start:
    fmaxnm v2.2s, v0.2s, v1.2s
    fminnm v3.2s, v1.2s, v0.2s
.global minmax_pair_snan_end
minmax_pair_snan_end:
    movz w6, #0x1234
    movk w6, #0x7fc0, lsl #16
    umov w5, v2.s[0]
    cmp w5, w6
    b.ne fail
    umov w5, v2.s[1]
    cmp w5, w6
    b.ne fail
    umov w5, v3.s[0]
    cmp w5, w6
    b.ne fail
    umov w5, v3.s[1]
    cmp w5, w6
    b.ne fail
    mrs x8, fpsr
    tbz x8, #0, fail

    // Wave A: extended/shifted compare-branch fusion (dead NZCV via CFG).
    mov w8, #0x42
    mov w9, #0x142
.global cmp_uxtb_start
cmp_uxtb_start:
    cmp w8, w9, uxtb
    b.ne fail
.global cmp_uxtb_end
cmp_uxtb_end:
    mov w8, #-2
    mov w9, #0xfffe
.global cmp_sxth_start
cmp_sxth_start:
    cmp w8, w9, sxth
    b.ne fail
.global cmp_sxth_end
cmp_sxth_end:
    mov w8, #-3
    cmp w8, w9, sxth
    b.ge fail
    mov x8, #100
    mov x9, #24
.global cmp_lsl_start
cmp_lsl_start:
    cmp x8, x9, lsl #2
    b.ls fail
.global cmp_lsl_end
cmp_lsl_end:
    mov w8, #0x80000001
.global tst_imm_start
tst_imm_start:
    tst w8, #1
    b.eq fail
.global tst_imm_end
tst_imm_end:

    // Wave A: cross-branch CFG liveness (> 8 insns + cbz before next cmp).
    mov w8, #7
.global cfg_far_cmp_start
cfg_far_cmp_start:
    cmp w8, #7
    b.ne fail
.global cfg_far_cmp_end
cfg_far_cmp_end:
    mov w10, #1
    add w10, w10, #1
    add w10, w10, #1
    add w10, w10, #1
    add w10, w10, #1
    add w10, w10, #1
    add w10, w10, #1
    add w10, w10, #1
    cbz w10, cfg_far_join
cfg_far_join:
    cmp w10, #8
    b.ne fail

    // Wave A: deferred flag edge stub (fallthrough dead, taken reads NZCV via csel).
    // Loop twice so both the hot fallthrough (w8=5) and the taken deferred stub (w8=6) execute.
    mov w8, #5
    mov w9, #9
edge_stub_loop:
.global edge_stub_cmp_start
edge_stub_cmp_start:
    cmp w8, #5
    b.ne edge_stub_taken
.global edge_stub_cmp_end
edge_stub_cmp_end:
    cmp w9, #9
    b.ne fail
    mov w8, #6
    b edge_stub_loop
edge_stub_taken:
    csel w10, w8, w9, gt
    cmp w10, #6
    b.ne fail

    // Wave A: direct-only leaf function with cmp + b.ne + ret, plus non-adjacent ADRP+ADD
    // indirect-call safety test (caller consumes NZCV returned from indirect leaf).
    mov w0, #1
    bl leaf_cmp_ret
    cmp w0, #1
    b.ne fail
    adrp x11, leaf_indirect_ret
    mov w0, #7
    add x11, x11, :lo12:leaf_indirect_ret
    blr x11
    b.ne fail

    // Wave A: .4s direct lane write (d == n) and indexed .2s broadcast (d == m) without stage.
    adr x9, vec4s_data
    ldp q2, q4, [x9]
.global vec4s_add_start
vec4s_add_start:
    fadd v2.4s, v2.4s, v4.4s
.global vec4s_add_end
vec4s_add_end:
    umov w5, v2.s[0]
    movz w6, #0x40a0, lsl #16 // 5.0f = 1+4
    cmp w5, w6
    b.ne fail
    umov w5, v2.s[3]
    movz w6, #0x4130, lsl #16 // 11.0f = 4+7
    cmp w5, w6
    b.ne fail
    adr x9, vec4s_data
    ldr q2, [x9]
.global vec2s_idx_start
vec2s_idx_start:
    fmul v2.2s, v2.2s, v2.s[1]
.global vec2s_idx_end
vec2s_idx_end:
    umov w5, v2.s[0]
    movz w6, #0x4000, lsl #16 // 2.0f = 1*2
    cmp w5, w6
    b.ne fail
    umov w5, v2.s[1]
    movz w6, #0x4080, lsl #16 // 4.0f = 2*2
    cmp w5, w6
    b.ne fail
    umov x5, v2.d[1]
    cbnz x5, fail

    // Wave A: V-reg upper-zero elision + interior indirect-jump fallback soundness.
    fmov s0, #1.0
    fmov s1, #2.0
    mov w12, #0
    nop
.global vzero_elide_before
vzero_elide_before:
    fadd s2, s0, s1
    nop // break fp_run so scalar_write runs directly
.global vzero_elide_start
vzero_elide_start:
    fadd s2, s2, s1
.global vzero_elide_end
vzero_elide_end:
    umov w5, v2.s[1]
    cbnz w5, fail
    umov x5, v2.d[1]
    cbnz x5, fail
    cbnz w12, vzero_done
    movi v2.16b, #0xff
    fmov s2, #3.0
    movi v3.16b, #0xff
    mov v2.d[1], v3.d[0]
    mov w12, #1
    adr x9, vzero_elide_start
    br x9
vzero_done:
    // Wave C: two-operand fcmp+b.cc (pl/mi/gt/le) & fcmp+fcsel fusion.
    fmov d0, #3.0
    fmov d1, #5.0
.global fcmp_mi_start
fcmp_mi_start:
    fcmp d0, d1
    b.pl fail
.global fcmp_mi_end
fcmp_mi_end:
.global fcmp_gt_start
fcmp_gt_start:
    fcmp d1, d0
    b.le fail
.global fcmp_gt_end
fcmp_gt_end:
.global fcmp_fcsel_start
fcmp_fcsel_start:
    fcmp d0, d1
    fcsel d2, d0, d1, mi
.global fcmp_fcsel_end
fcmp_fcsel_end:
    fmov x5, d2
    fmov x6, d0
    cmp x5, x6
    b.ne fail
    // Wave C: extended FP run spanning ldp + int op + fmaxnm + fmov s,w + fmul + fcvtzs.
    mov w8, #0x40000000 // 2.0f
    adr x9, vec4s_data
    fmov s0, #1.5
    nop
.global ext_fp_run_start
ext_fp_run_start:
    ldp s1, s2, [x9]
    add x10, x9, #8
    fmaxnm s1, s1, s0
    fmov s3, w8
    fmul s1, s1, s3
    fmul s2, s2, s3
    fadd s1, s1, s2
    fcvtzs w11, s1
.global ext_fp_run_end
ext_fp_run_end:
    cmp w11, #7 // (1.5*2 + 2.0*2) = 7
    b.ne fail
    // Astra P1 #4 regression: FCMPE #0.0 with qNaN + b.eq must raise FPSR.IOC (bit 0).
    adr x9, minmax_qnan
    ldr d0, [x9]
    msr fpsr, xzr
    fcmpe d0, #0.0
    b.eq fail
    mrs x10, fpsr
    tst x10, #1
    b.eq fail
    // Quiet FCMP with qNaN + b.eq must NOT raise FPSR.IOC even when flags are live on taken edge.
    ldr d1, [x9, #8]
    msr fpsr, xzr
    fcmp d0, d1
    b.eq quiet_eq_taken
    mrs x10, fpsr
    tst x10, #1
    b.ne fail
    b quiet_eq_done
quiet_eq_taken:
    csel w10, w8, w9, eq
    b fail
quiet_eq_done:
    // Static unaligned q load/store fallback (no --unaligned-profile).
    adr x9, unaligned_q_data
    movi v0.16b, #0x5a
.global unaligned_q_start
unaligned_q_start:
    stur q0, [x9, #1]
    ldur q1, [x9, #1]
.global unaligned_q_end
unaligned_q_end:
    umov x5, v1.d[0]
    movz x6, #0x5a5a
    movk x6, #0x5a5a, lsl #16
    movk x6, #0x5a5a, lsl #32
    movk x6, #0x5a5a, lsl #48
    cmp x5, x6
    b.ne fail
    umov x5, v1.d[1]
    cmp x5, x6
    b.ne fail
    // Scalar FP D unaligned fallback inside cached FP runs: a cached register
    // overwritten by ldur must not keep its old cached value, and stur must store
    // the cached value rather than a stale state slot. Exercise both misaligned
    // and aligned runtime addresses with a statically misaligned displacement.
    adr x9, unaligned_d_data
    sub x10, x9, #1
    fmov d0, #2.0
    fmov d1, #3.0
    fmov d3, #9.0
.global unaligned_d_start
unaligned_d_start:
    fadd d2, d0, d1
    fadd d5, d3, d0
    stur d2, [x9, #1]
    ldur d3, [x9, #1]
    fadd d4, d5, d3
    stur d2, [x10, #1]
    ldur d6, [x10, #1]
    fadd d7, d6, d0
.global unaligned_d_end
unaligned_d_end:
    fcvtzs w5, d4
    cmp w5, #16 // (9 + 2) + (2 + 3) = 16
    b.ne fail
    fcvtzs w5, d7
    cmp w5, #7 // (2 + 3) + 2 = 7
    b.ne fail
    mov w0, #0
    b done
fail:
    mov w0, #1
done:
    ldp x29, x30, [sp, #32]
    ldp d10, d11, [sp, #16]
    ldp d8, d9, [sp]
    add sp, sp, #48
    ret
.size main, .-main

.global leaf_cmp_ret
.type leaf_cmp_ret, %function
leaf_cmp_ret:
.global leaf_cmp_start
leaf_cmp_start:
    cmp w0, #1
    b.ne leaf_cmp_cold
.global leaf_cmp_end
leaf_cmp_end:
    ret
leaf_cmp_cold:
    mov w0, #0
    ret
.size leaf_cmp_ret, .-leaf_cmp_ret

.global leaf_indirect_ret
.type leaf_indirect_ret, %function
leaf_indirect_ret:
    cmp w0, #7
    ret
.size leaf_indirect_ret, .-leaf_indirect_ret

.section .bss
.balign 16
unaligned_q_data:
    .skip 32
.balign 16
unaligned_d_data:
    .skip 32

.section .rodata
.p2align 4
vec4s_data:
    .word 0x3f800000, 0x40000000, 0x40400000, 0x40800000 // 1.0, 2.0, 3.0, 4.0
    .word 0x40800000, 0x40a00000, 0x40c00000, 0x40e00000 // 4.0, 5.0, 6.0, 7.0
minmax_qnan:
    .quad 0x7ff8000000001234, 0x3ff8000000000000
minmax_snan:
    .quad 0x7ff0000000001234, 0xfff8000000005678
minmax_zero:
    .quad 0x8000000000000000, 0x0000000000000000
minmax_pair:
    .word 0x7fc01234, 0x80000000, 0x00000000, 0x00000000
    .word 0x3fc00000, 0x00000000, 0x00000000, 0x00000000
minmax_pair_snan:
    .word 0x7f801234, 0x7fc01234, 0x00000000, 0x00000000
    .word 0xffc05678, 0x7f801234, 0x00000000, 0x00000000

.section .note.GNU-stack,"",%progbits
