/* Native RV64GCB+Zicond ET_EXEC linker script for FFFF-OS M3 AOT Runner.
 * Sits cleanly at 0x0040_0000, well below AOT_GUEST_BASE (0x1000_0000) and AOT_CODE_BASE (0x4000_0000).
 */
OUTPUT_ARCH(riscv)
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5); /* R | X */
    rodata PT_LOAD FLAGS(4); /* R */
    data   PT_LOAD FLAGS(6); /* R | W */
}

SECTIONS
{
    . = 0x0000000000400000;

    .text : ALIGN(4096) {
        KEEP(*(.text.entry))
        . = ALIGN(16);
        PROVIDE(__start_aot_memory = .);
        KEEP(*(aot_memory))
        PROVIDE(__stop_aot_memory = .);
        *(.text .text.*)
    } :text

    . = ALIGN(4096);
    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    } :rodata

    . = ALIGN(4096);
    .data : ALIGN(4096) {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } :data

    .bss (NOLOAD) : ALIGN(16) {
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.eh_frame*)
        *(.comment)
        *(.note*)
    }
}
