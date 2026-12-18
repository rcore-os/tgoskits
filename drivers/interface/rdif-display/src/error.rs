use alloc::boxed::Box;

use rdif_gpu::GpuError;

use crate::io;

/// Errors reported by display controllers.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayError {
    /// The display controller does not support the requested operation.
    #[error("operation not supported")]
    Unsupported,
    /// The display output or controller is not available.
    #[error("display is not available")]
    NotAvailable,
    /// The requested output identifier is unknown.
    #[error("invalid output")]
    InvalidOutput,
    /// The requested display state is invalid or cannot be applied.
    #[error("invalid display state")]
    InvalidState,
    /// The display controller is busy and cannot accept the request.
    #[error("display is busy")]
    Busy,
    /// The display controller is not ready for the requested operation.
    #[error("display is not ready")]
    NotReady,
    /// Terminal failure: the driver has stopped all access to scanout backing.
    #[error("display device was lost")]
    DeviceLost,
    /// Display register or memory access failed.
    #[error("display I/O failed")]
    Io,
    /// The underlying GPU operation failed.
    #[error("GPU operation failed: {0}")]
    Gpu(
        #[doc = "The GPU error that caused this display failure."]
        #[from]
        GpuError,
    ),
}

impl From<DisplayError> for io::ErrorKind {
    fn from(value: DisplayError) -> Self {
        match value {
            DisplayError::Unsupported | DisplayError::Gpu(GpuError::Unsupported) => {
                Self::Unsupported
            }
            DisplayError::NotAvailable
            | DisplayError::DeviceLost
            | DisplayError::Gpu(GpuError::NotAvailable | GpuError::DeviceLost) => {
                Self::NotAvailable
            }
            DisplayError::InvalidOutput
            | DisplayError::InvalidState
            | DisplayError::Gpu(GpuError::InvalidArgument | GpuError::InvalidHandle) => {
                Self::InvalidData
            }
            DisplayError::Gpu(GpuError::OutOfMemory) => Self::OutOfMemory,
            error => Self::Other(Box::new(error)),
        }
    }
}
