/* Execute on the generated NaxRiscv via the preloaded DDR model. */
.section .text
.global _start
_start:
    li s0, 0x10020000
    li s1, 0x10000000
    /* G3: same-set tag-write hazards, immediate reload, and replacement check. */
    li s2, 0x80020000
    li s6, 0x5a5a5a5a5a5a5a5a
    xor t0, s2, s6
    sd t0, 0(s2)
    not t2, t0
    sd t2, 8(s2)
    ld t1, 0(s2)
    bne t1, t0, fail
    ld t1, 8(s2)
    bne t1, t2, fail
    /* 18 lines (>16 ways) in one set: store-refill then immediate load. */
    mv s3, s2
    li s4, 18
g3_fill:
    xor t0, s3, s6
    sd t0, 0(s3)
    not t2, t0
    sd t2, 8(s3)
    ld t1, 0(s3)
    bne t1, t0, fail
    ld t1, 8(s3)
    bne t1, t2, fail
    li t5, 4096
    add s3, s3, t5
    addi s4, s4, -1
    bnez s4, g3_fill
    /* Reverse reload forces dirty evictions and replacement verification. */
    li s4, 18
g3_check:
    li t5, 4096
    sub s3, s3, t5
    xor t0, s3, s6
    ld t1, 0(s3)
    bne t1, t0, fail
    not t2, t0
    ld t1, 8(s3)
    bne t1, t2, fail
    addi s4, s4, -1
    bnez s4, g3_check
    /* Adjacent same-set misses, then consecutive hit update/read. */
    li t5, 0x10000
    add s3, s3, t5
    li t0, 0x13579bdf2468ace0
    sd t0, 0(s3)
    li t5, 4096
    add s3, s3, t5
    li t1, 0x0fedcba987654321
    sd t1, 0(s3)
    sub s3, s3, t5
    ld t2, 0(s3)
    bne t2, t0, fail
    add s3, s3, t5
    ld t2, 0(s3)
    bne t2, t1, fail
    li t1, 0x1122334455667788
    sd t1, 0(s3)
    ld t2, 0(s3)
    bne t2, t1, fail
    la t0, after_jal
    jal ra, check_link
after_jal:
    la t0, after_c
    la t1, check_link
    c.jalr t1
after_c:
    la t0, after_jalr
    .option push
    .option norvc
    jalr ra, t1, 0
    .option pop
after_jalr:
    /* J group: 32-bit instruction straddling an 8-byte fetch word boundary. */
    j jtest_boundary
    .balign 8
jtest_boundary:
    c.li t0, 1
    c.addi t0, 2
    c.addi t0, 3
    .option push
    .option norvc
jtest_boundary_inst:
    addi t0, t0, 4
    .option pop
    la t1, jtest_boundary_inst
    andi t1, t1, 7
    li t2, 6
    bne t1, t2, fail
    li t3, 10
    bne t0, t3, fail
    /* Compressed/32-bit loop: misaligned target at +2, crossing instr at +6. */
    li a0, 0
    li a1, 12
    j jtest_loop
    .balign 8
jtest_loop:
    c.nop
jtest_loop_top:
    c.addi a0, 1
    c.addi a0, 1
    .option push
    .option norvc
