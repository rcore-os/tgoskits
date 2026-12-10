PECOFF_FILE_ALIGN = 0x200;

${ld_defaults}
VM_LOAD_ADDRESS = ${kernel_load_vaddr};

OUTPUT_ARCH(aarch64)
ENTRY(_head)
PHDRS {
	text PT_LOAD FLAGS(7);	/* RWX */
${tls_phdr}
	note PT_NOTE FLAGS(4);	/* R__ */
	dynamic PT_DYNAMIC FLAGS(6);	/* RW_ */
}

SECTIONS
{
    . = VM_LOAD_ADDRESS;
    .head.text : ALIGN(4) {
        KEEP(*(.head.text))
        KEEP(*(.kexec.entry))
    }
${ld_text}
${ld_rodata}
${ld_data}
${ld_rela_dyn}
    .dynamic : ALIGN(8) {
        *(.dynamic)
    } :dynamic
    .dynsym : ALIGN(8) {
        *(.dynsym)
    } :dynamic
    .dynstr : ALIGN(1) {
        *(.dynstr)
    } :dynamic
    .hash : ALIGN(8) {
        *(.hash)
    } :dynamic
    .gnu.hash : ALIGN(8) {
        *(.gnu.hash)
    } :dynamic

    .init_array : ALIGN(8) {
        __init_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
        __init_array_end = .;
    }

_kexec_entry_offset = ABSOLUTE(_kexec_entry - VM_LOAD_ADDRESS);

    .kexec.note : ALIGN(4) {
        KEEP(*(.kexec.note))
    } :text :note
${ld_bss}

${ld_debug}
    _kernel_entry = ABSOLUTE(kernel_entry & 0xffffffffffff);
    _kernel_asize = ABSOLUTE(_end   - _head);
    _kernel_fsize = ABSOLUTE(_edata - _head);
    _kernel_vsize = ABSOLUTE(_end   - _etext);
    _kernel_rsize = ABSOLUTE(_edata - _etext);
    _kernel_text_size = ABSOLUTE(_etext - _stext);
    _kernel_bss_size = ABSOLUTE(_end - _edata);
    ASSERT(!DEFINED(__aarch64_pe_header) || (_kernel_rsize % PECOFF_FILE_ALIGN == 0),
           "AArch64 PE data must be file-aligned")
    .gptab.sdata : {
        *(.gptab.data)
        *(.gptab.sdata)
    }
    .gptab.sbss : {
        *(.gptab.bss)
        *(.gptab.sbss)
    }
${ld_discard_exit}
${ld_discard_dynamic}
}
