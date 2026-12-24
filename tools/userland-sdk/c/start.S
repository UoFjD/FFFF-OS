.section .text.entry,"ax"
.global _start
.type _start,@function
_start:
    /* Keep the initial stack 16-byte aligned before entering the C runtime. */
    andi sp, sp, -16
    /* a0 = argc, a1 = argv; preserve both for ffff_start. */
    call ffff_start
1:
    j 1b
.size _start, . - _start
