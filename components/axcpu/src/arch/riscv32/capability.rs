//! RISC-V hardware capability probes.

/// RV32 targets supported here do not implement the H extension.
pub fn has_hypervisor_extension() -> bool {
    false
}
