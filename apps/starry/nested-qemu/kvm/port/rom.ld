OUTPUT_FORMAT(elf32-i386)
SECTIONS {
    . = 0xf0000;
    .text : { KEEP(*(.boot)) *(.text*) *(.rodata*) }
    .data 0x10000 : AT(ADDR(.text) + SIZEOF(.text)) {
      __data_start = .; *(.data*)
    }
    __data_size = SIZEOF(.data);
    __data_rom = LOADADDR(.data);
    .bss (NOLOAD) : { __bss_start = .; *(.bss*) *(COMMON) }
    __bss_size = SIZEOF(.bss);
    ASSERT(. < 0x70000, "kernel exceeds RAM")
    .reset 0xffff0 : AT(0xffff0) { KEEP(*(.reset)) . = 16; }
    /DISCARD/ : { *(.comment*) *(.eh_frame*) *(.note*) }
}
