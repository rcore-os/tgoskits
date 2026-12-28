use core::arch::naked_asm;

use efi_boot::pe::{
    IMAGE_DOS_SIGNATURE, IMAGE_FILE_DEBUG_STRIPPED, IMAGE_FILE_EXECUTABLE_IMAGE,
    IMAGE_FILE_LINE_NUMS_STRIPPED, IMAGE_FILE_MACHINE_AMD64, IMAGE_NT_SIGNATURE,
    IMAGE_SUBSYSTEM_EFI_APPLICATION, LINUX_EFISTUB_MAJOR_VERSION, LINUX_EFISTUB_MINOR_VERSION,
    LINUX_PE_MAGIC,
};

use super::{addrspace::KERNEL_BASE, efi::__x86_64_efi_pe_entry};

#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".head.text.000.header")]
pub unsafe extern "C" fn _head() {
    naked_asm!(
        ".word {dos_signature}",
        ".org 0x8",
        ".quad _kernel_entry",
        ".quad _kernel_asize",
        ".quad {phys_link_kaddr}",
        ".org 0x38",
        ".long {linux_pe_magic}",
        ".long 4f - _head",
        "4:",
        ".long {image_nt_signature}",
        ".short {file_machine}",
        ".short 2",
        ".long 0",
        ".long 0",
        ".long 0",
        ".short 2f - 1f",
        ".short {flags}",
        "1:",
        ".short 0x20b",
        ".byte 0x02",
        ".byte 0x14",
        ".long _kernel_code_size",
        ".long _kernel_rsize",
        ".long _kernel_bss_size",
        ".long {efi_pe_entry} - _head",
        ".long _kernel_text_offset",
        ".quad 0",
        ".long PAGE_SIZE",
        ".long PECOFF_FILE_ALIGN",
        ".short 0",
        ".short 0",
        ".short {major_image_version}",
        ".short {minor_image_version}",
        ".short 0",
        ".short 0",
        ".long 0",
        ".long _kernel_image_size",
        ".long _kernel_text_offset",
        ".long 0",
        ".short {image_subsystem}",
        ".short 0",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        ".long 0",
        ".long (2f - .) / 8",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        ".quad 0",
        "2:",
        ".ascii \".text\\0\\0\\0\"",
        ".long _kernel_code_size",
        ".long _kernel_text_offset",
        ".long _kernel_code_size",
        ".long _kernel_text_offset",
        ".long 0",
        ".long 0",
        ".short 0",
        ".short 0",
        ".long 0x60000020",
        ".ascii \".data\\0\\0\\0\"",
        ".long _kernel_vsize",
        ".long _etext - _head",
        ".long _kernel_rsize",
        ".long _etext - _head",
        ".long 0",
        ".long 0",
        ".short 0",
        ".short 0",
        ".long 0xc0000040",
        dos_signature = const IMAGE_DOS_SIGNATURE,
        phys_link_kaddr = const crate::consts::KERNEL_LOAD_ADDRESS,
        linux_pe_magic = const LINUX_PE_MAGIC,
        image_nt_signature = const IMAGE_NT_SIGNATURE,
        file_machine = const IMAGE_FILE_MACHINE_AMD64,
        flags = const IMAGE_FILE_DEBUG_STRIPPED
            | IMAGE_FILE_EXECUTABLE_IMAGE
            | IMAGE_FILE_LINE_NUMS_STRIPPED,
        major_image_version = const LINUX_EFISTUB_MAJOR_VERSION,
        minor_image_version = const LINUX_EFISTUB_MINOR_VERSION,
        efi_pe_entry = sym __x86_64_efi_pe_entry,
        image_subsystem = const IMAGE_SUBSYSTEM_EFI_APPLICATION,
    )
}

/// Position-independent raw-image entry before any Rust execution.
///
/// Cold entry and the exported `x86_64_warm_entry` alias share one RIP-relative
/// relocation loop, apply `R_X86_64_RELATIVE`, and clear DF before entering
/// Rust. Cold entry clears the warm arguments; warm entry preserves SysV RDI/RSI
/// for the Rust receiver, which rejects a null record without a cold fallback.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".head.text.100.raw_entry")]
pub unsafe extern "C" fn x86_64_raw_entry() -> ! {
    naked_asm!(
        // Cold boot starts at x86_64_raw_entry and clears every warm argument.
        "xor edi, edi",
        "xor esi, esi",
        "xor edx, edx",
        "jmp 5f",
        // Warm boot enters at the exported alias inside the same function so
        // the relocation loop below stays single-copy.
        ".globl x86_64_warm_entry",
        ".type x86_64_warm_entry, @function",
        ".set x86_64_warm_entry, .",
        "mov edx, 1",
        "5:",
        "lea r8, [rip + {head}]",
        "mov r9, {linked_base}",
        "sub r8, r9",
        "lea r9, [rip + __rela_dyn_begin]",
        "lea r10, [rip + __rela_dyn_end]",
        "2:",
        "cmp r9, r10",
        "jae 4f",
        "mov eax, dword ptr [r9 + 8]",
        "cmp eax, {relative_relocation}",
        "jne 3f",
        "mov rax, qword ptr [r9]",
        "add rax, r8",
        "mov rcx, qword ptr [r9 + 16]",
        "add rcx, r8",
        "mov qword ptr [rax], rcx",
        "3:",
        "add r9, 24",
        "jmp 2b",
        "4:",
        "cld",
        "test edx, edx",
        "jnz {warm_entry}",
        "jmp {rust_entry}",
        ".size x86_64_warm_entry, . - x86_64_warm_entry",
        head = sym _head,
        linked_base = const KERNEL_BASE,
        relative_relocation = const 8_u32,
        rust_entry = sym super::entry::kernel_entry,
        warm_entry = sym super::entry::x86_64_warm_entry_rust,
    )
}
