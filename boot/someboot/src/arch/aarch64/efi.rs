//! AArch64 firmware entry, preserving the firmware stack across relocation.

use core::{arch::naked_asm, ffi::c_void, ptr::NonNull};

use efi_boot::{FirmwareBootContext, payload::boot_entropy};
use uefi::{Handle, Status};

use crate::{
    ArchTrait,
    boot_cell::BootCell,
    source::efi::{
        entry::{
            begin_firmware, discard_firmware_boot, finish_firmware_handoff, prepare_firmware_boot,
            remember_firmware_metadata,
        },
        exit::exit_boot_services,
    },
};

static COMPLETED_FIRMWARE_EL: BootCell<Option<u8>> = BootCell::new(None);

pub(super) fn completed_firmware_el() -> Option<u8> {
    *COMPLETED_FIRMWARE_EL
}

#[unsafe(naked)]
#[unsafe(export_name = "efi_pe_entry")]
#[unsafe(link_section = ".text")]
/// # Safety
/// Firmware must provide the EFI arguments and a live, aligned EFI stack.
pub unsafe extern "efiapi" fn efi_pe_entry(
    _image_handle: Handle,
    _system_table: *const c_void,
) -> Status {
    // The Rust entry may read its stack guard through the GOT in its prologue.
    // Relocate before that prologue, while keeping the firmware stack and ABI.
    naked_asm!(
        "stp x0, x1, [sp, #-32]!",
        "str x30, [sp, #16]",
        "bl {relocate}",
        "mov w8, w0",
        "ldr x30, [sp, #16]",
        "ldp x0, x1, [sp], #32",
        "tbz w8, #0, 2f",
        "b {entry}",
        "2:",
        "mov x0, #{load_error}",
        "ret",
        relocate = sym super::relocate::try_apply,
        entry = sym efi_pe_entry_main,
        load_error = const Status::LOAD_ERROR.0,
    );
}

/// # Safety
/// The EFI trampoline must relocate the kernel and preserve its live EFI context.
unsafe extern "C" fn efi_pe_entry_main(image: Handle, system_table: *const c_void) -> Status {
    let Some(system) = NonNull::new(system_table.cast_mut().cast()) else {
        return Status::INVALID_PARAMETER;
    };
    // SAFETY: the trampoline preserved the firmware stack and the supplied
    // EFI entry arguments. This boot CPU owns the live context until exit.
    let boot = unsafe { begin_firmware(system, image) };
    if let Err(status) = prepare_firmware_primary(boot) {
        return status;
    }
    // SAFETY: the handoff is complete and the AArch64 continuation can switch EL.
    if unsafe { super::Arch::efi_enter_kernel(system_table) } {
        Status::SUCCESS
    } else {
        unreachable!()
    }
}

fn prepare_firmware_primary(boot: FirmwareBootContext) -> Result<(), Status> {
    let firmware_el = ax_cpu::registers::current_exception_level();
    println!("UEFI firmware entry at EL{firmware_el}");

    // SAFETY: this boot CPU owns the metadata published in the live EFI table.
    let preparation = match unsafe { remember_firmware_metadata(&boot) } {
        Ok(()) => prepare_firmware_boot(&boot),
        Err(status) => Err(status),
    };
    if let Err(status) = preparation {
        discard_firmware_boot(&boot);
        return Err(status);
    }
    crate::entry::prepare_primary(super::primary_info(), boot_entropy(&boot));

    let level = ax_cpu::registers::current_exception_level();
    assert_eq!(
        level, firmware_el,
        "firmware exception level changed before EBS"
    );
    println!("UEFI ExitBootServices at EL{level}");
    println!("Exiting UEFI boot services...");
    let runtime = match exit_boot_services(boot) {
        Ok(runtime) => runtime,
        Err((boot, status)) => {
            discard_firmware_boot(&boot);
            return Err(status);
        }
    };
    let level = ax_cpu::registers::current_exception_level();
    assert_eq!(
        level, firmware_el,
        "firmware exception level changed during EBS"
    );
    // SAFETY: only the boot CPU records completion before its EL transition.
    unsafe { COMPLETED_FIRMWARE_EL.update(|saved| *saved = Some(level as u8)) };
    let plan = finish_firmware_handoff(runtime);
    crate::source::efi::entry::save_primary_plan(plan);
    Ok(())
}