jtest_cross:
    addi a0, a0, 1
    bne a0, a1, jtest_loop_top
    .option pop
    la t1, jtest_cross
    andi t1, t1, 7
    li t2, 6
    bne t1, t2, fail
    la t1, jtest_loop_top
    andi t1, t1, 7
    li t2, 2
    bne t1, t2, fail
    li t3, 12
    bne a0, t3, fail
    /* ----------------------------------------------------------------
       Privileged Sv39/MPRV self-test (after the after_c link checks).
       Uses only DDR inside the TB's 512 MiB AXI model.
       Page tables: L2 @ 0x80030000, L1 @ 0x80031000, L0 @ 0x80032000
         VA 0x80000000..0x801fffff -> 2 MiB identity leaf (S/X)
         VA 0x80400000           -> PA 0x80041000 (4 KiB RW leaf)
       Restores mstatus/satp/mtvec/mepc and leaves s0/s1 untouched.
       ---------------------------------------------------------------- */
    .option push
    .option arch, +zicsr
    csrr s3, mstatus
    csrr s4, satp
    csrr s5, mtvec
    csrr s6, mepc

    /* root[2] -> L1 table @ 0x80031000 */
    li t0, 0x80030010
    li t1, 0x80031
    slli t1, t1, 10
    ori t1, t1, 1
    sd t1, 0(t0)

    /* L1[0]: 2 MiB identity leaf for 0x80000000, U=0, X=1 */
    li t0, 0x80031000
    li t1, 0x80000
    slli t1, t1, 10
    ori t1, t1, 0xcf
    sd t1, 0(t0)

    /* L1[2] -> L0 table @ 0x80032000 */
    li t0, 0x80031010
    li t1, 0x80032
    slli t1, t1, 10
    ori t1, t1, 1
    sd t1, 0(t0)

    /* L0[0]: 4 KiB leaf VA 0x80400000 -> PA 0x80041000, U=0, RW */
    li t0, 0x80032000
    li t1, 0x80041
    slli t1, t1, 10
    ori t1, t1, 0xc7
    sd t1, 0(t0)

    /* L0[1]: user RW page for MPRV/SUM permission tests. */
    li t0, 0x80032008
    li t1, 0x80042
    slli t1, t1, 10
    ori t1, t1, 0xd7
    sd t1, 0(t0)

    li t0, 0x80400000
    li t1, 0x1111222233334444
    sd t1, 0(t0)
    li t0, 0x80041000
    li t1, 0x5555666677778888
    sd t1, 0(t0)

    /* Physical DDR retains arbitrary contents between JTAG loads. */
    li t0, 0x80042000
    li t1, 0x345
    sd t1, 0(t0)

    li t0, 0x8000000000080030      /* Sv39, root PPN 0x80030 */
    csrw satp, t0
    sfence.vma

    /* MPRV=0, MPP=S: satp active, but M-mode data access bypasses. */
    li t0, 0x20000
    csrc mstatus, t0
    li t0, 0x1800
    csrc mstatus, t0
    li t0, 0x800
    csrs mstatus, t0
    li t0, 0x80400000
    ld t1, 0(t0)
    li t2, 0x1111222233334444
    bne t1, t2, fail

    /* MPRV=1, MPP=S: VA 0x80400000 translates to PA 0x80041000. */
    li t0, 0x20000
    csrs mstatus, t0
    li t0, 0x80400000
    ld t1, 0(t0)
    li t2, 0x5555666677778888
    bne t1, t2, fail

    /* Translated store must modify PA 0x80041000 only. */
    li t3, 0x123456789abcdef0
    sd t3, 0(t0)
    ld t1, 0(t0)
    bne t1, t3, fail

    /* MPRV=1, MPP=M: bypass wins even with a hot TLB entry. */
    li t0, 0x1800
    csrc mstatus, t0
    li t0, 0x21800
    csrs mstatus, t0
    li t0, 0x80400000
    ld t1, 0(t0)
    li t2, 0x1111222233334444
    bne t1, t2, fail
    li t0, 0x80041000
    ld t1, 0(t0)
    li t2, 0x123456789abcdef0
    bne t1, t2, fail

    /* MPRV with MPP=U must fault on a supervisor-only leaf. */
    la t0, priv_trap_handler
    csrw mtvec, t0
    li t0, 0x1800
    csrc mstatus, t0
    li t0, 0x80400008
priv_user_load:
    ld t2, 0(t0)
    j fail
