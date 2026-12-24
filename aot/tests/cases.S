.text
.global aot_entry
.type aot_entry,%function
aot_entry:
    sub sp, sp, #4096
    mov x9, sp
    mov x28, x30
    bl integer
    bl conditions
    bl memory
    bl flow
    bl floating
    bl neon
    bl edges
    bl flag_matrix
    bl m2_hot
    bl minmax_cases
    bl vector_extract_replicate
    mov x0, sp
    mov x1, sp
    sub x1, x9, x1
    add sp, sp, #4096
    ret x28
.size aot_entry, .-aot_entry

.macro out reg
    str \reg, [x9], #8
.endm
.macro vec reg
    str \reg, [x9], #16
.endm

.type integer,%function
integer:
    movn x0, #0x1234
    movk x0, #0xabcd, lsl #32
    movz x1, #0x4000, lsl #16
    add x2, x1, w0, sxtw #2
    add x3, x0, x1, lsl #3
    sub w4, w1, w0, lsr #4
    and w4, w4, #0x55555555
    orr x3, x3, #0x1000
    eor x3, x3, #0x2000
    eor x3, x3, x2, ror #13
    lslv x5, x3, x0
    ror w6, w4, #15
    bfi x5, x6, #44, #15
    ubfx x6, x5, #39, #19
    sbfiz x7, x6, #10, #14
    mul x5, x5, x7
    madd w6, w6, w0, w4
    sdiv w7, w0, w6
    udiv x8, x5, xzr
    out x0
    out x2
    out x3
    out x4
    out x5
    out x6
    out x7
    out x8
    ret

.size integer, .-integer

.type conditions,%function
conditions:
    mov x10, #0
    mov w0, #0x80000000
    mov w1, #-1
    cmp w0, w1
    b.ge .Lbad
    cmp w0, w1
    b.hs .Lbad
    cmn w0, w0
    b.ne .Lbad
    b.cc .Lbad
    b.vc .Lbad
    tst w0, #0x80000000
    b.pl .Lbad
    b.vs .Lbad
    adds w2, w0, w1
    b.vc .Lbad
    subs w3, w1, w1
    csel w4, w0, w1, eq
    cmp w0, w1
    csinc w5, w0, w1, ge
    cmp w1, #0
    cset x6, mi
    cmp w1, #0
    mov x11, #42
    cset x7, lt
    cmp w0, w0
    adr x13, .Lshared_cc
    br x13
    cmp w0, w1
.Lshared_cc:
    cset x12, eq
    b .Lok
.Lbad:
    mov x10, #1
.Lok:
    out x10
    out x2
    out x3
    out x4
    out x5
    out x6
    out x7
    out x12
    ret

.size conditions, .-conditions

