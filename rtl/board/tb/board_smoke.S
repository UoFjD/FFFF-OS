/* RV64 JTAG smoke image. No OS, stack, Flash writes or PHY reconfiguration.
 * The host sends 0x55 IPv4 broadcasts via tools/rmii_traffic.py. For each
 * matching frame send one numbered UDP probe (tools/rmii_receive.py).
 * In simulation the MAC is wired back to itself; verify one full round trip. */
.section .text
.global _start
_start:
    li s0, 0x10020000
    li s1, 0x10010000
    li s2, 0x10000000
    li s3, 0x10011000
    li s4, 0x10011800
    li s5, 0
    li s6, 0x0200bff8
    li s7, 0xbad001
    sw s7, 16(s0)
    lw t0, 0(s0)
    li t1, 0x46464631
    bne t0, t1, fail
    ld t0, 0(s6)
    ld t1, 0(s6)
    bgeu t0, t1, fail
    li t0, 2
    sw t0, 0(s1)
    fence iorw,iorw
#ifndef RMII_SIM
    li s7, 0xbad002
    li a0, 2
    call read_phy
    li t0, 7
    bne a0, t0, fail
    li a0, 3
    call read_phy
    li t0, 0xc0f1
    bne a0, t0, fail
    li s7, 0xbad003
    /* Autonegotiation can still be running when VIO releases the CPU.
       Allow five seconds using the board-reported mtime frequency. */
    lwu s8, 8(s0)
    slli t0, s8, 2
    add s8, s8, t0
    ld s9, 0(s6)
wait_link:
    li a0, 1
    call read_phy
    li a0, 1
    call read_phy
    andi t0, a0, 4
    bnez t0, link_up
    ld t1, 0(s6)
    sub t1, t1, s9
    bltu t1, s8, wait_link
    j fail
link_up:
    li t0, 0x00feed
    sw t0, 16(s0)
    la a0, ready
    call puts
#else
    j send
#endif
poll:
    lw t0, 4(s1)
    andi t0, t0, 8
    beqz t0, poll
    lw t0, 0x24(s1)
    slli t0, t0, 50
    srli t0, t0, 50
#ifdef RMII_SIM
    li s7, 0xbad004
    li t1, 60
    bne t0, t1, fail
    la t1, frame
    li t2, 0
compare:
    add t3, s4, t2
    ld t4, 0(t3)
    ld t5, 0(t1)
    bne t4, t5, fail
    addi t1, t1, 8
    addi t2, t2, 8
    li t3, 56
    bltu t2, t3, compare
    lwu t4, 56(s4)
    li t5, 0xffff0000
    bne t4, t5, fail
    j success
#else
    li t1, 106
    beq t0, t1, check
    li t1, 554
    beq t0, t1, check
    li t1, 1514
    bne t0, t1, discard
check:
    // UDP source 44551, destination 44552 at bytes 34..37.
    ld t1, 32(s4)
    slli t1, t1, 16
    srli t1, t1, 32
    li t2, 0x08ae07ae
    bne t1, t2, discard
    ld t1, 48(s4)
    li t2, 0x5555555555555555
    bne t1, t2, discard
    add t0, t0, s4
    ld t1, -10(t0)
    bne t1, t2, fail
    li t0, 1
    sw t0, 0x28(s1)
    j send
discard:
    li t0, 1
    sw t0, 0x28(s1)
    j poll
#endif
send:
    lw t0, 4(s1)
    andi t0, t0, 16
    beqz t0, send
    la t0, frame
    li t1, 0
copy:
    ld t2, 0(t0)
    add t3, s3, t1
    sd t2, 0(t3)
    addi t0, t0, 8
    addi t1, t1, 8
    li t2, 56
    bltu t1, t2, copy
    not t0, s5
    slli t0, t0, 16
    or t0, t0, s5
    sd t0, 56(s3)
    li t0, 60
    sw t0, 0x18(s1)
    li t0, 1
    fence iorw,iorw
    sw t0, 0x20(s1)
    fence iorw,iorw
    addi s5, s5, 1
    sw s5, 16(s0)
    li t0, 1200
    bltu s5, t0, poll
success:
    li t0, 0xa55a5a
    sw t0, 16(s0)
    la a0, passed
    call puts
halt:
    j halt
fail:
    sw s7, 16(s0)
    la a0, failed
    call puts
    j halt
read_phy:
    slli a0, a0, 5
    li t0, 0x801
    or a0, a0, t0
    sw a0, 0x30(s1)
    fence iorw,iorw
    li t1, 100000
1:
    lw t0, 0x30(s1)
    bgez t0, 2f
    addi t1, t1, -1
    bnez t1, 1b
    j fail
2:
    lwu a0, 0x34(s1)
    ret
puts:
    lbu t0, 0(a0)
    beqz t0, 2f
1:
    lbu t1, 5(s2)
    andi t1, t1, 32
    beqz t1, 1b
    sb t0, 0(s2)
    addi a0, a0, 1
    j puts
2:
    ret
.balign 8
frame:
    .quad 0x4602024d7f5e0001, 0x0045000802004646
    .quad 0x1101004000002e00, 0xffef02004d0a6f32
    .quad 0x1a0009ae08ae024d, 0x4f2d464646467346, 0x3476504956492d53
ready:  .asciz "BOARD PHY1 0007C0F1 READY\r\n"
passed: .asciz "OK BOARD RMII\r\n"
failed: .asciz "FAIL BOARD\r\n"
