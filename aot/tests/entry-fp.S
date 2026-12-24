#include "../runtime/abi.h"

.text
.globl _start
_start:
    li t0, 0x3ff123456789abcd
    .irp reg,fs0,fs1,fs2,fs3,fs4,fs5,fs6,fs7,fs8,fs9,fs10,fs11
        fmv.d.x \reg, t0
    .endr
    lla a0, state
    lla a1, translated
    call aot_enter
    li t0, 0x3ff123456789abcd
    .irp reg,fs0,fs1,fs2,fs3,fs4,fs5,fs6,fs7,fs8,fs9,fs10,fs11
        fmv.x.d t1, \reg
        bne t1, t0, fail
    .endr
    li a0, 0
    j finish
fail:
    li a0, 1
finish:
    li a7, 93
    ecall

translated:
    .irp reg,fs0,fs1,fs2,fs3,fs4,fs5,fs6,fs7,fs8,fs9,fs10,fs11
        fmv.d.x \reg, zero
    .endr
    jr s7

.section .rodata
.globl aot_cached_gprs
aot_cached_gprs:
    .byte AOT_UNCACHED

.bss
.balign 16
state:
    .skip AOT_NZCV + 8

.section .note.GNU-stack,"",@progbits
