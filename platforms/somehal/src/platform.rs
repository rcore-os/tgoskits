//! Platform name reporting.

/// Returns the detected platform model name, falling back to `"acpi"` when an
/// ACPI RSDP is present.
pub fn platform_name() -> Option<&'static str> {
    someboot::platform_name().or_else(|| someboot::rsdp_addr_phys().map(|_| "acpi"))
}
