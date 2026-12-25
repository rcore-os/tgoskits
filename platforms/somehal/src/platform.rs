//! Platform name reporting.

/// Returns the detected platform model name, falling back to `"acpi"` when an
/// ACPI RSDP is present.
pub fn platform_name() -> Option<&'static str> {
    #[cfg(target_arch = "riscv32")]
    {
        someboot::platform_name()
    }
    #[cfg(not(target_arch = "riscv32"))]
    {
        someboot::platform_name().or_else(|| someboot::rsdp_addr_phys().map(|_| "acpi"))
    }
}
