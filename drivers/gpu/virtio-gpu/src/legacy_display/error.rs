use alloc::boxed::Box;

use super::io;
use crate::render::GpuError;

/// Failure of a compatibility display operation.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayError {
    #[error("operation not supported")]
    /// The operation is not available on this display.
    Unsupported,
    #[error("display is not available")]
    /// The requested display is unavailable.
    NotAvailable,
    #[error("invalid output")]
    /// The output ID does not identify a scanout.
    InvalidOutput,
    #[error("invalid display state")]
    /// The requested scanout state cannot be applied.
    InvalidState,
    #[error("display is busy")]
    /// The scanout or its resources are still in use.
    Busy,
    #[error("display is not ready")]
    /// The display is not ready.
    NotReady,
    /// Terminal failure: the driver has stopped all access to scanout backing.
    #[error("display device was lost")]
    DeviceLost,
    #[error("display I/O failed")]
    /// Display I/O failed.
    Io,
    #[error("GPU operation failed: {0}")]
    /// A resource or protocol operation failed.
    Gpu(#[from] GpuError),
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
