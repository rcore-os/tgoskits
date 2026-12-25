//! Shared preparation and completion of native EFI kernel handoff.

#[cfg(target_arch = "loongarch64")]
use core::ffi::c_void;
#[cfg(not(target_arch = "riscv64"))]
use core::ptr::NonNull;

use efi_boot::FirmwareBootContext;
#[cfg(not(target_arch = "riscv64"))]
use uefi::Handle;
use uefi::Status;
#[cfg(not(target_arch = "riscv64"))]
use uefi_raw::table::system::SystemTable;

use super::payload::load_firmware_entry_payload;
#[cfg(not(target_arch = "riscv64"))]
use super::{
    console::setup_console,
    tables::{find_acpi_rsdp, find_fdt},
};

#[cfg(target_arch = "loongarch64")]
static EFI_ENTRY: crate::boot_cell::BootCell<Option<(usize, usize)>> =
    crate::boot_cell::BootCell::new(None);

/// Saves the EFI arguments until the architecture's primary entry consumes them.
///
/// # Safety
/// Only the relocated boot CPU may save arguments, once before entering the kernel.
/// Both firmware arguments must remain valid until the primary entry takes them.
#[cfg(target_arch = "loongarch64")]
pub(crate) unsafe fn save_entry(system: NonNull<SystemTable>, image: Handle) {
    // SAFETY: the relocated boot CPU is the only user of this slot.
    unsafe {
        EFI_ENTRY.update(|slot| *slot = Some((system.as_ptr() as usize, image.as_ptr() as usize)))
    };
}

/// # Safety
/// Only the primary CPU may take the saved arguments, before SMP is started.
#[cfg(target_arch = "loongarch64")]
pub(crate) unsafe fn take_entry() -> (NonNull<SystemTable>, Handle) {
    // SAFETY: the primary CPU consumes the slot before any secondary CPU starts.
    let (system, image) =
        unsafe { EFI_ENTRY.update(Option::take) }.expect("missing EFI entry parameters");
    let system = NonNull::new(system as *mut SystemTable).expect("missing EFI system table");
    // SAFETY: save_entry retains a validated handle until this one-time read.
    let image =
        unsafe { Handle::from_ptr(image as *mut c_void) }.expect("missing EFI image handle");
    (system, image)
}

/// # Safety
/// The boot CPU must uniquely own the supplied EFI context and the firmware
/// execution environment, including its live console and boot services.
#[cfg(not(target_arch = "riscv64"))]
pub(crate) unsafe fn begin_firmware(
    system: NonNull<SystemTable>,
    image: Handle,
) -> FirmwareBootContext {
    // SAFETY: the caller owns the only active firmware context and its console.
    let boot = unsafe { FirmwareBootContext::new(system, image) };
    // SAFETY: the console protocol belongs to the same live EFI table.
    unsafe { setup_console(&boot) };
    boot
}

/// Reads the native EFI record on platforms that require live Boot Services.
///
/// # Safety
/// The EFI table and its handoff record must be live on the boot CPU.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "x86_64"
))]
pub(crate) unsafe fn remember_firmware_metadata(boot: &FirmwareBootContext) -> Result<(), Status> {
    use crate::handoff::{received, source};

    let firmware = boot.tables();
    let services_present = firmware.has_boot_services();
    firmware.with_config_table(|tables| {
        // SAFETY: the entry guarantees the native address and lifetime of the record.
        let record = unsafe { source::read_native_firmware(tables, services_present) }?;
        // SAFETY: only the boot CPU publishes metadata from the validated record.
        unsafe { received::remember(record.and_then(|record| record.metadata())) };
        Ok(())
    })
}

pub(crate) fn prepare_firmware_boot(boot: &FirmwareBootContext) -> Result<(), Status> {
    #[cfg(not(target_arch = "riscv64"))]
    println!("UEFI application started.");
    if cfg!(feature = "boot-display") && (!cfg!(feature = "hv") || cfg!(feature = "host-firmware"))
    {
        crate::display::capture(boot);
    }
    load_firmware_entry_payload(boot).map_err(|error| error.status())?;
    #[cfg(not(target_arch = "riscv64"))]
    {
        // RISC-V discovers and checks its required FDT before staging payloads.
        let firmware = boot.tables();
        find_fdt(&firmware);
        find_acpi_rsdp(&firmware);
    }
    #[cfg(feature = "boot-resources")]
    crate::boot_resources::prepare_static_plan(boot).map_err(|error| {
        use crate::boot_resources::ResourceError;
        match error {
            ResourceError::Firmware(status) => Status(status),
            ResourceError::Capacity => Status::OUT_OF_RESOURCES,
            ResourceError::Unavailable => Status::NOT_FOUND,
            _ => Status::COMPROMISED_DATA,
        }
    })?;
    Ok(())
}

pub(crate) fn discard_firmware_boot(boot: &FirmwareBootContext) {
    super::console::retire_firmware_output();
    super::payload::discard_staged_initramfs(boot);
    #[cfg(feature = "boot-resources")]
    // SAFETY: Boot Services are still active and no runtime consumers exist.
    unsafe {
        crate::boot_resources::discard_static_plan(boot);
    }
}

pub(crate) fn finish_firmware_handoff(
    exited: super::exit::ExitedBootServices,
) -> crate::entry::PrimaryBootPlan {
    let super::exit::ExitedBootServices {
        runtime,
        plan,
        addressing,
        runtime_services_enabled,
        ..
    } = exited;
    // Runtime ranges remain in the validated boot plan even when this boot
    // skips firmware conversion and publication for `efi=noruntime`.
    if !runtime_services_enabled {
        return plan;
    }
    let table = match addressing {
        #[cfg(any(target_arch = "riscv64", test))]
        super::runtime::RuntimeAddressing::Physical => {
            super::runtime::physical_runtime_table(runtime.firmware)
        }
        super::runtime::RuntimeAddressing::Virtual => {
            super::runtime::set_virtual_address_map(runtime.firmware, runtime.memory_map)
        }
    };
    #[cfg(target_arch = "riscv64")]
    crate::arch::retire_boot_page_tables();
    super::runtime::publish_runtime_table(table);
    plan
}

// Only the x86 and Arm assembly continuations cannot carry a Rust plan by value.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
static PRIMARY_PLAN: crate::boot_cell::BootCell<Option<crate::entry::PrimaryBootPlan>> =
    crate::boot_cell::BootCell::new(None);

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn save_primary_plan(plan: crate::entry::PrimaryBootPlan) {
    // SAFETY: only the current boot CPU can publish a completed EFI plan.
    unsafe { PRIMARY_PLAN.update(|slot| *slot = Some(plan)) };
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn take_primary_plan() -> crate::entry::PrimaryBootPlan {
    // SAFETY: only the boot CPU consumes the plan after switching execution context.
    unsafe { PRIMARY_PLAN.update(Option::take) }.expect("missing validated EFI boot plan")
}
