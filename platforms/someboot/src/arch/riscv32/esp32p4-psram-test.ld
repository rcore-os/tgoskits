OUTPUT_ARCH(riscv)
ENTRY(_head)
PAGE_SIZE = 0x1000;
STACK_SIZE = 0x3000;
SECTIONS {
    . = 0x4ff80000;
    _stext = .;
    .head.text : { KEEP(*(.head.text)) }
    .text : {
        . = ALIGN(64);
        *(.text.early_trap)
        *(.text .text.*)
        *(.rodata .rodata.* .srodata .srodata.*)
        _etext = .;
    }
    .data : { *(.data .data.* .sdata .sdata.*) }
    PROVIDE(__global_pointer$ = . + 0x800);
    .bss (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.* .sbss .sbss.* COMMON)
        . = ALIGN(16);
        __cpu0_stack = .;
        . += STACK_SIZE;
        __cpu0_stack_top = .;
    }
    __bss_stop = .;
    __kernel_code_end = .;
    ASSERT(__kernel_code_end <= 0x4ffadfc0, "ESP32-P4 PSRAM test exceeds app SRAM")
    /DISCARD/ : { *(.eh_frame .eh_frame_hdr .comment) }
}
