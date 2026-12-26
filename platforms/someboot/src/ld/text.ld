    . = ALIGN(PAGE_SIZE);
    _stext = .;
    .text : {
        . = ALIGN(64);
        *(.text.early_trap)
        *(.text .text.*)
        *(.init.text)
        *(.fixup)
        *(.gnu.warning)
    } ${text_output}
