.arch armv8-a
.text
.global _start
.type _start,%function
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
.type main,%function
main:
    stp x29, x30, [sp, #-16]!
    adr x0, samples
    adr x1, output
    adr x2, coefficients
    fmov s0, #2.0
    msr fpsr, xzr
    adr x9, hot_leaf
.global hot_call
hot_call:
    blr x9

    adr x0, nonfinite
    adr x1, output + 16
    adr x2, coefficients
    fmov s0, #2.0
    bl hot_leaf
    mrs x8, fpsr
    str x8, [x1, #8]

    // An interior entry still uses the usual architectural FP register state.
    adr x1, output + 32
    fmov s1, #3.0
    fmov s2, #4.0
    bl hot_interior
    mrs x8, fpsr
    str x8, [x1, #8]

    // The NaN reaches only s6 at return. Its first consumer is overwritten.
    adr x0, isolated_nan
    adr x1, output + 48
    adr x2, coefficients
    fmov s0, #2.0
    msr fpsr, xzr
    bl hot_leaf
    str s6, [x1, #8]
    mrs x8, fpsr
    str w8, [x1, #12]

    adr x0, loop_samples
    adr x1, output + 64
    adr x9, hot_leaf
    mov w12, #4
    mov w10, #8
    msr fpsr, xzr
.Lsample:
    ucvtf s0, w10, #2
.global loop_call
loop_call:
    blr x9
    subs w12, w12, #1
    add x0, x0, #24
    add x1, x1, #8
    b.ne .Lsample
    str q6, [x1]
    mrs x8, fpsr
    str x8, [x1, #16]

    adr x1, output + 120
    mov w2, #13
    adr x3, rolling_input
    mov x0, #0x100000000
    bl run_rolling
    adr x1, output + 256
    mov w2, #13
    adr x3, rolling_input
    mov x0, #0x100000000
    mov x9, #0x8000000
    add x0, x0, x9
    bl run_rolling

    // Exactly 32 pairs qualify for offload between the first and final calls.
    .macro long_run offset, variable
    adr x1, output + \offset
    mov w2, #34
    adr x3, rolling_long_input
    mov x0, #0x100000000
    .if \variable
    mov x9, #0x8000000
    add x0, x0, x9
    .endif
    bl run_rolling
    .endm
    long_run 392, 0
    long_run 696, 1

    // The model has already written some pairs when it sees this value.
    // The guest fallback must recompute the entire skipped region.
    adr x9, rolling_long_input + 30 * 8 + 4
    mov w10, #0x42000000
    str w10, [x9]
    long_run 1000, 1

    mov x0, #1
    adr x1, output
    mov x2, #1304
    bl write
    mov w0, #0
    ldp x29, x30, [sp], #16
    ret
.size main, .-main

.type hot_leaf,%function
hot_leaf:
    ldp s1, s2, [x2]
    fmul s1, s1, s0
    fadd s2, s2, s0
    ldp d3, d4, [x0]
    ldr s6, [x0, #16]
    fadd s6, s6, s6
    fadd s7, s6, s6
    ldp s7, s8, [x2]
    fmul v3.2s, v3.2s, v3.s[0]
    fmul v4.2s, v4.2s, v4.s[1]
    fmul v3.2s, v3.2s, v1.s[0]
    fmul v4.2s, v4.2s, v2.s[0]
    fadd v3.2s, v3.2s, v4.2s
    movi d5, #0
    fadd v3.2s, v3.2s, v5.2s
    .rept 96
    fadd v3.2s, v3.2s, v5.2s
    .endr
hot_interior:
    str d3, [x1]
    ret
.size hot_leaf, .-hot_leaf

.type run_rolling,%function
run_rolling:
    stp x19, x20, [sp, #-16]!
    stp x22, x23, [sp, #-16]!
    stp x24, x25, [sp, #-16]!
    stp x26, x27, [sp, #-16]!
    stp x28, x30, [sp, #-16]!
    str x21, [sp, #-16]!
    mov x19, x0
    mov x26, x1
    adr x20, rolling_filter
    mov x22, x3
    mov x23, #160
    mov x24, #8
    mov w25, w2
    mov w28, #2
    mov w8, #0x31000000
    adr x27, rolling_leaf
    msr fpsr, xzr
.Lrolling:
    lsr x9, x8, #32
    lsr w10, w8, #29
    and w11, w8, #0x1fffffff
    ucvtf s0, w11, #29
    mov x1, x26
    mov w3, w28
    mul w9, w28, w9
    add x21, x8, x19
    umaddl x2, w10, w23, x20
    add x0, x22, w9, sxtw #2
.global rolling_call
rolling_call:
    blr x27
    subs w25, w25, #1
    add x26, x26, x24
    mov x8, x21
    b.ne .Lrolling
    str q16, [x26]
    mrs x9, fpsr
    str x9, [x26, #16]
    str x8, [x26, #24]
    ldr x21, [sp], #16
    ldp x28, x30, [sp], #16
    ldp x26, x27, [sp], #16
    ldp x24, x25, [sp], #16
    ldp x22, x23, [sp], #16
    ldp x19, x20, [sp], #16
    ret
.size run_rolling, .-run_rolling

.type rolling_leaf,%function
rolling_leaf:
    fmul s1, s0, s0
    fmul s2, s0, s1
    movi d16, #0
    .macro fir_tap tap,sample
    ldp s3, s4, [x2, #(16*\tap)]
    ldp s5, s6, [x2, #(16*\tap+8)]
    fmul s4, s0, s4
    fadd s3, s3, s4
    fmul s5, s1, s5
    fadd s3, s3, s5
    fmul s6, s2, s6
    fadd s3, s3, s6
    fmul v\sample\().2s, v\sample\().2s, v3.s[0]
    fadd v16.2s, v16.2s, v\sample\().2s
    .endm
    .irp tap,0,2,4,6,8
    ldp d7, d17, [x0, #(8*\tap)]
    fir_tap \tap,7
    fir_tap (\tap+1),17
    .endr
    str d16, [x1]
    ret
.size rolling_leaf, .-rolling_leaf

.section .rodata
.p2align 3
samples:
    .float 2.0, -0.0, -2.0, 0.5, 1.0
.p2align 3
nonfinite:
    .word 0x7f800003, 0x80000000, 0x7fc12345, 0x3f000000, 0x3f800000
.p2align 3
isolated_nan:
    .word 0x40000000, 0x80000000, 0xc0000000, 0x3f000000, 0x7fc12345
coefficients:
    .float 1.5, 4.0
.p2align 3
loop_samples:
    .float 2.0, -0.0, -2.0, 0.5, 1.0, 0.0
    .float -4.0, 3.0, 1.0, -2.0, 6.0, 0.0
    .word 0x40000000, 0x80000000, 0xc0000000, 0x3f000000, 0x7fc12345, 0
    .float -0.5, 0.25, -1.0, 1.0, 0.5, 0.0
.p2align 3
rolling_input:
    .irp x,1,-2,3,-4,5,-6,7,-8,9,-10,11,-12,13,-14,15,-16,17,-18,19,-20,21,-22,23,-24
    .float \x, 0.25
    .endr
rolling_filter:
    .irp bucket,1,2,3,4,5,6,7,8
    .rept 10
    .float 0.125, \bucket, -0.25, 0.5
    .endr
    .endr

.data
.p2align 3
rolling_long_input:
    // The right channel is exactly 2^-29. It is nonzero on the guest FP
    // path and rounds to zero at the Q5.26 input boundary.
    .rept 16
    .irp x,0.015625,-0.0234375,0.03125,-0.046875
    .float \x
    .word 0x31000000
    .endr
    .endr

.bss
.p2align 3
output:
    .skip 1304
.section .note.GNU-stack,"",%progbits
