//! Standard firmware entry path shared by x86_64, AArch64 and RISC-V.

use core::ffi::c_void;

use uefi::Handle;
use uefi_raw::table::system::SystemTable;

pub(super) fn normalize_system_table(system_table: *const c_void) -> *const c_void {
    system_table
}

pub(super) fn prepare_service_context(_system_table: *const c_void) -> uefi::Result<bool> {
    #[cfg(feature = "boot-resources")]
    crate::boot_resources::prepare_static_plan()?;
    Ok(false)
}

pub(super) fn prepare_entry_payload(image_handle: Handle) -> uefi::Result {
    let address = uefi::system::with_config_table(|tables| {
        tables
            .iter()
            .find(|table| table.guid == crate::handoff::protocol::HANDOFF_GUID)
            .map(|table| table.address)
    });
    if let Some(address) = address {
        // SAFETY: EFI retains this configuration-table allocation; its producer
        // and consumer use this exact protocol and full record allocation.
        let record = unsafe { crate::handoff::protocol::HandoffRecord::from_ptr(address.cast()) }
            .map_err(|_| uefi::Status::COMPROMISED_DATA)?;
        if record.boot_services_exited() {
            return Err(uefi::Status::INVALID_PARAMETER.into());
        }
        // SAFETY: EFI entry runs on the boot CPU once, before OS entry or SMP.
        unsafe {
            crate::handoff::received::remember(record.metadata());
        }
    }
    super::load_firmware_entry_payload(image_handle)
}

pub(super) fn inherited_handoff() -> bool {
    false
}

pub(super) fn runtime_system_table(system_table: *mut SystemTable) -> *mut SystemTable {
    crate::mem::__va(system_table as usize).cast()
}

#[cfg(target_arch = "riscv64")]
pub(super) fn retire_boot_page_tables() {
    // SAFETY: the EFI entry retained identity mappings for all current code,
    // stack and boot data, with local IRQs masked. Boot Services and the last
    // physical Runtime Services call have completed. Bare mode needs no root;
    // retiring firmware translations now lets the allocator reuse those pages.
    unsafe {
        ax_cpu::mmu::install_page_table(
            ax_cpu::mmu::SatpMode::Bare,
            ax_cpu::mmu::HardwareAddressSpace::new(0usize.into(), 0),
        );
    }
}

// Standard firmware boots need no reservations beyond the shared EFI map and archive.
pub(super) fn reserve_boot_memory() {}

pub(super) fn init_boot_memory_map() {
    crate::fdt::init_memory_map();
}
