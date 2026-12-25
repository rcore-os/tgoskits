use alloc::{
    boxed::Box,
    string::{String, ToString},
};
use core::error::Error;

use fdt_raw::FdtError;

/// ACPI table discovery, AML resource evaluation, and IRQ routing.
#[cfg(not(target_arch = "riscv32"))]
pub mod acpi;
#[cfg(target_arch = "riscv32")]
#[path = "acpi_stub.rs"]
pub mod acpi;
/// Flattened device tree discovery and clock, reset, and power resources.
pub mod fdt;
/// PCI endpoint enumeration and IOMMU binding.
pub mod pci;
/// Probe support for drivers that need no firmware matching.
pub mod static_;

#[derive(thiserror::Error, Debug)]
/// Fatal error preventing a probe backend from completing discovery.
pub enum ProbeError {
    #[error("probe `{name}` fail: irq chip not init")]
    /// The interrupt controller required by a driver is not initialized.
    IrqNotInit {
        /// Name of the driver that could not be probed.
        name: String,
    },
    #[error("fdt parse error: {0}")]
    /// The flattened device tree could not be parsed.
    Fdt(
        /// Diagnostic description of the FDT error.
        String,
    ),
    #[error("on probe error: {0}")]
    /// A driver probe callback returned an error.
    OnProbe(
        /// Error returned by the probe callback.
        #[from]
        OnProbeError,
    ),
    #[error("open device fail")]
    /// A required device or resource could not be opened.
    OpenFail(
        /// Kernel interface error reported while opening the device.
        #[from]
        rdif_base::KError,
    ),
    #[error("unsupported probe backend: {0}")]
    /// The requested probe backend or firmware feature is unsupported.
    Unsupported(
        /// Static description of the unsupported backend or feature.
        &'static str,
    ),
}

impl From<FdtError> for ProbeError {
    fn from(value: FdtError) -> Self {
        Self::Fdt(format!("{value:?}"))
    }
}

#[derive(thiserror::Error, Debug)]
/// Error returned by a driver probe callback.
pub enum OnProbeError {
    #[error("probe not match")]
    /// The driver declined the device so probing may continue with another
    /// driver.
    NotMatch,
    #[error("kerror: {0}")]
    /// A kernel interface operation failed.
    KError(
        /// Kernel interface error.
        #[from]
        rdif_base::KError,
    ),
    #[error("other error: {0}")]
    /// The driver returned an arbitrary error value.
    Other(
        /// Boxed error from the driver probe.
        #[from]
        Box<dyn Error + Send + Sync>,
    ),
    #[error("fdt parse error: {0}")]
    /// The probe failed while parsing the flattened device tree.
    Fdt(
        /// Diagnostic description of the FDT error.
        String,
    ),
    #[error("unsupported probe backend: {0}")]
    /// The driver requires a probe backend or feature that is unsupported.
    Unsupported(
        /// Static description of the unsupported backend or feature.
        &'static str,
    ),
}

impl From<FdtError> for OnProbeError {
    fn from(value: FdtError) -> Self {
        Self::Fdt(format!("{value:?}"))
    }
}

impl OnProbeError {
    /// Creates an [`OnProbeError::Other`] from a diagnostic message.
    pub fn other(msg: impl AsRef<str>) -> Self {
        Self::Other(msg.as_ref().to_string().into())
    }
}
