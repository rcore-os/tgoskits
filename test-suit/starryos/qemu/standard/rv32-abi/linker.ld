ENTRY(_start)
PHDRS
{
    image PT_LOAD FILEHDR PHDRS FLAGS(5);
}
SECTIONS
{
    . = 0x10000;
    .text : { *(.text .text.*) *(.rodata .rodata.*) } :image
    /DISCARD/ : { *(.riscv.attributes) *(.comment) *(.note*) }
}