.type memory,%function
memory:
    adr x0, input
    ldp x1, x2, [x0]
    stp x1, x2, [sp, #-32]!
    ldp w3, w4, [sp], #32
    ldrb w5, [x0, #3]
    ldrh w6, [x0, #4]!
    ldrsw x7, [x0], #4
    ldr x8, [x0, w5, uxtw]
    prfm pldl1keep, [x0]
    prfum pldl1keep, [x0, #-3]
    ldr x11, .Lliteral
    out x3
    out x4
    out x5
    out x6
    out x7
    out x8
    out x11
    ret
    .p2align 3
.Lliteral:
    .inst 0xd503201f, 0xd503201f

.size memory, .-memory

.type flow,%function
flow:
    mov x15, x30
    mov w14, #0
.Lagain:
    mov w0, w14
    bl dispatch
    out x0
    add w14, w14, #1
    cmp w14, #3
    b.lo .Lagain
    adr x2, indirect
    blr x2
    out x0
    ret x15
dispatch:
    adrp x1, table
    add x1, x1, :lo12:table
    adr x2, .Lcase0
    ldrb w3, [x1, x0]
    add x2, x2, x3, lsl #2
    br x2
.Lcase0:
    b .Lcase_zero
    b .Lcase_one
    b .Lcase_two
.Lcase_zero:
    mov x0, #10
    ret
.Lcase_one:
    mov x0, #11
    ret
.Lcase_two:
    mov x0, #12
    ret
indirect:
    cbz x0, .Lwrong
    tbnz x0, #63, .Lwrong
    tbz x0, #2, .Lwrong
    cbnz w0, .Lright
.Lwrong:
    mov x0, #99
    ret
.Lright:
    add x0, x0, #100
    ret

.size flow, .-flow

.type floating,%function
floating:
    adrp x0, fp_input
    ldr d0, [x0, :lo12:fp_input]
    add x0, x0, :lo12:fp_input
    ldp d1, d2, [x0, #8]
    fadd d3, d0, d1
    fsub d4, d0, d1
    fmul d5, d3, d4
    fdiv d6, d5, d2
    fmadd d7, d2, d3, d6
    fcmp d7, d6
    fcsel d8, d7, d6, lt
    fcvt s9, d8
    fcvt d10, s9
    fcvtzs x1, d10
    scvtf d11, x1
    ucvtf s12, w1
    ldr s13, [x0, #24]
    fadd s14, s12, s13
    fcmp s13, #0.0
    fcsel s15, s13, s12, vs
    ldr d16, [x0, #32]
    fsub d17, d0, d16
    fcvt s18, d16
    fcvtzs w2, s13
    out d7
    out d8
    out d10
    out x1
    out d11
    str s14, [x9], #4
    str s15, [x9], #4
    out d17
    str s18, [x9], #4
    str w2, [x9], #4
    ret

.size floating, .-floating

.type neon,%function
neon:
    movi d0, #0
    vec q0
    adr x0, neon_input
    ldp q1, q2, [x0]
    fmul v3.2d, v1.2d, v2.2d
    fadd v4.2d, v1.2d, v3.2d
    faddp d5, v4.2d
    fcvtn v6.2s, v4.2d
    dup v7.4s, v6.s[1]
    fmul v7.4s, v7.4s, v7.4s
    fcvtzs v8.2s, v6.2s
    scvtf v9.2s, v8.2s
    mov w1, #-1
    dup v10.2s, w1
    ushl v11.2s, v8.2s, v10.2s
    add v12.2s, v11.2s, v8.2s
    sub v13.2s, v12.2s, v8.2s
    eor v14.8b, v13.8b, v8.8b
    orr v15.8b, v13.8b, v14.8b
    and v16.8b, v15.8b, v12.8b
    sshll v17.2d, v16.2s, #13
    faddp v18.4s, v7.4s, v7.4s
    vec q4
    vec q5
    vec q6
    vec q7
    vec q8
    vec q9
    vec q11
    vec q14
    vec q16
    vec q17
    vec q18
    ret

.size neon, .-neon

.type edges,%function
edges:
    adr x0, edge_input
    ldp d0, d1, [x0]
    ldp d2, d3, [x0, #16]
    ldp d4, d5, [x0, #32]
    fcvtzs w1, d0, #23
    fcvtzs w2, d1, #8
    fcvtzu x3, d1, #64
    fcvtzs x4, d2, #64
    ucvtf s6, w3, #32
    scvtf d7, x4, #64
    scvtf d8, d2
    ucvtf d9, d3
    fcvtzs d10, d1, #24
    fmsub d11, d3, d4, d5
    fnmadd d12, d0, d4, d5
    fcvt d13, s6
    scvtf s14, s6, #13
    out x1
    out x2
    out x3
    out x4
    out d7
    out d8
    out d9
    out d10
    out d11
    out d12
    out d13
    str s14, [x9], #4
    dup v20.2d, x3
    mov v20.d[0], v12.d[0]
    mov v20.d[1], x1
    sshll2 v21.2d, v20.4s, #11
    scvtf v21.2d, v21.2d, #19
    fmul v22.2d, v21.2d, v21.d[1]
    fcvtzs v23.2d, v22.2d, #63
    fcvtn2 v23.4s, v22.2d
    xtn v24.2s, v20.2d
    movi v25.2s, #0xff, lsl #16
    movi v26.2d, #0x00ffff0000ffff00
    vec q20
    vec q21
    vec q22
    vec q23
    vec q24
    vec q25
    vec q26
    smov x1, v25.s[0]
    smov w2, v26.b[1]
    umov x3, v26.d[1]
    umov w4, v25.s[1]
    out x1
    out x2
    out x3
    out x4
    ret
.size edges, .-edges


// Compare direct branch, retained flags, and direct selection for every
// ordinary condition on both sides of carry and signed overflow boundaries.
.macro evaluate op, x, y, cond
    \op \x, \y
    b.\cond 1f
    mov w12, #0
    b 2f
1:  mov w12, #1
2:  cset w13, \cond
    orr x15, x15, x12
    add x15, x15, x13, lsl #1
    lsl x15, x15, #1
    \op \x, \y
    cset w13, \cond
    orr x15, x15, x13
    lsl x15, x15, #2
.endm

.macro all_conditions op, x, y
    mov x15, #0
    .irp cc,eq,ne,hs,lo,mi,pl,vs,vc,hi,ls,ge,lt,gt,le
        evaluate \op, \x, \y, \cc
    .endr
    out x15
.endm

.type flag_matrix,%function
flag_matrix:
    mov w0, #0x80000000
    mov w1, #1
    all_conditions cmp, w0, w1
    all_conditions cmp, w1, w0
    all_conditions cmn, w0, w0
    all_conditions cmn, w0, w1
    all_conditions tst, w0, w0
    all_conditions tst, w0, w1
    mov x0, #0x7fffffffffffffff
    all_conditions cmp, x0, x0
    all_conditions cmn, x0, x1
    all_conditions tst, x0, x0
    mov x12, #42
    cmp x0, x0
    b.eq .Lfar
    .rept 384
        add x12, x12, #1
    .endr
.Lfar:
    out x12
    ret
.size flag_matrix, .-flag_matrix

// Check bit reversal and the numeric/NaN paths of the scalar FP operations.
.type m2_hot,%function
m2_hot:
    bti c
    movz x0, #0x0081, lsl #32
    movk x0, #0x53a1
    rbit w1, w0
    rbit x2, x0
    out x1
    out x2
    adr x0, hot_fp
    ldp d0, d1, [x0]
    ldp d2, d3, [x0, #16]
    ldp s4, s5, [x0, #32]
    fmaxnm d6, d0, d1
    fminnm d7, d1, d0
    fmaxnm d8, d2, d0
    fminnm d9, d2, d3
    fmaxnm s10, s4, s5
    fminnm s11, s5, s4
    fabd d12, d1, d2
    fabd d13, d0, d3
    fabd s14, s4, s5
    out d6
    out d7
    out d8
    out d9
    str s10, [x9], #4
    str s11, [x9], #4
    out d12
    out d13
    str s14, [x9], #4
    adr x0, belt_bounds
    ldr d0, [x0]
    ldr q1, [x0, #16]
    mov v0.d[1], v0.d[0]
    shl v0.4s, v0.4s, #8
    add v0.4s, v0.4s, v1.4s
    vec q0
    sshr v0.4s, v0.4s, #9
    vec q0
    ret
.size m2_hot, .-m2_hot

// Exhaustive FMAXNM/FMINNM edges: each pair emits the fmaxnm result,
// then the fminnm result (single-precision results are zero-padded).
// FPSR/IOC checks live in optimizations.S, which runs in PIE mode.
.type minmax_cases,%function
minmax_cases:
    adr x12, minmax_d
    adr x13, minmax_d_end
.Lminmax_d:
    ldr x0, [x12], #8
    ldr x1, [x12], #8
    fmov d0, x0
    fmov d1, x1
    fmaxnm d2, d0, d1
    out d2
    fminnm d2, d0, d1
    out d2
    cmp x12, x13
    b.ne .Lminmax_d
    adr x12, minmax_s
    adr x13, minmax_s_end
.Lminmax_s:
    ldr w0, [x12], #4
    ldr w1, [x12], #4
    fmov s0, w0
    fmov s1, w1
    fmaxnm s2, s0, s1
    str s2, [x9], #4
    str wzr, [x9], #4
    fminnm s2, s0, s1
    str s2, [x9], #4
    str wzr, [x9], #4
    cmp x12, x13
    b.ne .Lminmax_s
    adr x12, minmax_vec_d
    adr x13, minmax_vec_d_end
.Lminmax_vec_d:
    ldp q0, q1, [x12], #32
    fmaxnm v2.2d, v0.2d, v1.2d
    vec q2
    fminnm v2.2d, v0.2d, v1.2d
    vec q2
    cmp x12, x13
    b.ne .Lminmax_vec_d
    adr x12, minmax_vec_s
    adr x13, minmax_vec_s_end
.Lminmax_vec_s:
    ldp q0, q1, [x12], #32
    fmaxnm v2.4s, v0.4s, v1.4s
    vec q2
    fminnm v2.4s, v0.4s, v1.4s
    vec q2
    cmp x12, x13
    b.ne .Lminmax_vec_s
    ret
.size minmax_cases, .-minmax_cases

.type vector_extract_replicate,%function
vector_extract_replicate:
    adr x8, vector_bytes
    ldp q0, q1, [x8]
    ext v2.16b, v0.16b, v1.16b, #0
    vec q2
    ext v2.16b, v0.16b, v1.16b, #7
    vec q2
    ext v0.16b, v0.16b, v1.16b, #8
    vec q0
    ext v1.16b, v0.16b, v1.16b, #15
    vec q1
    ext v1.8b, v0.8b, v1.8b, #7
    vec q1
    ld1r {v2.16b}, [x8], #1
    vec q2
    ld1r {v2.4h}, [x8]
    vec q2
    mov x7, #7
    ld1r {v2.4s}, [x8], x7
    vec q2
    ld1r {v2.1d}, [x8]
    vec q2
    adr x6, vector_bytes
    sub x5, x8, x6
    out x5
    str x5, [sp, #-16]!
    ld1r {v2.2d}, [sp]
    add sp, sp, #16
    vec q2
    ret
.size vector_extract_replicate, .-vector_extract_replicate

.section .rodata
.p2align 4
input:
    .quad 0xf123448001020304, 0xabcdefedc1234567
fp_input:
    .double 9.5, -3.0, -2.0
    .word 0x7fa54321, 0
    .quad 0xfff8000012345678
.p2align 4
neon_input:
    .double 1.5, -3.75, 3.0, 3.0
table:
    .byte 0, 1, 2
.p2align 3
edge_input:
    .double -6.75, 0.125
    .quad 0x7ff0000000000000, 0, 0x7ff0000000000000, 0xfff8320012345678

.p2align 3
hot_fp:
    .quad 0x8000000000000000, 0
    .quad 0xfff8320012345678, 0x7ff0000123456789
    .word 0x7f854321, 0xbf800000

.p2align 3
minmax_d:
    .quad 0x8000000000000000, 0x0000000000000000
    .quad 0x0000000000000000, 0x8000000000000000
    .quad 0x0000000000000000, 0x0000000000000000
    .quad 0x8000000000000000, 0x8000000000000000
    .quad 0x7ff8000000001234, 0x3ff8000000000000
    .quad 0x3ff8000000000000, 0x7ff8000000001234
    .quad 0x7ff0000000001234, 0x3ff8000000000000
    .quad 0x3ff8000000000000, 0x7ff0000000001234
    .quad 0x7ff8000000001234, 0xfff8000000005678
    .quad 0x7ff0000000001234, 0xfff8000000005678
    .quad 0xfff8000000005678, 0x7ff0000000001234
    .quad 0x7ff0000000001234, 0xfff0000000005678
    .quad 0xfff0000000000000, 0x3ff8000000000000
    .quad 0x3ff8000000000000, 0x7ff0000000000000
    .quad 0x7ff0000000000000, 0xfff0000000000000
    .quad 0x0000000000000001, 0x0000000000000000
    .quad 0x8000000000000001, 0x0000000000000001
    .quad 0xc004000000000000, 0x400a000000000000
    .quad 0xfff8320012345678, 0x8000000000000000
    .quad 0xfff8320012345678, 0x7ff0000123456789
    .quad 0x7ff0000123456789, 0xfff8320012345678
    .quad 0xfff8000000001234, 0x400a000000000000
    .quad 0x400a000000000000, 0xfff8000000001234
    .quad 0xfff0000000001234, 0x400a000000000000
    .quad 0x400a000000000000, 0xfff0000000001234
minmax_d_end:

.p2align 2
minmax_s:
    .word 0x80000000, 0x00000000
    .word 0x00000000, 0x80000000
    .word 0x7fc01234, 0x3fc00000
    .word 0x3fc00000, 0x7fc01234
    .word 0x7f801234, 0x3fc00000
    .word 0x3fc00000, 0x7f801234
    .word 0x7fc01234, 0xffc05678
    .word 0x7f801234, 0xffc05678
    .word 0xffc05678, 0x7f801234
    .word 0x7f801234, 0xff805678
    .word 0xff800000, 0x3fc00000
    .word 0x3fc00000, 0x7f800000
    .word 0x00000001, 0x00000000
    .word 0x80000001, 0x00000001
    .word 0xc0200000, 0x402a0000
    .word 0x7f854321, 0xbf800000
    .word 0xffc01234, 0x80000000
    .word 0xff801234, 0x402a0000
minmax_s_end:

.p2align 4
minmax_vec_d:
    .quad 0x7ff8000000001234, 0x8000000000000000, 0x3ff8000000000000, 0x0000000000000000
    .quad 0x7ff0000000001234, 0xfff8000000005678, 0x400a000000000000, 0x7ff0000000001234
minmax_vec_d_end:

.p2align 4
minmax_vec_s:
    .word 0x7fc01234, 0x7f801234, 0x80000000, 0x7f800000
    .word 0x3fc00000, 0x402a0000, 0x00000000, 0xff800000
    .word 0x7f801234, 0x7fc01234, 0xffc05678, 0x80000001
    .word 0xffc05678, 0x7f801234, 0x7fc01234, 0x00000001
minmax_vec_s_end:

.p2align 4
belt_bounds:
    .word 272, -53, 0, 0
    .word -230, -230, 486, 486

vector_bytes:
    .quad 0xdebc9a78563412f0, 0x0123456789abcdef
    .quad 0x26374859a6b7c8d9, 0xfa8091a2b3c4d5e6

.section .driver,"ax"
.global _start
_start:
    bl aot_entry
    mov x2, x1
    mov x1, x0
    mov x0, #1
    mov x8, #64
    svc #0
    mov x0, #0
    mov x8, #93
    svc #0
