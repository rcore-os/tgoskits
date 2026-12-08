OUTPUT_ARCH(riscv)
ENTRY(_start)
__hp_sram_start = 0x2f000000;
__hp_sram_end = 0x2f080000;
__rom_workspace = 0x2f070000;

/* Flash virtual addresses are mapped by the ESP-IDF second-stage bootloader. */
__image_start = __hp_sram_start + 4K;
MEMORY {
    SRAM (rwx) : ORIGIN = __image_start, LENGTH = __rom_workspace - __image_start
    FLASH (rx) : ORIGIN = 0x40000000, LENGTH = 4M
}
ASSERT(__image_start < __rom_workspace && __rom_workspace < __hp_sram_end, "invalid HP SRAM layout")

SECTIONS {
    /* Filled from the application's Cargo metadata before elf2image. */
    .app_descriptor 0x40000020 : {
        _srodata = .;
        BYTE(0)
        . += 255;
    } > FLASH
    .flash.rodata : {
        *(.srodata .srodata.* .rodata .rodata.*)
        _erodata = .;
    } > FLASH
    .text 0x40100100 : {
        _stext = .; *(.text .text.* .init.text) _etext = .;
    } > FLASH
    .entry ORIGIN(SRAM) : { _skernel = .; KEEP(*(.head.text)) } > SRAM
    .data : {
        _sdata = .; PROVIDE(__global_pointer$ = . + 0x800);
        *(.sdata .sdata.* .data .data.* .got .got.*)
        . = ALIGN(4); __init_array_start = .; KEEP(*(.init_array .init_array.*)) __init_array_end = .;
        _edata = .;
    } > SRAM
    .tdata : ALIGN(16) {
        _stdata = .; *(.tdata .tdata.* .gnu.linkonce.td.*) _etdata = .;
    } > SRAM
    .tbss (NOLOAD) : {
        *(.tbss .tbss.* .gnu.linkonce.tb.*) _etbss = .;
    } > SRAM
    ASSERT(ALIGNOF(.tdata) <= 16 && ALIGNOF(.tbss) <= 16, "TLS exceeds runtime alignment")
    .bss (NOLOAD) : ALIGN(4) {
        _sbss = .; __bss_start = .;
        *(.sbss .sbss.* .bss .bss.* COMMON)
        . = ALIGN(4);
        __bss_end = .; _ebss = .;
    } > SRAM
    .percpu.init : ALIGN(8) { __PERCPU_INIT_START = .; KEEP(*(.percpu.init)) __PERCPU_INIT_END = .; } > SRAM
    .percpu.align : ALIGN(8) {
        __PERCPU_ALIGN_START = .; KEEP(*(.percpu.align)) __PERCPU_ALIGN_END = .;
        __PERCPU_TEMPLATE_ALIGN_START = .;
        __PERCPU_TEMPLATE_ALIGN_END = . + MAX(64, ALIGNOF(.percpu.template));
    } > SRAM
    .percpu.template : ALIGN(64) {
        KEEP(*(.percpu.template.header)) *(SORT_BY_NAME(.percpu.template.storage*)) KEEP(*(.percpu.template.end))
    } > SRAM
    .percpu.runtime (NOLOAD) : ALIGN(4096) {
        __percpu_base = .; . += SIZEOF(.percpu.template); . = ALIGN(4096); __percpu_end = .;
    } > SRAM
    .drivers : ALIGN(8) { __sdriver_register = .; KEEP(*(.driver.register)) __edriver_register = .; } > SRAM
    .stack (NOLOAD) : ALIGN(16) { __stack_bottom = .; . += 65536; __stack_top = .; } > SRAM
    . = ALIGN(4096); _ekernel = .; __heap_start = .;
    ASSERT(__heap_start < ORIGIN(SRAM) + LENGTH(SRAM), "kernel leaves no free HP SRAM")
    ASSERT(__CPU_LOCAL_AREA_PREFIX == ADDR(.percpu.template), "per-CPU header must be first")
    ASSERT(__CPU_LOCAL_TEMPLATE_END + 1 == ADDR(.percpu.template) + SIZEOF(.percpu.template), "per-CPU end sentinel must be last")
    /DISCARD/ : { *(.eh_frame*) }
}

/* ESP32-S31 ECO0 ROM function table, esp32s31.rom.ld. */
uart_tx_one_char = 0x2f800054;

software_reset = 0x2f800094;
