.arch armv8.4-a+crypto+sha3
.arch_extension sve
.arch_extension sme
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
    cmp w0, #1
    b.gt check_disabled_isa
    stp x29, x30, [sp, #-16]!
    adrp x8, message
    ldr x1, [x8, :lo12:message]
    ldrb w9, [x1]
    cmp w9, #'p'
    b.ne .Lfail
    adrp x8, writer
    ldr x8, [x8, :lo12:writer]
    adrp x9, emit
    add x9, x9, :lo12:emit
    cmp x8, x9
    b.ne .Lfail
    adr x9, emit
    cmp x8, x9
    b.ne .Lfail
    mov x0, #1
    mov x2, #16
profile_fixture_call:
    blr x8
    cmp x0, #16
    b.ne .Lfail
    mov x0, #-100
    adr x1, own_dir
    mov x2, #0x4000
    mov x3, #0
    bl openat
    tbnz w0, #31, .Lfail
    bl close
    movi d0, #0
    movz x9, #0x4000, lsl #48
    movk x9, #0x2000, lsl #32
    fmov v0.d[1], x9
    bl floorl
    fmov x8, v0.d[1]
    movz x9, #0x4000, lsl #48
    cmp x8, x9
    b.ne .Lfail
    msr fpsr, xzr
    fmov d0, #1.0
    movi d1, #0
    fdiv d0, d0, d1
    mrs x9, fpsr
    tbz x9, #1, .Lfail
    msr fpsr, xzr
    mov x9, #0x7ff8000000000000
    fmov d0, x9
    fcmp d0, #0.0
    b.vc .Lfail
    mrs x10, fpsr
    tbnz x10, #0, .Lfail
    // The fused equality branch on a quiet NaN must leave FPSR invalid clear.
    fcmp d0, d0
    b.eq .Lnan_equal
    cmp xzr, xzr
    b .Lnan_checked
.Lnan_equal:
    cmp xzr, xzr
    b .Lfail
.Lnan_checked:
    mrs x10, fpsr
    tbnz x10, #0, .Lfail
    fcmpe d0, #0.0
    b.vc .Lfail
    mrs x10, fpsr
    tbz x10, #0, .Lfail
    msr fpsr, xzr
    mov w9, #0x7f800000
    orr w9, w9, #1
    fmov s0, w9
    fcmp s0, #0.0
    b.vc .Lfail
    mrs x10, fpsr
    tbz x10, #0, .Lfail
    mov w9, #0x80000000
    fmov s0, w9
    fcmp s0, #0.0
    b.ne .Lfail
    mov x0, #10
    adr x1, on_signal
    bl signal
    cmn x0, #1
    b.eq .Lfail
    mov x0, #10
    bl raise
    adrp x8, seen_signal
    ldr w8, [x8, :lo12:seen_signal]
    cmp w8, #10
    b.ne .Lfail
    adrp x0, jump_buffer
    add x0, x0, :lo12:jump_buffer
    bl _setjmp
    cbnz w0, .Lresumed
    adrp x0, jump_buffer
    add x0, x0, :lo12:jump_buffer
    mov w1, #7
    bl _longjmp
    b .Lfail
.Lresumed:
    cmp w0, #7
    b.ne .Lfail
    adr x8, shift_lanes
    ldr q0, [x8]
    shll v1.2d, v0.2s, #32
    shll2 v2.2d, v0.4s, #32
    umov x9, v1.d[1]
    asr x9, x9, #32
    cmn x9, #2
    b.ne .Lfail
    umov x9, v2.d[0]
    umov x10, v2.d[1]
    lsr x9, x9, #32
    asr x10, x10, #32
    cmp x9, #3
    b.ne .Lfail
    cmn x10, #4
    b.ne .Lfail
    mul v3.4s, v0.4s, v0.s[3]
    mla v3.4s, v0.4s, v0.s[2]
    umov w9, v3.s[2]
    cmn w9, #3
    b.ne .Lfail
    smull2 v4.2d, v0.4s, v0.s[3]
    umlal v4.2d, v0.2s, v0.s[2]
    umov x9, v4.d[0]
    cmn x9, #9
    b.ne .Lfail
    sli v3.4s, v0.4s, #8
    umov w9, v3.s[0]
    cmp w9, #511
    b.ne .Lfail
    addp v4.4s, v0.4s, v3.4s
    umov w9, v4.s[1]
    cmn w9, #1
    b.ne .Lfail
    umaxp v4.4s, v0.4s, v3.4s
    umov w9, v4.s[1]
    cmn w9, #4
    b.ne .Lfail
    urhadd v4.4s, v0.4s, v3.4s
    umov w9, v4.s[0]
    cmp w9, #256
    b.ne .Lfail
    sabd v4.4s, v0.4s, v3.4s
    umov w9, v4.s[1]
    cmp w9, #508
    b.ne .Lfail
    fmov d0, #8.0
    dup v1.2d, v0.d[0]
    fmov d0, #2.0
    dup v2.2d, v0.d[0]
    fmls v1.2d, v2.2d, v2.2d
    fmov d0, #4.0
    fcmp d1, d0
    b.ne .Lfail
    mov x9, #-2
    fmov d0, x9
    mov x9, #64
    fmov d1, x9
    ushl d2, d0, d1
    fmov x9, d2
    cbnz x9, .Lfail
    adrp x8, atomic_byte
    add x8, x8, :lo12:atomic_byte
    add x8, x8, #1
    mov w2, #0x55
    mov w3, #100
1:  ldaxrb w1, [x8]
    cmp w1, #0xaa
    b.ne .Lfail
    stlxrb w0, w2, [x8]
    cbz w0, 2f
    subs w3, w3, #1
    b.ne 1b
    b .Lfail
2:  ldur w9, [x8, #-1]
    mov w10, #0x5501
    movk w10, #0x1200, lsl #16
    cmp w9, w10
    b.ne .Lfail
    yield
    adr x0, format
    mov x1, #23
    fmov d0, #1.25
    bl printf
    bl crypto_vectors
    cmp w0, #320
    b.ne .Lfail
    bl cache_fixture
profile_fixture_continuation:
    cmp x0, #42
    b.ne .Lfail
    bl cache_fixture
profile_fixture_secondary:
    cmp x0, #42
    b.ne .Lfail
    bl cache_fixture
profile_fixture_third:
    cmp x0, #42
    b.ne .Lfail
    bl cache_fixture
profile_fixture_fourth:
    cmp x0, #42
    b.ne .Lfail
    bl cache_fixture
    cmp x0, #42
    b.ne .Lfail
    mov w8, #0x80000000
    subs w9, w8, #1
    mrs x10, nzcv
    lsr x10, x10, #28
    cmp x10, #3
    b.ne .Lfail
    adds w9, w8, w8
    mov w9, #7
    cset w9, vs
    cset w10, hs
    cset w11, eq
    and w9, w9, w10
    and w9, w9, w11
    cbz w9, .Lfail
    mov x0, #4
    mov x1, #4
    bl calloc
    mov x19, x0
    ldr x8, [x19]
    cbnz x8, .Lfail
    mov x0, #8
    bl malloc
    mov x20, x0
    mov w1, #65
    mov x2, #8
    bl memset
    mov x1, x20
    mov x0, x19
    mov x2, #8
    bl memcpy
    mov w8, #128
    strb w8, [x20, #2]
    mov x0, x19
    mov x1, x20
    mov x2, #3
    bl memcmp
    mov w8, #-63
    cmp x0, x8  // Verify the ARM glibc byte-difference return and its zero upper half.
    b.ne .Lfail
    mov x0, x19
    mov x1, #32
    bl realloc
    mov x19, x0
    add x0, x19, #1
    mov x1, x19
    mov x2, #8
    bl memmove
    ldrb w8, [x19, #8]
    cmp w8, #65
    b.ne .Lfail
    mov x0, x19
    bl free
    mov x0, x20
    bl free
    mov x0, #0
    bl layout_fixture
    cmp x0, #20
    b.ne .Lfail
    mov x0, #1
    bl layout_fixture
    cmp x0, #11
    b.ne .Lfail
    mov x25, #4
    mov x26, #0
    mov x27, #1
    bl local_integer
    cmp x26, #10
    b.ne .Lfail
    cmp x27, #5
    b.ne .Lfail
    mov x25, #3
    mov x26, #7
    mov x27, #2
    adr x11, local_integer_inside
    blr x11
    cmp x26, #14
    b.ne .Lfail
    adr x0, local_input
    bl local_float
    fmov x8, d19
    mov x9, #0xc008000000000000
    cmp x8, x9
    b.ne .Lfail
    fmov x8, v19.d[1]
    cbnz x8, .Lfail
    fmov x8, d21
    mov w9, #0x40800000
    cmp x8, x9
    b.ne .Lfail
    fmov d20, #7.0
    adr x11, local_float_inside
    blr x11
    fmov x8, d19
    mov x9, #0xc01c000000000000
    cmp x8, x9
    b.ne .Lfail
    adr x0, local_nan_input
    msr fpsr, xzr
    bl local_float
    mrs x8, fpsr
    tbz x8, #0, .Lfail
    fmov x8, d21
    movz w9, #0x2345
    movk w9, #0x7fc1, lsl #16
    cmp x8, x9
    b.ne .Lfail
    mov x0, #3
    bl layout_page_entry
    cmp x0, #2203
    b.ne .Lfail
    mov x8, #0x100000000
    cmp w8, #0
    b.eq .Lword_zero
    cmp xzr, xzr
    b .Lfail
.Lword_zero:
    mov w9, #0x80000000
    cmp w9, w8
    b.lt .Lword_negative
    cmp xzr, xzr
    b .Lfail
.Lword_negative:
    cmp xzr, xzr
    mov w0, #0
    b .Lreturn
.Lfail:
    mov w0, #1
.Lreturn:
    ldp x29, x30, [sp], #16
    ret
.size main, .-main

.type cache_fixture,%function
cache_fixture:
    .cfi_startproc
    mov x0, #-1
    mov x8, #20
    adr x9, .Lcache_mid
    br x9
    mov x8, #1
.Lcache_mid:
    add w0, w0, #2
    add x0, x0, x8, lsl #1
    add x0, x0, #1
profile_fixture_return:
    ret
    .cfi_endproc
.size cache_fixture, .-cache_fixture

.type layout_fixture,%function
layout_fixture:
    cmp x0, #0
layout_fixture_branch:
    b.eq layout_fixture_taken
    add x0, x0, #10
    ret
layout_fixture_taken:
    add x0, x0, #20
layout_fixture_jump:
    b layout_fixture_return
    add x0, x0, #9
layout_fixture_return:
    ret
.size layout_fixture, .-layout_fixture

.type local_integer,%function
local_integer:
    add x26, x26, x27
local_integer_inside:
    add x27, x27, #1
    sub x25, x25, #1
    cbnz x25, local_integer
    ret
.size local_integer, .-local_integer

.type local_float,%function
local_float:
    ldr d20, [x0]
    fmov d19, d20
local_float_inside:
    fneg d19, d20
    fmov s21, #2.0
    fadd s21, s21, s21
    ldr s22, [x0, #8]
    fmul s21, s21, s22
    ret
.size local_float, .-local_float

.type layout_page_entry,%function
layout_page_entry:
    .rept 1099
    add x0, x0, #1
    .endr
layout_page_split:
    add x0, x0, #1
layout_page_middle:
    .rept 1100
    add x0, x0, #1
    .endr
    ret
.size layout_page_entry, .-layout_page_entry

.type on_signal,%function
on_signal:
    adrp x8, seen_signal
    str w0, [x8, :lo12:seen_signal]
    ret
.size on_signal, .-on_signal

.type on_illegal,%function
on_illegal:
    cmp w0, #4
    cset w0, ne
    b _exit
.size on_illegal, .-on_illegal

.type check_disabled_isa,%function
check_disabled_isa:
    ldr x8, [x1, #8]
    ldrb w19, [x8]
    cmp w19, #'m'
    b.eq check_memory_fault
    cmp w19, #'f'
    b.eq check_fault_state
    mov w0, #4
    adr x1, on_illegal
    bl signal
    cmp w19, #'c'
    b.eq 1f
    cmp w19, #'s'
    b.eq 2f
    cmp w19, #'r'
    b.eq 3f
    cmp w19, #'w'
    b.eq 4f
    cmp w19, #'z'
    b.eq 5f
    cmp w19, #'a'
    b.eq 6f
    b 7f
1:  cntd x0
    b 7f
2:  smstop
    b 7f
3:  mrs x0, tpidr2_el0
    b 7f
4:  msr tpidr2_el0, xzr
    b 7f
5:  mov x0, sp
    mov w12, #0
    str za[w12, 0], [x0]
    b 7f
6:  addsvl x0, x0, #1
7:  mov w0, #2
    b _exit
.size check_disabled_isa, .-check_disabled_isa

.type check_memory_fault,%function
check_memory_fault:
    mov w0, #11
    adr x1, memory_fault_action
    mov x2, #0
    bl sigaction
    cbnz w0, 1f
    mov x19, #321
    mov x0, #77
    bl strlen
1:  mov w0, #2
    b _exit
.size check_memory_fault, .-check_memory_fault

.type memory_fault_context,%function
memory_fault_context:
    ldr x3, [x2, #336] // uc_mcontext.regs[19]
    cmp x3, #321
    cset w0, ne
    b _exit
.size memory_fault_context, .-memory_fault_context

.type check_fault_state,%function
check_fault_state:
    mov w0, #11
    adr x1, fault_action
    mov x2, #0
    bl sigaction
    cbnz w0, 1f
    mov x25, #4
    mov x26, #0
    mov x27, #1
    bl local_integer
    adr x0, local_input
    bl local_float
    mov x0, #77
    mov x8, #121
    fmov d0, #2.0
    fmov v0.d[1], x8
    ldr x6, [x0]  // Address 77 faults after the preceding register writes.
1:  mov w0, #2
    b _exit
.size check_fault_state, .-check_fault_state

.type check_fault_context,%function
check_fault_context:
    ldr x3, [x2, #184]  // ucontext_t.uc_mcontext.regs[0]
    ldr x4, [x2, #248]  // ucontext_t.uc_mcontext.regs[8]
    mov x5, #121
    cmp x3, #77
    ccmp x4, x5, #0, eq
    ldp x3, x4, [x2, #480]  // Linux FPSIMD record V0
    mov x6, #0x4000000000000000
    ccmp x3, x6, #0, eq
    ccmp x4, x5, #0, eq
    ldp x3, x4, [x2, #392]  // X26 and X27 after loop exit
    ccmp x3, #10, #0, eq
    ccmp x4, #5, #0, eq
    ldr x3, [x2, #784]      // FPSIMD V19 low half
    mov x5, #0xc008000000000000
    ccmp x3, x5, #0, eq
    ldr x3, [x2, #816]      // FPSIMD V21 low half, including bits above S21
    mov w5, #0x40800000
    ccmp x3, x5, #0, eq
    cset w0, ne
    b _exit
.size check_fault_context, .-check_fault_context

.type emit,%function
emit:
    b write
.size emit, .-emit

.type construct,%function
construct:
    adr x0, output
    adrp x1, message
    str x0, [x1, :lo12:message]
    ret
.size construct, .-construct

.type crypto_vectors,%function
crypto_vectors:
    stp x29, x30, [sp, #-16]!
    sub sp, sp, #320
    adr x8, crypto_input
    ldp q0, q1, [x8]
    ldp q2, q3, [x8, #32]
    aese v0.16b, v1.16b
    aesmc v4.16b, v0.16b
    stp q0, q4, [sp]
    aesd v1.16b, v3.16b
    aesimc v5.16b, v1.16b
    stp q1, q5, [sp, #32]
    pmull v4.1q, v2.1d, v3.1d
    pmull2 v5.1q, v2.2d, v3.2d
    stp q4, q5, [sp, #64]
    eor3 v4.16b, v0.16b, v2.16b, v3.16b
    bcax v5.16b, v0.16b, v2.16b, v3.16b
    stp q4, q5, [sp, #96]
    xar v4.2d, v0.2d, v1.2d, #17
    rax1 v5.2d, v0.2d, v1.2d
    stp q4, q5, [sp, #128]
    sha1h s4, s2
    sha1c q0, s4, v2.4s
    sha1p q1, s4, v2.4s
    stp q0, q1, [sp, #160]
    sha1m q0, s4, v3.4s
    sha1su0 v1.4s, v2.4s, v3.4s
    stp q0, q1, [sp, #192]
    sha1su1 v1.4s, v3.4s
    sha256h q0, q1, v3.4s
    stp q0, q1, [sp, #224]
    sha256h2 q1, q2, v0.4s
    sha256su0 v2.4s, v3.4s
    sha256su1 v3.4s, v0.4s, v1.4s
    eor v4.16b, v1.16b, v3.16b
    stp q2, q4, [sp, #256]
    sha512h q0, q1, v2.2d
    sha512h2 q1, q3, v0.2d
    sha512su0 v2.2d, v3.2d
    sha512su1 v3.2d, v0.2d, v1.2d
    eor v0.16b, v0.16b, v2.16b
    eor v1.16b, v1.16b, v3.16b
    stp q0, q1, [sp, #288]
    mov x0, #1
    mov x1, sp
    mov x2, #320
    bl write
    add sp, sp, #320
    ldp x29, x30, [sp], #16
    ret
.size crypto_vectors, .-crypto_vectors

.section .init_array,"aw",%init_array
    .quad construct
.section .data.rel.ro,"aw"
writer:
    .quad emit
.p2align 3
memory_fault_action:
    .quad memory_fault_context
    .zero 128
    .word 4
    .word 0
    .quad 0
fault_action:
    .quad check_fault_context
    .zero 128   // sa_mask
    .word 4     // SA_SIGINFO
    .word 0
    .quad 0
.data
.p2align 2
atomic_byte:
    .word 0x1200aa01
.bss
.p2align 3
message:
    .skip 8
seen_signal:
    .skip 4
.p2align 4
jump_buffer:
    .skip 512
.section .rodata
local_input:
    .double 3.0
    .float 1.0
.p2align 3
local_nan_input:
    .double 3.0
    .word 0x7f812345
output:
    .ascii "pie constructor\n"
own_dir:
    .asciz "."
format:
    .asciz "pie format: %ld %.3f\n"
.p2align 4
shift_lanes:
    .word 1, -2, 3, -4
crypto_input:
    .quad 0x0123456789abcdef, 0xa47b2dcef68d0159
    .quad 0x0061a7c2a1decb3f, 0x9fedcba987654321
    .quad 0xaeb4c0d1fa007733, 0x54f52eab3d6c7b8a
    .quad 0x6f19d58277fc3231, 0x0102040820408000
.section .note.GNU-stack,"",%progbits
