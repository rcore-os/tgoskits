//! Standard firmware entry path shared by x86_64 and AArch64.

use core::ffi::c_void;

use uefi_raw::table::system::SystemTable;

use crate::handoff::protocol::HandoffRecord;

pub(super) fn normalize_system_table(system_table: *const c_void) -> *const c_void {
    system_table
}

pub(super) fn prepare_service_context(_system_table: *const c_void) -> bool {
    #[cfg(feature = "boot-resources")]
    crate::boot_resources::prepare_static_plan().expect("invalid EFI boot resource plan");
    false
}

pub(super) fn inherited_entry_paddr(_system_table: *const c_void, _entry: usize) -> Option<u64> {
    None
}

pub(super) fn handoff_address(
    pointer: *const HandoffRecord,
    _using_inherited_mapping: bool,
) -> Option<*const HandoffRecord> {
    Some(pointer)
}

pub(super) fn inherited_handoff() -> bool {
    false
}

pub(super) fn runtime_system_table(system_table: *mut SystemTable) -> *mut SystemTable {
    crate::mem::__va(system_table as usize).cast()
}

// Standard firmware boots need no reservations beyond the shared EFI map and archive.
pub(super) fn reserve_boot_memory() {}

pub(super) fn init_boot_memory_map() {
    crate::fdt::init_memory_map();
}
