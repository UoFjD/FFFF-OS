ENTRY(_start)
SECTIONS {
    . = 0x100000;
    .text : { *(.text) }
    .driver : { *(.driver) }
    .rodata : { *(.rodata) }
    . = ALIGN(0x1000);
    .data : { *(.data) }
    .bss : { *(.bss) }
}
