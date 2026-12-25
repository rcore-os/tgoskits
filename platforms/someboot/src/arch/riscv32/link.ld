/* The RV32 target may run from small internal SRAM; 32 KiB is reserved for
 * the early boot stack and the per-CPU boot stack copy. */
STACK_SIZE = 0x8000;
${ld_defaults}
VM_LOAD_ADDRESS = ${kernel_load_vaddr};

OUTPUT_ARCH(riscv)
ENTRY(_head)

SECTIONS
{
    . = VM_LOAD_ADDRESS;
    .head.text : {
        KEEP(*(.head.text))
        KEEP(*(.text._head))
    }
${ld_text}
${ld_rodata}
${ld_data}
    PROVIDE(__global_pointer$ = _sdata + 0x800);
${ld_bss}

    .got : { *(.got .got.*) }
    .dynamic : { *(.dynamic) }
    .interp : { *(.interp) }
    .dynsym : { *(.dynsym) }
    .dynstr : { *(.dynstr) }
    .hash : { *(.hash .gnu.hash) }
    .rel.dyn : { *(.rel.dyn) }
    .rela.dyn : { *(.rela.dyn) }
    .rel.plt : { *(.rel.plt) }
    .rela.plt : { *(.rela.plt) }
    .plt : { *(.plt .plt.*) }
    .igot.plt : { *(.igot.plt) }
    ASSERT(SIZEOF(.dynamic) + SIZEOF(.interp) + SIZEOF(.dynsym) +
           SIZEOF(.dynstr) + SIZEOF(.hash) + SIZEOF(.rel.dyn) +
           SIZEOF(.rela.dyn) + SIZEOF(.rel.plt) + SIZEOF(.rela.plt) +
           SIZEOF(.plt) + SIZEOF(.igot.plt) == 0,
           "RV32 static image must not require a dynamic loader")

    /DISCARD/ : {
        *(.eh_frame .eh_frame_hdr)
        *(.note .note.*)
        *(.comment)
    }
}
