/* osiris-kernel/link-x86_64.x */
ENTRY(_start)

SECTIONS {
    . = 0x20000;

    .header : { KEEP(*(.header)) }

    . = ALIGN(512);   /* сектор 0 .bin = заголовок + нули; код со следующего */

    .text   : { *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data   : { *(.data .data.*) }
    .eh_frame_hdr : { *(.eh_frame_hdr) }
    .eh_frame     : { *(.eh_frame) }
    .got    : { *(.got .got.*) }   /* выбрасывать нельзя: там живые указатели */

    .bss : {
        __bss_start = .;
        *(.bss .bss.*)
        . = ALIGN(4);
        __bss_end = .;
    }
}