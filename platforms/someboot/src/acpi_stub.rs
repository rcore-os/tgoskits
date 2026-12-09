//! Minimal ACPI surface for FDT-only RV32 boots.

use core::ffi::c_void;

pub(crate) mod earlycon {
    pub(crate) fn acpi_setup_earlycon() -> Option<()> {
        None
    }
}

#[allow(unused)]
pub(crate) fn set_rsdp(_addr: *const c_void) {}

pub fn rsdp_addr_phys() -> Option<usize> {
    None
}

pub fn cpu_id_list() -> Option<core::iter::Empty<usize>> {
    None
}
