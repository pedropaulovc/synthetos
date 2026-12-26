ENTRY(_start)
PHDRS { text PT_LOAD FLAGS(5); rodata PT_LOAD FLAGS(4); data PT_LOAD FLAGS(6); }
SECTIONS
{
    . = 0x200000;
    __image_start = .;
    .boot   : { KEEP(*(.multiboot2)) KEEP(*(.text.boot)) } :text
    .text   : ALIGN(4096) { *(.text .text.*) } :text
    .rodata : ALIGN(4096) { *(.rodata .rodata.*) } :rodata
    .data   : ALIGN(4096) { *(.data .data.*) *(.got .got.*) } :data
    .bss    : ALIGN(4096) { *(.bss .bss.*) *(COMMON) } :data
    . = ALIGN(4096);
    __image_end = .;
    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note*) }
}
