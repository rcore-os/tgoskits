ENTRY(_start)
PHDRS
{
    image PT_LOAD FILEHDR PHDRS FLAGS(5);
}
SECTIONS
{
    . = 0x10000;
    .text : {
        *(.text.entry)
        *(.text .text.*)
        *(.rodata .rodata.*)
    } :image
    .data : {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } :image
    .bss : {
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
    } :image
    /DISCARD/ : {
        *(.riscv.attributes)
        *(.comment)
        *(.note*)
    }
}
