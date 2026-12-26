OUTPUT_ARCH(riscv)
ENTRY(_head)
PAGE_SIZE = 0x1000;
STACK_SIZE = 0x2000;
SECTIONS {
    . = 0x4ff40000;
    _stext = .;
    .head.text : { KEEP(*(.head.text)) }
    .text : { . = ALIGN(4); *(.text.early_trap) *(.text .text.*) _etext = .; }
    .rodata ALIGN(8) : { *(.rodata .rodata.* .srodata .srodata.*) }
    .data : { *(.data .data.* .sdata .sdata.*) }
    PROVIDE(__global_pointer$ = . + 0x800);
    .bss (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.* .sbss .sbss.* COMMON)
        . = ALIGN(16);
        __cpu0_stack = .;
        . += 0x2000;
        __cpu0_stack_top = .;
    }
    __bss_stop = .;
    __kernel_code_end = .;
    ASSERT(__kernel_code_end <= 0x50000000, "ESP32-P4 RAM image exceeds experimental range")
    /DISCARD/ : { *(.eh_frame .eh_frame_hdr .comment) }
}
