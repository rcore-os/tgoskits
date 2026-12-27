//! Minimal ACPI surface for FDT-only RV32 boots.

use core::{ffi::c_void, ops::Range};

#[allow(unused)]
pub(crate) fn set_rsdp(_addr: *const c_void) {}

pub fn rsdp_addr_phys() -> Option<usize> {
    None
}

pub(crate) fn console_shares_table_page(_pages: &Range<usize>) -> bool {
    false
}

pub fn cpu_id_list() -> Option<core::iter::Empty<usize>> {
    None
}
