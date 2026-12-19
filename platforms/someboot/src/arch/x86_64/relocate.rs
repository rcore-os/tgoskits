#![allow(dead_code)]

use super::{addrspace::KERNEL_BASE, head::_head};

const R_X86_64_RELATIVE: u32 = 8;

unsafe extern "C" {
    fn __rela_dyn_begin();
    fn __rela_dyn_end();
}

/// Applies x86_64 relative relocations to the loaded kernel image.
///
/// Panics if the linker relocation table is malformed.
pub fn relocate() {
    assert!(try_relocate(), "invalid kernel relocation table");
}

pub fn reset() {
    unsafe {
        crate::elf::reset(
            sym_addr!(__rela_dyn_begin) as _,
            sym_addr!(__rela_dyn_end) as _,
            R_X86_64_RELATIVE,
        );
    }
}

fn get_load_offset() -> i128 {
    sym_addr!(_head) as i128 - KERNEL_BASE as i128
}

pub(crate) extern "sysv64" fn try_relocate() -> bool {
    unsafe extern "C" {
        fn _srodata();
        fn __cpu0_stack();
    }

    // SAFETY: RIP-relative linker bounds describe this live image and its
    // writable data/RELRO, before the final kernel protections are installed.
    unsafe {
        crate::elf::apply_reloc(
            get_load_offset(),
            sym_addr!(__rela_dyn_begin) as _,
            sym_addr!(__rela_dyn_end) as _,
            R_X86_64_RELATIVE,
            sym_addr!(_srodata)..sym_addr!(__cpu0_stack),
        )
    }
}
