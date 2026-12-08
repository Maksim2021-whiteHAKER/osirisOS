/* bootloader/linker.ld */

ENTRY(_start)

SECTIONS {
    . = 0x7C00;  // Традиционный адрес загрузчика
    .header : {
        KEEP(*(.header))    /* --gc-sections её не тронет */
    }
    .text : { *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.*) }
    .bss  : { *(.bss .bss.*) *(COMMON) }
}