priv_user_fault_ok:
    /* Return to M-mode and use MPP=S for the translated store. */
    li t0, 0x20800
    csrs mstatus, t0
    li t0, 0x80400008
    li t1, 0x0f0e0d0c0b0a0908
    sd t1, 0(t0)
    ld t2, 0(t0)
    bne t2, t1, fail

    /* MPP=S, SUM=0 cannot write a user page, even in M-mode with MPRV. */
    li t0, 0x40000
    csrc mstatus, t0
    li t0, 0x80401000
    li t1, 0x987
priv_sum_store:
    sd t1, 0(t0)
    j fail
priv_sum_fault_ok:
    /* Check faulting store had no effect, then enable SUM for S-mode. */
    li t0, 0x60800
    csrs mstatus, t0
    li t0, 0x80401000
    ld t2, 0(t0)
    li t1, 0x345
    bne t2, t1, fail
    li t1, 0xabc
    sd t1, 0(t0)
    li t0, 0x41800
    csrc mstatus, t0
    /* MPP=U, SUM=0 must still be able to read the user page. */
    li t0, 0x80401000
    ld t2, 0(t0)
    bne t2, t1, fail

    /* Bare satp with MPRV=1/MPP=S must bypass. */
    li t0, 0x1800
    csrc mstatus, t0
    li t0, 0x800
    csrs mstatus, t0
    csrw satp, zero
    sfence.vma
    li t0, 0x80400000
    ld t1, 0(t0)
    li t2, 0x1111222233334444
    bne t1, t2, fail

    /* Re-enable Sv39 and enter S-mode via mret. */
    li t0, 0x8000000000080030
    csrw satp, t0
    sfence.vma
    li t0, 0x20000
    csrc mstatus, t0
    la t0, priv_trap_handler
    csrw mtvec, t0
    la t0, smode_entry
    csrw mepc, t0
    li t0, 0x1800
    csrc mstatus, t0
    li t0, 0x800
    csrs mstatus, t0
    mret

smode_entry:
    /* S-mode fetch hits the 2 MiB leaf; data hits the 4 KiB leaf. */
    li t0, 0x80400000
    ld t1, 0(t0)
    li t2, 0x123456789abcdef0
    bne t1, t2, fail
    li t0, 0x80400008
    li t1, 0x0f0e0d0c0b0a0908
    ld t2, 0(t0)
    bne t2, t1, fail
    li t1, 0xa1b2c3d4e5f60718
    sd t1, 0(t0)
    ld t2, 0(t0)
    bne t2, t1, fail
    ecall

after_smode_ecall:
    /* Back in M-mode: verify the S-mode translated store landed. */
    li t0, 0x80041008
    ld t1, 0(t0)
    li t2, 0xa1b2c3d4e5f60718
    bne t1, t2, fail

    /* Restore all CSRs touched by this self-test and flush TLB. */
    csrw mstatus, s3
    csrw satp, s4
    csrw mtvec, s5
    csrw mepc, s6
    sfence.vma
    .option pop

    /* Reuse one indirect site with alternating targets, no RAS link. */
    la a0, even
    la a1, odd
    li a2, 64
    li a3, 0
indirect:
    andi a4, a2, 1
    beqz a4, 1f
    mv a5, a1
    j 2f
1:  mv a5, a0
2:  jr a5
even:
    bnez a4, fail
    addi a3, a3, 1
    j next
odd:
    beqz a4, fail
    addi a3, a3, 2
