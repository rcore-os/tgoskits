use core::arch::naked_asm;

use crate::arch::entry::kernel_entry;

const FLAG_LE: usize = 0b0;
const FLAG_PAGE_SIZE_4K: usize = 0b10;
const FLAG_ANY_MEM: usize = 0b1000;

#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".head.text")]
/// The Linux boot image header and, for EFI builds, the PE/COFF headers.
///
/// # Safety
/// Direct boot must enter at the image base with the FDT address in `x0`.
pub unsafe extern "C" fn _head() -> ! {
    naked_asm!(
        // code0/code1
        ".if {efi}",
        // This instruction starts with the DOS signature and leaves x0 intact.
        "add x13, x18, #0x16",
        ".else",
        "nop",
        ".endif",
        "bl {entry}",
        // text_offset
        ".quad 0",
        // image_size, including BSS and the boot stack, as Linux arm64 expects
        ".quad __kernel_code_end - _head",
        // flags
        ".quad {flags}",
        // Reserved fields
        ".quad 0",
        ".quad 0",
        ".quad 0",
        // magic - yes 0x644d5241 is the same as ASCII string "ARM\x64"
        ".ascii \"ARM\\x64\"",
        ".if {efi}",
        ".long __aarch64_pe_header - _head",
        ".global __aarch64_pe_header",
        ".hidden __aarch64_pe_header",
        "__aarch64_pe_header:",
        ".ascii \"PE\\0\\0\"",

        // COFF file header.
        ".short 0xaa64, 2", // AArch64, two sections
        ".long 0, 0, 0",   // Timestamp and COFF symbol table
        ".short 2f - 1f, 0x206", // Optional header size and file characteristics

        "1:",
        // PE32+ optional header.
        ".short 0x20b",
        ".byte 0, 0", // Linker version
        ".long _kernel_text_size, _kernel_rsize, _kernel_bss_size",
        ".long efi_pe_entry - _head, _stext - _head",
        ".quad 0", // The EFI entry applies the image relocations.
        ".long PAGE_SIZE, PECOFF_FILE_ALIGN",
        ".short 0, 0, 0, 0, 0, 0", // OS, image and subsystem versions
        ".long 0, _kernel_asize, _stext - _head, 0",
        ".short 10, 0", // EFI application subsystem and DLL characteristics
        ".quad 0, 0, 0, 0", // Stack and heap sizes
        ".long 0, 6", // Loader flags and data directory count
        ".quad 0, 0, 0, 0, 0, 0",

        "2:",
        // Section RVAs match their file offsets. The data section includes BSS.
        ".ascii \".text\\0\\0\\0\"",
        ".long _kernel_text_size, _stext - _head, _kernel_text_size, _stext - _head",
        ".long 0, 0, 0, 0x60000020", // No relocations or line numbers, RX code
        ".ascii \".data\\0\\0\\0\"",
        ".long _kernel_vsize, _etext - _head, _kernel_rsize, _etext - _head",
        ".long 0, 0, 0, 0xc0000040", // No relocations or line numbers, RW data
        ".else",
        ".long 0",
        ".endif",
        flags = const FLAG_LE | FLAG_PAGE_SIZE_4K | FLAG_ANY_MEM,
        entry = sym kernel_entry,
        efi = const cfg!(efi) as u8,
    )
}
