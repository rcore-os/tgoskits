use alloc::boxed::Box;

use crate::io;

/// Errors reported by a virtio-vsock transport.
#[derive(thiserror::Error, Debug)]
pub enum VsockError {
    /// The requested operation is not supported by the transport.
    #[error("operation not supported")]
    NotSupported,
    /// The operation made no progress and should be retried.
    #[error("operation should be retried")]
    Retry,
    /// No established connection matches the requested identifier.
    #[error("connection not found")]
    NotConnected,
    /// A connection or listener already exists for the requested identifier.
    #[error("connection already exists")]
    AlreadyExists,
    /// The transport or its mandatory resources are no longer available.
    #[error("device is not available")]
    NotAvailable,
    /// A driver-specific error not represented by another variant.
    #[error("other error: {0}")]
    Other(#[doc = "The underlying source error."] Box<dyn core::error::Error>),
}

impl From<VsockError> for io::ErrorKind {
    fn from(value: VsockError) -> Self {
        match value {
            VsockError::NotSupported => io::ErrorKind::Unsupported,
            VsockError::Retry => io::ErrorKind::Interrupted,
            VsockError::NotConnected => io::ErrorKind::BrokenPipe,
            VsockError::AlreadyExists => io::ErrorKind::NotAvailable,
            VsockError::NotAvailable => io::ErrorKind::NotAvailable,
            VsockError::Other(error) => io::ErrorKind::Other(error),
        }
    }
}
