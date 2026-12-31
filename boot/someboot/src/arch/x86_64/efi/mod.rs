//! x86_64 firmware entry and relocation trampoline.

use core::{arch::naked_asm, ffi::c_void, ptr::NonNull};

use efi_boot::payload::boot_entropy;
use uefi::{Handle, Status};
use x86::controlregs::{Cr4, cr4};

mod transition;
pub(crate) use transition::Transition;

use crate::{
    ArchTrait,
    source::efi::{
        entry::{
            begin_firmware, discard_firmware_boot, prepare_firmware_boot,
            remember_firmware_metadata,
        },
        exit::exit_boot_services,
    },
};

/// Enters the System V kernel from x64 EFI, preserving the firmware return context.
///
/// # Safety
/// Firmware must supply its live image handle, system table and an EFI ABI stack.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text")]
pub(super) unsafe extern "efiapi" fn __x86_64_efi_pe_entry(
    _image: Handle,
    _table: *const c_void,
) -> Status {
    naked_asm!(
        include_str!("entry.S"),
        relocate = sym super::relocate::try_relocate,
        entry = sym efi_pe_entry_main,
        load_error = const Status::LOAD_ERROR.0,
    );
}

/// # Safety
/// The ABI trampoline must relocate the kernel and pass the live EFI arguments.
unsafe extern "C" fn efi_pe_entry_main(image: Handle, system_table: *const c_void) -> Status {
    let Some(system) = NonNull::new(system_table.cast_mut().cast()) else {
        return Status::INVALID_PARAMETER;
    };
    // SAFETY: EFI enters at CPL0. The transition borrows a non-null,
    // identity-mapped PML4 and the kernel also requires four-level paging.
    if unsafe { cr4() }.contains(Cr4::CR4_ENABLE_LA57) || super::trap::current_cr3().as_usize() == 0
    {
        return Status::UNSUPPORTED;
    }
    // SAFETY: the trampoline preserved the live arguments and firmware stack.
    let boot = unsafe { begin_firmware(system, image) };
    // SAFETY: the boot context owns the firmware's native record.
    if let Err(status) =
        unsafe { remember_firmware_metadata(&boot) }.and_then(|()| prepare_firmware_boot(&boot))
    {
        discard_firmware_boot(&boot);
        return status;
    }

    crate::entry::prepare_primary(super::entry::primary_info(), boot_entropy(&boot));
    println!("Exiting UEFI boot services...");
    let runtime = match exit_boot_services(boot) {
        Ok(runtime) => runtime,
        Err((boot, status)) => {
            discard_firmware_boot(&boot);
            return status;
        }
    };
    // SAFETY: only the boot CPU is running, still on the firmware identity map.
    let plan = unsafe { transition::convert(runtime) };
    crate::source::efi::entry::save_primary_plan(plan);

    // SAFETY: the EFI handoff is complete and the native continuation can
    // switch to the kernel's own address space.
    if unsafe { super::Arch::efi_enter_kernel(system_table) } {
        Status::SUCCESS
    } else {
        unreachable!()
    }
}