next:
    addi a2, a2, -1
    bnez a2, indirect
    li a4, 96
    bne a3, a4, fail
    .macro chk r, v
    li t6, \v
    bne \r, t6, fail
    .endm

    /* Single-cycle Zbb min/max and dependent forwarding. */
    .option push
    .option arch, +zbb
    li t0, -1
    li t1, 1
    min t2, t0, t1
    max t3, t2, t1
    minu t4, t0, t3
    maxu t5, t4, t0
    bne t2, t0, fail
    bne t3, t1, fail
    bne t4, t1, fail
    bne t5, t0, fail
    .option pop

    /* H1: SLT/SLTU, immediate and branch boundary checks. */
    li t0, -1
    li t1, 1
    slt t2, t0, t1
    chk t2, 1
    sltu t2, t0, t1
    chk t2, 0
    slt t2, t1, t0
    chk t2, 0
    sltu t2, t1, t0
    chk t2, 1
    li t0, 0x8000000000000000
    li t1, 0x7fffffffffffffff
    slt t2, t0, t1
    chk t2, 1
    sltu t2, t0, t1
    chk t2, 0
    slt t2, t1, t0
    chk t2, 0
    sltu t2, t1, t0
    chk t2, 1
    li t0, 0x8000000000000000
    li t1, 0x8000000000000001
    slt t2, t0, t1
    chk t2, 1
    sltu t2, t0, t1
    chk t2, 1
    li t0, 0x00000000ffffffff
    li t1, 0x0000000100000000
    sltu t2, t0, t1
    chk t2, 1
    slt t2, t0, t1
    chk t2, 1
    sltu t2, t1, t0
    chk t2, 0
    li t0, 0x8000000000000000
    slt t2, t0, t0
    chk t2, 0
    sltu t2, t0, t0
    chk t2, 0
    li t0, -2
    slti t2, t0, -1
    chk t2, 1
    sltiu t2, zero, 1
    chk t2, 1
    sltiu t2, zero, -1
    chk t2, 1
    li t0, 0x8000000000000000
    li t1, 0
    blt t0, t1, h_blt_ok
    j fail
h_blt_ok:
    bge t0, t1, fail
    bltu t0, t1, fail
    bgeu t0, t1, h_bgeu_ok
    j fail
h_bgeu_ok:
    li t0, -1
    li t1, 1
    blt t0, t1, h_blt2_ok
    j fail
h_blt2_ok:
    bgeu t0, t1, h_bgeu2_ok
    j fail
