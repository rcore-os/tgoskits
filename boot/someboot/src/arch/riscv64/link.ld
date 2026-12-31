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
        KEEP(*(.kexec.entry))
        /* The EFI receiver is selected by its ELF symbol at runtime. */
        KEEP(*(.text.efi_pe_entry))
    }
${ld_text}
${ld_rodata}
    .kexec.note : ALIGN(4) {
        KEEP(*(.kexec.note))
    }
${ld_data}
${ld_rela_dyn}
    .dynsym : ALIGN(8) {
        *(.dynsym)
    }
    .gnu.hash : ALIGN(8) {
        *(.gnu.hash)
    }
    .hash : ALIGN(8) {
        *(.hash)
    }
    .dynstr : ALIGN(1) {
        *(.dynstr)
    }
    .eh_frame_hdr : ALIGN(4) {
        *(.eh_frame_hdr)
    }
_kexec_entry_offset = ABSOLUTE(_kexec_entry - VM_LOAD_ADDRESS);

${ld_bss}

    /DISCARD/ : {
        *(.eh_frame)
        *(.note .note.*)
        *(.comment)
    }
}
