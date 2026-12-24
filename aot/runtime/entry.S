#include "abi.h"

.text
.globl aot_enter
.type aot_enter,@function
aot_enter:
    addi sp, sp, -208
    sd ra, 0(sp)
    sd s2, 8(sp)
    sd s3, 16(sp)
    sd s4, 24(sp)
    sd s5, 32(sp)
    sd s6, 40(sp)
    sd s7, 48(sp)
    sd s11, 56(sp)
    sd s0, 64(sp)
    sd s1, 72(sp)
    sd s8, 80(sp)
    sd s9, 88(sp)
    sd s10, 96(sp)
    # Translated FP runs and leaves may use the full RV64D register file.
    .set fp_offset, 112
    .irp reg,fs0,fs1,fs2,fs3,fs4,fs5,fs6,fs7,fs8,fs9,fs10,fs11
        fsd \reg, fp_offset(sp)
        .set fp_offset, fp_offset+8
    .endr
    mv s0, a0
    li s2, 0
    ld s6, AOT_NZCV(s0)
    lla s7, .Lleave
    lla t0, aot_cached_gprs
    lbu t1, 0(t0)
    li t2, AOT_UNCACHED
    beq t1, t2, .Lcache_ready
    .set cache_index, 0
    .irp reg,s11,s1,s8,s9,s10,a6,a7,t3,t4,t5,s2,s3,s4,s5
        lbu t1, cache_index(t0)
        beq t1, t2, .Lcache_loaded
        slli t1, t1, 3
        add t1, s0, t1
        ld \reg, 0(t1)
        .set cache_index, cache_index+1
    .endr
.Lcache_loaded:
    li t0, 1
    sd t0, AOT_CACHE_LIVE(s0)
.Lcache_ready:
    jr a1
.Lleave:
    ld ra, 0(sp)
    ld s2, 8(sp)
    ld s3, 16(sp)
    ld s4, 24(sp)
    ld s5, 32(sp)
    ld s6, 40(sp)
    ld s7, 48(sp)
    ld s11, 56(sp)
    ld s0, 64(sp)
    ld s1, 72(sp)
    ld s8, 80(sp)
    ld s9, 88(sp)
    ld s10, 96(sp)
    .set fp_offset, 112
    .irp reg,fs0,fs1,fs2,fs3,fs4,fs5,fs6,fs7,fs8,fs9,fs10,fs11
        fld \reg, fp_offset(sp)
        .set fp_offset, fp_offset+8
    .endr
    addi sp, sp, 208
    ret
.size aot_enter, .-aot_enter

.globl aot_native_call
.type aot_native_call,@function
aot_native_call:
    addi sp, sp, -80
    sd ra, 72(sp)
    sd s0, 64(sp)
    mv s0, a0
    mv t3, a1
    ld t0, 248(s0)
    .set n, 0
    .rept 8
        ld t1, n(t0)
        sd t1, n(sp)
        .set n, n+8
    .endr

    beqz a2, .Ldouble
    flw fa0, 256(s0)
    flw fa1, 272(s0)
    flw fa2, 288(s0)
    flw fa3, 304(s0)
    flw fa4, 320(s0)
    flw fa5, 336(s0)
    flw fa6, 352(s0)
    flw fa7, 368(s0)
    j .Lfp_done
.Ldouble:
    fld fa0, 256(s0)
    fld fa1, 272(s0)
    fld fa2, 288(s0)
    fld fa3, 304(s0)
    fld fa4, 320(s0)
    fld fa5, 336(s0)
    fld fa6, 352(s0)
    fld fa7, 368(s0)
.Lfp_done:
    ld a0, 0(s0)
    ld a1, 8(s0)
    ld a2, 16(s0)
    ld a3, 24(s0)
    ld a4, 32(s0)
    ld a5, 40(s0)
    ld a6, 48(s0)
    ld a7, 56(s0)
    jalr t3
    sd a0, 0(s0)
    sd a1, 8(s0)
    fsd fa0, 256(s0)
    fsd fa1, 272(s0)
    sd zero, 264(s0)
    sd zero, 280(s0)
    ld s0, 64(sp)
    ld ra, 72(sp)
    addi sp, sp, 80
    ret
.size aot_native_call, .-aot_native_call

.globl aot_native_call_int
.type aot_native_call_int,@function
aot_native_call_int:
    addi sp, sp, -16
    sd ra, 8(sp)
    sd s0, 0(sp)
    mv s0, a0
    mv t3, a1
    ld a0, 0(s0)
    ld a1, 8(s0)
    ld a2, 16(s0)
    ld a3, 24(s0)
    ld a4, 32(s0)
    ld a5, 40(s0)
    ld a6, 48(s0)
    ld a7, 56(s0)
    jalr t3
    sd a0, 0(s0)
    sd a1, 8(s0)
    ld s0, 0(sp)
    ld ra, 8(sp)
    addi sp, sp, 16
    ret
.size aot_native_call_int, .-aot_native_call_int

.section .note.GNU-stack,"",@progbits