h_bgeu2_ok:

    /* K1: DIV/REM signed, unsigned, zero, overflow and W variants. */
    li t0, -7
    li t1, 3
    div t2, t0, t1
    chk t2, -2
    rem t3, t0, t1
    chk t3, -1
    li t0, 7
    li t1, -3
    div t2, t0, t1
    chk t2, -2
    rem t3, t0, t1
    chk t3, 1
    li t0, -7
    li t1, -3
    div t2, t0, t1
    chk t2, 2
    rem t3, t0, t1
    chk t3, -1
    li t0, -1
    li t1, 3
    divu t2, t0, t1
    chk t2, 0x5555555555555555
    remu t3, t0, t1
    chk t3, 0
    li t0, 0x8000000000000000
    divu t2, t0, t1
    chk t2, 0x2aaaaaaaaaaaaaaa
    remu t3, t0, t1
    chk t3, 2
    li t1, -1
    divu t2, t0, t1
    chk t2, 0
    remu t3, t0, t1
    chk t3, 0x8000000000000000
    div t2, t0, t1
    chk t2, 0x8000000000000000
    rem t3, t0, t1
    chk t3, 0
    li t0, 0x123456789abcdef0
    li t1, 0
    div t2, t0, t1
    chk t2, -1
    rem t3, t0, t1
    chk t3, 0x123456789abcdef0
    divu t2, t0, t1
    chk t2, -1
    remu t3, t0, t1
    chk t3, 0x123456789abcdef0
    li t0, 0x12345678fffffff9
    li t1, 0xabcdef0100000003
    divw t2, t0, t1
    chk t2, -2
    remw t3, t0, t1
    chk t3, -1
    divuw t2, t0, t1
    chk t2, 0x55555553
    remuw t3, t0, t1
    chk t3, 0
    li t0, 0xdeadbeef80000000
    li t1, 0x1111111100000002
    divw t2, t0, t1
    chk t2, 0xffffffffc0000000
    divuw t2, t0, t1
    chk t2, 0x40000000
    li t1, 0x00000000ffffffff
    divw t2, t0, t1
    chk t2, 0xffffffff80000000
    remw t3, t0, t1
    chk t3, 0
    divuw t2, t0, t1
    chk t2, 0
    remuw t3, t0, t1
    chk t3, 0xffffffff80000000
    li t0, 0x1234567880000012
    li t1, 0
    divw t2, t0, t1
    chk t2, -1
    remw t3, t0, t1
    chk t3, 0xffffffff80000012
    divuw t2, t0, t1
    chk t2, -1
    remuw t3, t0, t1
    chk t3, 0xffffffff80000012
    li t0, 0x12345678ffffffff
    li t1, 0x9abc000000000001
    divuw t2, t0, t1
    chk t2, -1
    remuw t3, t0, t1
    chk t3, 0

    /* K2: MUL/MULH/MULHSU/MULHU sign, low/high and MULW checks. */
    li t0, -1
    li t1, -1
    mul t2, t0, t1
    chk t2, 1
    mulh t2, t0, t1
    chk t2, 0
    mulhsu t2, t0, t1
    chk t2, -1
    mulhu t2, t0, t1
    chk t2, -2
    li t1, 2
    mul t2, t0, t1
    chk t2, -2
    mulh t2, t0, t1
    chk t2, -1
    mulhsu t2, t0, t1
    chk t2, -1
    mulhu t2, t0, t1
    chk t2, 1
    li t0, 0x8000000000000000
    li t1, -1
    mul t2, t0, t1
    chk t2, 0x8000000000000000
    mulh t2, t0, t1
    chk t2, 0
    mulhsu t2, t0, t1
    chk t2, 0x8000000000000000
    mulhu t2, t0, t1
    chk t2, 0x7fffffffffffffff
    li t1, 0x8000000000000000
    mul t2, t0, t1
    chk t2, 0
    mulh t2, t0, t1
    chk t2, 0x4000000000000000
    mulhsu t2, t0, t1
    chk t2, 0xc000000000000000
    mulhu t2, t0, t1
    chk t2, 0x4000000000000000
    li t0, 0x7fffffffffffffff
    li t1, 0x7fffffffffffffff
    mul t2, t0, t1
    chk t2, 1
    mulh t2, t0, t1
    chk t2, 0x3fffffffffffffff
    mulhsu t2, t0, t1
    chk t2, 0x3fffffffffffffff
    mulhu t2, t0, t1
    chk t2, 0x3fffffffffffffff
    li t0, 0x123456789abcdef0
    li t1, 0xfedcba9876543210
    mul t2, t0, t1
    chk t2, 0x236d88fe5618cf00
    mulh t2, t0, t1
    chk t2, 0xffeb49923cc09532
    mulhsu t2, t0, t1
    chk t2, 0x121fa00ad77d7422
    mulhu t2, t0, t1
    chk t2, 0x121fa00ad77d7422
    li t0, 0x12345678ffffffff
    li t1, 0x9abc000000000002
    mulw t2, t0, t1
    chk t2, -2
    li t0, 0x000000007fffffff
    li t1, 0x000000007fffffff
    mulw t2, t0, t1
    chk t2, 1

    /* Dependent and interleaved MUL/DIV/REM operations. */
    li t0, 1000
    li t1, 7
    div t2, t0, t1
    rem t3, t0, t1
    mul t4, t0, t1
    mul t5, t2, t3
    chk t2, 142
    chk t3, 6
    chk t4, 7000
    chk t5, 852
    li t0, 0x100000000
    li t1, 3
    divu t2, t0, t1
    addi t3, zero, 5
    remu t4, t0, t1
    mul t5, t2, t1
    add t5, t5, t4
    bne t5, t0, fail
    chk t3, 5
    li t0, 1000
    li t1, 7
    div t2, t0, t1
    rem t3, t0, t1
    mul t4, t2, t2
    divu t5, t4, t3
    chk t2, 142
    chk t3, 6
    chk t4, 20164
    chk t5, 3360
    remu t2, t4, t3
    chk t2, 4
    li t0, 1234567
    li t1, 89
    mul t0, t0, t1
    divu t1, t0, t1
    remu t2, t0, t1
    chk t0, 109876463
    chk t1, 1234567
    chk t2, 0
    li t0, -1
    li t1, 7
    sh1add t2,t0,t1
    li t3,5
    bne t2,t3,fail
    sh2add t2,t0,t1
    li t3,3
    bne t2,t3,fail
    sh3add t2,t0,t1
    bne t2,t0,fail
    .macro uw op, val
    \op t2,t0,t1
    li t3,\val
    bne t2,t3,fail
    .endm
    uw add.uw, 0x100000006
    uw sh1add.uw, 0x200000005
    uw sh2add.uw, 0x400000003
    uw sh3add.uw, 0x7ffffffff
    slli.uw t2,t0,31
    li t3,0x7fffffff80000000
    bne t2,t3,fail
    slli.uw t2,t0,63
    li t3,0x8000000000000000
    bne t2,t3,fail

    li s2,0x80010000
    li t0,0x80000000ffffffff
    sd t0,0(s2)
    lb t1,7(s2)
    li t2,-128
    bne t1,t2,fail
    lhu t1,6(s2)
    li t2,32768
    bne t1,t2,fail
    lwu t1,0(s2)
    li t2,0xffffffff
    bne t1,t2,fail
    fence rw,rw
    addi t0,s2,4
    li t1,1
    amoadd.w.aqrl t2,t1,(t0)
    li t3,-2147483648
    bne t2,t3,fail
    amoadd.w.aqrl t2,t1,(s2)
    li t3,-1
    bne t2,t3,fail
    amoswap.d.aqrl t2,t1,(s2)
    li t3,0x8000000100000000
    bne t2,t3,fail
