PECOFF_FILE_ALIGN = 0x200;

${ld_defaults}
VM_LOAD_ADDRESS = ${kernel_load_vaddr};
KERNEL_LOAD_ADDRESS = ${kernel_load_paddr};

OUTPUT_ARCH(i386:x86-64)
ENTRY(x86_64_raw_entry)
EXTERN(x86_64_warm_entry)
PHDRS {
    text PT_LOAD FLAGS(7);
    note PT_NOTE FLAGS(4);
    dynamic PT_DYNAMIC FLAGS(6);
${tls_phdr}
}

SECTIONS
{
    . = VM_LOAD_ADDRESS;
    .head.text : {
        KEEP(*(.head.text.000.header))
        KEEP(*(.head.text))
        KEEP(*(SORT_BY_NAME(.head.text.*)))
    }
${ld_text}
${ld_rodata}
${ld_data}
    /* Local experiment: post-EBS v4 HandoffRecord in RDI, ACPI 2 RSDP in RSI.
       Keep note format v1; the last word identifies this private receiver ABI. */
    .note.someboot (TYPE = SHT_NOTE) : ALIGN(4) {
        LONG(9) LONG(24) LONG(0x53544b58)
        LONG(0x656d6f53) LONG(0x746f6f62) LONG(0)
        LONG(0x4b455843) SHORT(1) SHORT(24) SHORT(62) SHORT(1)
        QUAD(ABSOLUTE(x86_64_warm_entry - VM_LOAD_ADDRESS))
        LONG(0x80000004)
    } :text :note
    .dynamic : ALIGN(8) { *(.dynamic) } :text :dynamic
    .dynsym : ALIGN(8) { *(.dynsym) } :text
    .dynstr : ALIGN(1) { *(.dynstr) } :text
    .gnu.hash : ALIGN(8) { *(.gnu.hash) } :text
    .hash : ALIGN(8) { *(.hash) } :text
${ld_rela_dyn}
${ld_bss}

${ld_debug}
    _kernel_entry = ABSOLUTE(KERNEL_LOAD_ADDRESS + (x86_64_raw_entry - _head));
    _kernel_asize = ABSOLUTE(_end - _head);
    _kernel_fsize = ABSOLUTE(_edata - _head);
    _kernel_vsize = ABSOLUTE(_end - _etext);
    _kernel_rsize = ABSOLUTE(_edata - _etext);
    _kernel_code_size = ABSOLUTE(_etext - _stext);
    _kernel_bss_size = ABSOLUTE(_kernel_vsize - _kernel_rsize);
    _kernel_text_offset = ABSOLUTE(_stext - _head);
    _kernel_image_size = ABSOLUTE(_end - _head);
${ld_discard_exit}
${ld_discard_dynamic}
}
