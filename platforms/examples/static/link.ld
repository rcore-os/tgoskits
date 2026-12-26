ENTRY(_start)

SECTIONS {
    . = 0x40200000;
    _skernel = .;
    .text : {
        _stext = .;
        KEEP(*(.text.boot))
        *(.text .text.*)
        _etext = .;
    }
    ASSERT(_etext <= 0x40400000, "static virt text exceeds its reserved image range")
    . = 0x40400000;
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.* .sdata .sdata.*) }
    .exception_table : ALIGN(16) {
        _ex_table_start = .;
        KEEP(*(__ex_table))
        _ex_table_end = .;
        . = ALIGN(16);
        _nofault_ex_table_start = .;
        KEEP(*(__nofault_ex_table))
        _nofault_ex_table_end = .;
    }
    .init_array : ALIGN(8) {
        __init_array_start = .;
        KEEP(*(.init_array .init_array.*))
        __init_array_end = .;
    }
    .percpu.init : ALIGN(8) {
        __PERCPU_INIT_START = .;
        KEEP(*(.percpu.init))
        __PERCPU_INIT_END = .;
    }
    .percpu.align : ALIGN(8) {
        __PERCPU_ALIGN_START = .;
        KEEP(*(.percpu.align))
        __PERCPU_ALIGN_END = .;
        __PERCPU_TEMPLATE_ALIGN_START = .;
        __PERCPU_TEMPLATE_ALIGN_END = . + MAX(64, ALIGNOF(.percpu.template));
    }
    . = ALIGN(MAX(64, ALIGNOF(.percpu.template)));
    .percpu.template : {
        KEEP(*(.percpu.template.header))
        *(SORT_BY_NAME(.percpu.template.storage*))
        KEEP(*(.percpu.template.end))
    }
    ASSERT(__CPU_LOCAL_AREA_PREFIX == ADDR(.percpu.template), "invalid CPU-local template prefix")
    ASSERT(__CPU_LOCAL_TEMPLATE_END + 1 == ADDR(.percpu.template) + SIZEOF(.percpu.template),
           "invalid CPU-local template end")
    .bss (NOLOAD) : ALIGN(16) {
        _sbss = .;
        *(.bss .bss.* .sbss .sbss.* COMMON)
        . = ALIGN(16);
        _ebss = .;
    }
    .boot_stack (NOLOAD) : ALIGN(16) {
        _boot_stack = .;
        . += 64K;
        _boot_stack_top = .;
    }
    . = ALIGN(4096);
    _ekernel = .;
}