1:  lr.d t2,(s2)
    bne t2,t1,fail
    sc.d t3,zero,(s2)
    bnez t3,1b
    ld t2,0(s2)
    bnez t2,fail

    /* 40 dirty lines mapping to the same set, then reload in reverse. */
    li t0,4096
    li t1,40
    mv t2,s2
2:  sd t2,0(t2)
    not t3,t2
    sd t3,8(t2)
    add t2,t2,t0
    addi t1,t1,-1
    bnez t1,2b
    fence rw,rw
3:  sub t2,t2,t0
    ld t3,0(t2)
    ld t4,8(t2)
    bne t3,t2,fail
    not t3,t3
    bne t4,t3,fail
    bne t2,s2,3b
    li t0,0xa55a5a
    sw t0,16(s0)
    li t0,79
    sb t0,0(s1)
4:  j 4b
check_link:
    bne t0,ra,fail
    ret
    .balign 4
priv_trap_handler:
    .option push
    .option arch, +zicsr
    csrr t1, mcause
    li t0, 13                     /* load page fault */
    bne t1, t0, priv_check_store
    csrr t1, mepc
    la t0, priv_user_load
    bne t1, t0, fail
    csrr t1, mtval
    li t0, 0x80400008
    bne t1, t0, fail
    la t0, priv_user_fault_ok
    csrw mepc, t0
    mret
priv_check_store:
    li t0, 15                     /* store page fault */
    bne t1, t0, priv_check_ecall
    csrr t1, mepc
    la t0, priv_sum_store
    bne t1, t0, fail
    csrr t1, mtval
    li t0, 0x80401000
    bne t1, t0, fail
    la t0, priv_sum_fault_ok
    csrw mepc, t0
    mret
priv_check_ecall:
    li t0, 9                      /* environment call from S-mode */
    bne t1, t0, fail
    csrr t0, mepc
    addi t0, t0, 4
    csrw mepc, t0
    li t1, 0x1800
    csrc mstatus, t1
    csrs mstatus, t1              /* return to M-mode */
    mret
    .option pop
fail:
    li t0,0xbad000
    sw t0,16(s0)
    j fail
