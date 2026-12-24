//! Pure-physical M-mode firmware (`_start`, PMP probe, delegation, CLINT MTIP, S-ecall,
//! M->S synthetic trap injection) and S-mode Sv39 bootstrap trampoline.
//!
//! All code and data in this module live in `.mboot` (VMA == LMA starting at `RESET_VECTOR`),
//! guaranteeing M-mode never references high-half virtual addresses when MMU translation is off.

use core::arch::global_asm;

use crate::bsp;

global_asm!(
    r#"
.section .text.mboot.entry, "ax"
.globl _start
.balign 4
_start:
    # Mask interrupts and reset mstatus (MIE=0, SIE=0, FS=0, MPRV=0)
    csrw mstatus, zero
    csrw mie, zero
    csrw mip, zero

    # Park any secondary hart (single-core v1)
    csrr t0, mhartid
    bnez t0, .Lm_park_hart

    # Preserve boot arguments across init
    mv s0, a0       # s0 = hartid
    mv s1, a1       # s1 = raw boot arg (QEMU DTB pa or FFBI pa or 0)

    # Zero .mboot.bss (physical range)
    la t0, _mboot_bss_start
    la t1, _mboot_bss_end
1:
    bgeu t0, t1, 2f
    sd zero, 0(t0)
    addi t0, t0, 8
    j 1b
2:
    # Zero high-half kernel .bss via its physical LMA symbols
    la t0, _kernel_bss_pa_start
    la t1, _kernel_bss_pa_end
3:
    bgeu t0, t1, 4f
    sd zero, 0(t0)
    addi t0, t0, 8
    j 3b
4:
    # Initialize M-mode scratch context and M-mode stack
    la t0, _m_ctx
    la t1, _m_stack_top
    sd t1, 256(t0)          # M_CTX[32] = m_stack_top
    mv sp, t1
    csrw mscratch, t0

    # Detect platform_id for M-mode shutdown path (1 = QEMU virt, 2 = MinisysSoC)
    li t2, {PLATFORM_MINISYS}
    beqz s1, .Lcheck_fixed_bootinfo
    andi t3, s1, 3
    bnez t3, .Lcheck_fixed_bootinfo
    li t4, {DDR_BASE}
    bltu s1, t4, .Lcheck_fixed_bootinfo
    li t5, {DDR_END}
    bgeu s1, t5, .Lcheck_fixed_bootinfo

    lwu t3, 0(s1)
    li t4, {DTB_MAGIC_LE}
    beq t3, t4, .Lis_qemu
    li t4, {BOOTINFO_MAGIC}
    beq t3, t4, .Lread_ffbi_s1
    j .Lcheck_fixed_bootinfo

.Lis_qemu:
    li t2, {PLATFORM_QEMU}
    j .Lstore_platform

.Lread_ffbi_s1:
    lwu t2, 12(s1)
    j .Lstore_platform

.Lcheck_fixed_bootinfo:
    li t4, {BOOTINFO_PA}
    lwu t3, 0(t4)
    li t5, {BOOTINFO_MAGIC}
    bne t3, t5, .Lstore_platform
    lwu t2, 12(t4)

.Lstore_platform:
    sd t2, 264(t0)          # M_CTX[33] = platform_id

    # ------------------------------------------------------------------
    # SPEC §2.5 #1: Safe PMP probe (QEMU requires PMP; NaxRiscv omits it)
    # ------------------------------------------------------------------
    la t0, _pmp_probe_trap
    csrw mtvec, t0          # Direct mode (bits [1:0] == 0)
    li s2, 1                # s2 = pmp_supported (cleared by _pmp_probe_trap on illegal insn)

    li t0, -1
    srli t0, t0, 10         # 0x003F_FFFF_FFFF_FFFF (full 56-bit NAPOT)
    csrw pmpaddr0, t0
    li t0, 0x1F             # A=NAPOT (3<<3) | X | W | R
    csrw pmpcfg0, t0

    # Restore formal M-mode trap vector (Direct mode)
    la t0, m_trap_entry
    csrw mtvec, t0
    sfence.vma zero, zero

    # ------------------------------------------------------------------
    # SPEC §2.5 #2 & #5: Counters & Delegation
    # ------------------------------------------------------------------
    li t0, 0x7              # CY | TM | IR
    csrw mcounteren, t0
    csrw scounteren, t0

    # medeleg: [0 IAM, 3 BP, 8 U-ecall, 12 IPF, 13 LPF, 15 SPF] = 0xB109
    # Bit 9 (S-ecall) is intentionally NOT delegated.
    # Bits 1, 2, 4, 5, 6, 7 are NOT delegated (handled via M->S synthetic injection).
    li t0, 0xB109
    csrw medeleg, t0

    # mideleg: [1 SSIP, 5 STIP, 9 SEIP] = 0x0222
    li t0, 0x0222
    csrw mideleg, t0

    # Silence CLINT timer initially (mtimecmp = u64::MAX)
    li t0, {CLINT_MTIMECMP_PA}
    li t1, -1
    sd t1, 0(t0)
    fence iorw, iorw

    # Ensure bare translation before entering S-mode bootstrap
    csrw satp, zero
    sfence.vma zero, zero

    # Prepare mstatus: MPP = S (01 << 11 = 0x800), MPIE = 0, MIE = 0, FS = 0, MPRV = 0
    li t0, 0x800
    csrw mstatus, t0

    la t0, _s_boot_entry
    csrw mepc, t0

    mv a0, s0               # hartid
    mv a1, s1               # raw boot arg
    mv a2, s2               # pmp_supported
    mret

.Lm_park_hart:
    wfi
    j .Lm_park_hart

# ----------------------------------------------------------------------
# Temporary M-mode trap handler during PMP CSR probe
# ----------------------------------------------------------------------
.section .text.mboot, "ax"
.balign 4
_pmp_probe_trap:
    li s2, 0                # Record PMP unavailable
    csrr t6, mepc
    addi t6, t6, 4          # Skip 4-byte faulting CSRW instruction
    csrw mepc, t6
    mret

# ----------------------------------------------------------------------
# Formal M-mode trap handler (Direct mode, runs strictly in physical space)
# ----------------------------------------------------------------------
.globl m_trap_entry
.balign 4
m_trap_entry:
    csrrw t0, mscratch, t0  # t0 = &_m_ctx, mscratch = saved_t0
    sd x1,    1*8(t0)
    sd x2,    2*8(t0)
    sd x3,    3*8(t0)
    sd x4,    4*8(t0)
    sd x6,    6*8(t0)
    sd x7,    7*8(t0)
    sd x8,    8*8(t0)
    sd x9,    9*8(t0)
    sd x10,  10*8(t0)
    sd x11,  11*8(t0)
    sd x12,  12*8(t0)
    sd x13,  13*8(t0)
    sd x14,  14*8(t0)
    sd x15,  15*8(t0)
    sd x16,  16*8(t0)
    sd x17,  17*8(t0)
    sd x18,  18*8(t0)
    sd x19,  19*8(t0)
    sd x20,  20*8(t0)
    sd x21,  21*8(t0)
    sd x22,  22*8(t0)
    sd x23,  23*8(t0)
    sd x24,  24*8(t0)
    sd x25,  25*8(t0)
    sd x26,  26*8(t0)
    sd x27,  27*8(t0)
    sd x28,  28*8(t0)
    sd x29,  29*8(t0)
    sd x30,  30*8(t0)
    sd x31,  31*8(t0)
    csrr t1, mscratch
    sd t1,    5*8(t0)
    csrw mscratch, t0       # Keep mscratch = &_m_ctx
    ld sp,  256(t0)         # Switch to dedicated M-mode stack

    csrr t1, mcause
    bltz t1, .Lm_handle_irq

    # Synchronous exception: check for S-ecall (cause == 9)
    li t2, 4
    beq t1, t2, .Lm_try_misaligned
    li t2, 6
    beq t1, t2, .Lm_try_misaligned
    sd zero, 40*8(t0)       # Clear software LR/SC reservation on other traps
    li t2, 9
    beq t1, t2, .Lm_handle_secall
    j .Lm_inject_original

.Lm_try_misaligned:
    # Misaligned load/store/AMO from U-mode: call the Rust emulator in .text.mboot.
    csrr t2, mstatus
    srli t3, t2, 11
    andi t3, t3, 3
    bnez t3, .Lm_fatal_trap
    mv a0, t0               # &_m_ctx
    mv a1, t1               # mcause
    csrr a2, mepc
    csrr a3, mtval
    call m_misaligned_emulate
    csrr t0, mscratch
    li t2, 1
    beq a0, t2, .Lm_misaligned_emulated
    li t2, 2
    beq a0, t2, .Lm_pf_inject
    j .Lm_inject_original

.Lm_misaligned_emulated:
    ld t2, 36*8(t0)
    csrw mepc, t2
    j .Lm_trap_exit

.Lm_pf_inject:
    # Emulator needs a page fault handled by S-mode: sepc unchanged, inject cause/stval.
    csrr t2, mstatus
    srli t3, t2, 11
    andi t3, t3, 3
    bnez t3, .Lm_fatal_trap
    ld t3, 36*8(t0)
    csrw sepc, t3
    ld t3, 37*8(t0)
    csrw scause, t3
    ld t3, 38*8(t0)
    csrw stval, t3
    j .Lm_inject_common

.Lm_inject_original:
    # Non-delegated exception (causes 1, 2, 4, 5, 6, 7, ...):
    # Check previous privilege mode (mstatus.MPP = bits 12:11).
    csrr t2, mstatus
    srli t3, t2, 11
    andi t3, t3, 3
    bnez t3, .Lm_fatal_trap # From S-mode or M-mode -> fatal panic

    # ------------------------------------------------------------------
    # SPEC §2.5 #6: Standard RISC-V M->S synthetic trap injection (from U-mode)
    # NEVER uses mstatus.MPRV = 1.
    # ------------------------------------------------------------------
    csrr t3, mepc
    csrw sepc, t3
    csrr t3, mcause
    csrw scause, t3
    csrr t3, mtval
    csrw stval, t3

.Lm_inject_common:
    ld t3, 272(t0)
    addi t3, t3, 1
    sd t3, 272(t0)          # Increment m_inject_count

    # Update mstatus:
    #   SPP  (bit 8)     = 0 (came from U-mode)
    #   SPIE (bit 5)     = old SIE (bit 1)
    #   SIE  (bit 1)     = 0
    #   MPP  (bits 12:11)= 01 (S-mode)
    #   MPIE (bit 7)     = 1
    andi t3, t2, 2          # t3 = old SIE
    li t4, ~0x1922
    and t2, t2, t4
    beqz t3, 1f
    ori t2, t2, 0x20        # SPIE = 1
1:
    li t4, 0x880            # MPP = S (0x800) | MPIE = 1 (0x80)
    or t2, t2, t4
    csrw mstatus, t2

    # Redirect mepc to stvec (Direct mode base)
    csrr t3, stvec
    andi t3, t3, -4
    csrw mepc, t3
    j .Lm_trap_exit

.Lm_handle_irq:
    sd zero, 40*8(t0)       # Clear software LR/SC reservation on interrupts
    slli t2, t1, 1
    srli t2, t2, 1          # Clear interrupt bit 63
    li t3, 7                # IRQ_M_TIMER (MTIP)
    bne t2, t3, .Lm_fatal_trap

    # Suppress MTIP re-entry and forward STIP to S-mode
    li t2, {CLINT_MTIMECMP_PA}
    li t3, -1
    sd t3, 0(t2)
    fence iorw, iorw
    li t2, 1 << 7           # MTIE
    csrc mie, t2
    li t2, 1 << 5           # STIP
    csrs mip, t2
    j .Lm_trap_exit

.Lm_handle_secall:
    # Verify caller was S-mode (MPP == 1)
    csrr t2, mstatus
    srli t3, t2, 11
    andi t3, t3, 3
    li t4, 1
    bne t3, t4, .Lm_fatal_trap

    ld t2, 17*8(t0)         # a7 = service ID
    ld t3, 10*8(t0)         # a0 = arg0

    beqz t2, .Lmcall_set_timer
    li t4, 1
    beq t2, t4, .Lmcall_putchar
    li t4, 2
    beq t2, t4, .Lmcall_shutdown

    # Unknown S-ecall ID -> return -1
    li t4, -1
    sd t4, 10*8(t0)
    j .Lmcall_ret

.Lmcall_set_timer:
    li t4, {CLINT_MTIMECMP_PA}
    sd t3, 0(t4)            # Single 64-bit write to mtimecmp
    fence iorw, iorw
    li t4, 1 << 5           # Clear pending STIP
    csrc mip, t4
    li t4, 1 << 7           # Re-enable MTIE
    csrs mie, t4
    sd zero, 10*8(t0)
    j .Lmcall_ret

.Lmcall_putchar:
    mv a0, t3
    call _m_uart_putc
    sd zero, 10*8(t0)
    j .Lmcall_ret

.Lmcall_shutdown:
    mv a0, t3
    j _m_shutdown

.Lmcall_ret:
    csrr t4, mepc
    addi t4, t4, 4          # Skip 4-byte ecall instruction
    csrw mepc, t4
    j .Lm_trap_exit

.Lm_trap_exit:
    csrr t0, mscratch
    ld x1,    1*8(t0)
    ld x2,    2*8(t0)
    ld x3,    3*8(t0)
    ld x4,    4*8(t0)
    ld x6,    6*8(t0)
    ld x7,    7*8(t0)
    ld x8,    8*8(t0)
    ld x9,    9*8(t0)
    ld x10,  10*8(t0)
    ld x11,  11*8(t0)
    ld x12,  12*8(t0)
    ld x13,  13*8(t0)
    ld x14,  14*8(t0)
    ld x15,  15*8(t0)
    ld x16,  16*8(t0)
    ld x17,  17*8(t0)
    ld x18,  18*8(t0)
    ld x19,  19*8(t0)
    ld x20,  20*8(t0)
    ld x21,  21*8(t0)
    ld x22,  22*8(t0)
    ld x23,  23*8(t0)
    ld x24,  24*8(t0)
    ld x25,  25*8(t0)
    ld x26,  26*8(t0)
    ld x27,  27*8(t0)
    ld x28,  28*8(t0)
    ld x29,  29*8(t0)
    ld x30,  30*8(t0)
    ld x31,  31*8(t0)
    ld x5,    5*8(t0)       # Restore t0 last
    mret

# ----------------------------------------------------------------------
# Fatal M-mode or S-mode unrecoverable trap: print diagnostic and halt
# ----------------------------------------------------------------------
.Lm_fatal_trap:
    la a0, _m_panic_hdr
    call _m_uart_puts
    csrr a0, mcause
    call _m_uart_hex64
    la a0, _m_panic_mepc
    call _m_uart_puts
    csrr a0, mepc
    call _m_uart_hex64
    la a0, _m_panic_mtval
    call _m_uart_puts
    csrr a0, mtval
    call _m_uart_hex64
    la a0, _m_panic_mstatus
    call _m_uart_puts
    csrr a0, mstatus
    call _m_uart_hex64
    li a0, 10               # '\n'
    call _m_uart_putc
    li a0, 1
    j _m_shutdown

# Shutdown: a0 = exit code (0 = pass, non-zero = fail)
_m_shutdown:
    la t0, _m_ctx
    ld t1, 264(t0)          # platform_id
    li t2, {PLATFORM_QEMU}
    bne t1, t2, .Lshutdown_minisys

    li t3, {QEMU_FINISHER_PA}
    beqz a0, 1f
    slli t4, a0, 16
    li t5, {QEMU_FINISHER_FAIL}
    or t4, t4, t5
    sw t4, 0(t3)
    j .Lhalt_loop
1:
    li t4, {QEMU_FINISHER_PASS}
    sw t4, 0(t3)
    j .Lhalt_loop

.Lshutdown_minisys:
    li t3, {SYSCTRL_LED_PA}
    sw a0, 0(t3)
.Lhalt_loop:
    csrw mie, zero
    wfi
    j .Lhalt_loop

# Tiny bounded M-mode physical UART helpers (clobber t1..t4, preserve s* & ra)
_m_uart_putc:
    li t1, {UART_BASE}
    li t2, 100000           # Bounded spin to prevent deadlock if UART unconnected
1:
    lbu t3, 5(t1)           # LSR
    andi t3, t3, 0x20       # THRE
    bnez t3, 2f
    addi t2, t2, -1
    bnez t2, 1b
    ret
2:
    sb a0, 0(t1)            # THR
    ret

_m_uart_puts:
    addi sp, sp, -16
    sd ra, 8(sp)
    sd s0, 0(sp)
    mv s0, a0
1:
    lbu a0, 0(s0)
    beqz a0, 2f
    call _m_uart_putc
    addi s0, s0, 1
    j 1b
2:
    ld s0, 0(sp)
    ld ra, 8(sp)
    addi sp, sp, 16
    ret

_m_uart_hex64:
    addi sp, sp, -24
    sd ra, 16(sp)
    sd s0, 8(sp)
    sd s1, 0(sp)
    mv s0, a0
    li s1, 60
1:
    srl a0, s0, s1
    andi a0, a0, 0xF
    li t1, 10
    bltu a0, t1, 2f
    addi a0, a0, ('a' - 10)
    j 3f
2:
    addi a0, a0, '0'
3:
    call _m_uart_putc
    addi s1, s1, -4
    bgez s1, 1b
    ld s1, 0(sp)
    ld s0, 8(sp)
    ld ra, 16(sp)
    addi sp, sp, 24
    ret

# ----------------------------------------------------------------------
# S-mode physical bootstrap trampoline -> enables Sv39 & jumps to high-half
# Entry args: a0 = hartid, a1 = raw_boot_arg, a2 = pmp_supported
# ----------------------------------------------------------------------
.balign 4
_s_boot_entry:
    li t0, 0x7
    csrw scounteren, t0

    # Populate 1-page bootstrap Sv39 root table (1 GiB gigapages with A=1, D=1)
    la t0, _boot_sv39_root

    # vpn2[2]   (0x0000_0000_8000_0000 -> PA 0x8000_0000, RWXAD) temporary identity map
    li t1, 0x200000CF
    sd t1, 2*8(t0)

    # Upper half of page table starts at +2048 (entry 256)
    li t2, 2048
    add t2, t0, t2

    # vpn2[256] (0xFFFF_FFC0_0000_0000 -> PA 0x0000_0000, RWAD) linear MMIO direct map
    li t1, 0x000000C7
    sd t1, 0(t2)

    # vpn2[258] (0xFFFF_FFC0_8000_0000 -> PA 0x8000_0000, RWAD) linear DDR3 direct map
    li t1, 0x200000C7
    sd t1, 16(t2)

    # vpn2[510] (0xFFFF_FFFF_8000_0000 -> PA 0x8000_0000, RWXAD) high-half kernel map
    li t1, 0x200000CF
    sd t1, 2032(t2)

    # Activate Sv39 (MODE = 8, ASID = 0)
    srli t1, t0, 12
    li t2, 8
    slli t2, t2, 60
    or t1, t1, t2
    csrw satp, t1
    sfence.vma zero, zero

    # Switch to high-half kernel stack & Direct-mode stvec, establish sscratch = 0
    la t3, _high_s_stack_top
    ld sp, 0(t3)
    la t3, _high_s_trap_entry
    ld t4, 0(t3)
    csrw stvec, t4
    csrw sscratch, zero

    # Jump to high-half Rust entry: kernel_main(a0=hartid, a1=raw_arg, a2=pmp_ok, a3=m_ctx_pa)
    la a3, _m_ctx
    la t3, _high_kernel_main
    ld t4, 0(t3)
    jr t4

# ----------------------------------------------------------------------
# Physical M-boot read-only constants & high-half bridge pointers
# ----------------------------------------------------------------------
.section .rodata.mboot, "a"
.balign 8
_high_kernel_main:
    .quad kernel_main
_high_s_stack_top:
    .quad _s_boot_stack_top
_high_s_trap_entry:
    .quad s_trap_entry

_m_panic_hdr:
    .asciz "[M-PANIC] mcause=0x"
_m_panic_mepc:
    .asciz " mepc=0x"
_m_panic_mtval:
    .asciz " mtval=0x"
_m_panic_mstatus:
    .asciz " mstatus=0x"

# ----------------------------------------------------------------------
# Physical M-boot BSS (M-mode scratch context, M-mode stack, boot Sv39 root)
# ----------------------------------------------------------------------
.section .bss.mboot, "aw", @nobits
.balign 64
.globl _m_ctx
_m_ctx:
    .space 104 * 8          # 0..40 trap/emulation fields, 64..96 FP scratch

.balign 4096
_boot_sv39_root:
    .space 4096

.balign 16
_m_stack_bottom:
    .space 16384
.globl _m_stack_top
_m_stack_top:

# High-half S-mode boot stack (lives in normal high-half .bss)
.section .bss, "aw", @nobits
.balign 16
_s_boot_stack_bottom:
    .space 65536
.globl _s_boot_stack_top
_s_boot_stack_top:
"#,
    DDR_BASE = const bsp::DDR_BASE,
    DDR_END = const (bsp::DDR_BASE + bsp::DDR_SIZE),
    BOOTINFO_PA = const bsp::BOOTINFO_PA,
    BOOTINFO_MAGIC = const bsp::BOOTINFO_MAGIC,
    DTB_MAGIC_LE = const bsp::DTB_MAGIC_LE,
    PLATFORM_QEMU = const bsp::PLATFORM_QEMU_VIRT,
    PLATFORM_MINISYS = const bsp::PLATFORM_MINISYS_SOC,
    CLINT_MTIMECMP_PA = const (bsp::CLINT_BASE + bsp::CLINT_MTIMECMP_OFF),
    UART_BASE = const bsp::UART_BASE,
    QEMU_FINISHER_PA = const bsp::QEMU_TEST_FINISHER_PA,
    QEMU_FINISHER_PASS = const bsp::QEMU_TEST_FINISHER_PASS,
    QEMU_FINISHER_FAIL = const bsp::QEMU_TEST_FINISHER_FAIL,
    SYSCTRL_LED_PA = const (bsp::SYSCTRL_BASE + bsp::SYSCTRL_LED_OFF),
);
