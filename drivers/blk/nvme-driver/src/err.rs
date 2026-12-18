//! Errors reported by the NVMe controller and block-device adapters.

use core::fmt::{Display, Formatter};

/// Failures returned while configuring or operating an NVMe controller.
#[derive(Debug)]
pub enum Error {
    /// No host memory was available for a required allocation.
    NoMemory,
    /// An allocation size or alignment did not form a valid memory layout.
    Layout,
    /// The DMA provider rejected an allocation or address-safety check.
    Dma(#[doc = "Underlying DMA provider error."] dma_api::DmaError),
    /// The controller register BAR could not be mapped.
    Mmio(#[doc = "Underlying MMIO mapping error."] mmio_api::MapError),
    /// An otherwise unclassified failure with a static diagnostic message.
    Unknown(#[doc = "Static description of the failure."] &'static str),
}

/// Result type for NVMe controller operations, defaulting to `()` on success.
pub type Result<T = ()> = core::result::Result<T, Error>;

impl From<dma_api::DmaError> for Error {
    fn from(value: dma_api::DmaError) -> Self {
        match value {
            dma_api::DmaError::NoMemory => Self::NoMemory,
            dma_api::DmaError::LayoutError(_) => Self::Layout,
            other => Self::Dma(other),
        }
    }
}

impl From<mmio_api::MapError> for Error {
    fn from(value: mmio_api::MapError) -> Self {
        Self::Mmio(value)
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoMemory => f.write_str("no memory available"),
            Self::Layout => f.write_str("invalid memory layout"),
            Self::Dma(err) => write!(f, "dma error: {err}"),
            Self::Mmio(err) => write!(f, "mmio map error: {err}"),
            Self::Unknown(message) => f.write_str(message),
        }
    }
}

impl core::error::Error for Error {}
