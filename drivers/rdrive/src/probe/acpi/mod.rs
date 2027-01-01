//! ACPI table discovery, AML resource evaluation, and IRQ routing.
//!
//! Descriptor types and probe contracts are available in every build so driver
//! registrations stay portable. The ACPI-backed discovery backend is compiled
//! only with the `acpi` feature.

mod types;
pub use types::*;

#[cfg(feature = "acpi")]
mod implementation;
#[cfg(not(feature = "acpi"))]
use alloc::vec::Vec;

#[cfg(feature = "acpi")]
pub use implementation::*;
#[cfg(feature = "acpi")]
pub(crate) use implementation::{try_probe_register, try_system};

#[cfg(not(feature = "acpi"))]
use crate::DeviceId;
#[cfg(not(feature = "acpi"))]
use crate::error::DriverError;
#[cfg(not(feature = "acpi"))]
use crate::probe::OnProbeError;
#[cfg(not(feature = "acpi"))]
use crate::probe::ProbeError;
#[cfg(not(feature = "acpi"))]
use crate::register::DriverRegister;

/// Validates that `root` refers to an accessible ACPI table set.
///
/// # Errors
///
/// Returns [`DriverError::Unsupported`] when the `acpi` feature is disabled.
#[cfg(not(feature = "acpi"))]
pub fn check_root(_root: AcpiRoot) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("ACPI"))
}

/// Initializes the ACPI probe backend and loads AML for full namespace
/// evaluation.
///
/// # Errors
///
/// Returns [`DriverError::Unsupported`] when the `acpi` feature is disabled.
#[cfg(not(feature = "acpi"))]
pub fn init(_root: AcpiRoot) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("ACPI"))
}

/// Initializes the ACPI probe backend from static tables without loading AML.
///
/// # Errors
///
/// Returns [`DriverError::Unsupported`] when the `acpi` feature is disabled.
#[cfg(not(feature = "acpi"))]
pub fn init_without_aml(_root: AcpiRoot) -> Result<(), DriverError> {
    Err(DriverError::Unsupported("ACPI"))
}

#[cfg(not(feature = "acpi"))]
pub(crate) fn try_probe_register(
    _register: &DriverRegister,
) -> Option<Result<Vec<Result<(), OnProbeError>>, ProbeError>> {
    None
}

#[cfg(not(feature = "acpi"))]
pub(crate) fn try_system() -> Option<&'static System> {
    None
}

/// Invokes `f` with the initialized ACPI system, if available.
///
/// Returns `None` without calling `f` when ACPI discovery is unavailable.
#[cfg(not(feature = "acpi"))]
pub fn with_acpi<T>(_f: impl FnOnce(&System) -> T) -> Option<T> {
    None
}

/// Returns the device ID of the serial console selected by the SPCR table.
///
/// Returns `None` when ACPI discovery is unavailable.
#[cfg(not(feature = "acpi"))]
pub fn spcr_console_device_id() -> Option<DeviceId> {
    None
}
