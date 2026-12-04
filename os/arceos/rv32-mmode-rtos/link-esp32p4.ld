/* ESP32-P4 HP L2MEM (768 KB SRAM at 0x4FF0_0000, no MMU, M-mode). */
OUTPUT_ARCH(riscv)
ENTRY(_start)

MEMORY {
    HP_L2MEM (rwx) : ORIGIN = 0x4FF00000, LENGTH = 768K
}

SECTIONS {
    .text : ALIGN(4) {
        *(.text.init)
        . = ALIGN(64);
        *(.text.trap)
        *(.text .text.*)
    } > HP_L2MEM

    .rodata : ALIGN(4) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    } > HP_L2MEM

    .data : ALIGN(4) {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } > HP_L2MEM

    .bss (NOLOAD) : ALIGN(4) {
        __bss_start = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        . = ALIGN(4);
        __bss_end = .;
    } > HP_L2MEM

    . = ALIGN(16);
    _boot_stack_bottom = .;
    . += 16K;
    _boot_stack_top = .;
}
