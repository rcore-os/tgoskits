use core::ffi::c_void;

use super::head::_head;
use crate::entry::PrimaryCpuInitInfo;

unsafe extern "C" {
    fn __kernel_code_end();
}

#[unsafe(no_mangle)]
pub extern "C" fn kernel_entry(
    efi_boot: usize,
    _cmdline: *const u8,
    _systemtable: *const c_void,
) -> ! {
    // Clearing .bss here would discard the firmware handoff state before
    // ExitBootServices.
    if efi_boot == 0 {
        clear_bss();
    }

    let kernel_code_start_lma = sym_addr!(_head);
    let kernel_code_end_lma = sym_addr!(__kernel_code_end);

    let info = PrimaryCpuInitInfo {
        kernel_start: kernel_code_start_lma.into(),
        kernel_end: kernel_code_end_lma.into(),
        kernel_start_link: crate::consts::VM_LOAD_ADDRESS.into(),
    };

    if efi_boot == 0 {
        crate::entry::prepare_primary(info, None);
    } else {
        crate::efi_stub::prepare_efi_primary(info);
    }
    ax_cpu::interrupt::disable_irqs();
    crate::entry::finish_primary();

    super::paging::enable_mmu()
}

pub(crate) fn mmu_entry() -> ! {
    super::trap::setup();
    super::trap::init_local();
    crate::prime_entry()
}

/// # Safety
/// The x86 AP trampoline must enter once on the target CPU with its mapped
/// stack, paging enabled, and local IRQs masked. `arg` is the physical address
/// of that CPU's finalized boot record.
pub(crate) unsafe extern "C" fn _secondary_entry(arg: usize) -> ! {
    // SAFETY: the trampoline provides the secondary boot context and record.
    unsafe { crate::entry::secondary_entry(arg) }
}

fn clear_bss() {
    unsafe extern "C" {
        static mut __bss_start: u8;
        static mut __bss_stop: u8;
    }

    let start = core::ptr::addr_of_mut!(__bss_start);
    let end = core::ptr::addr_of_mut!(__bss_stop);
    let len = end as usize - start as usize;
    unsafe {
        core::ptr::write_bytes(start, 0, len);
    }
}
