use alloc::boxed::Box;

use crate::io;

/// Errors reported by input device drivers.
#[derive(thiserror::Error, Debug)]
pub enum InputError {
    /// The driver does not support the requested query or operation.
    #[error("operation not supported")]
    NotSupported,
    /// No event is currently available; callers may retry.
    #[error("no event available")]
    Again,
    /// The input device is not available.
    #[error("device is not available")]
    NotAvailable,
    /// The driver rejected or could not decode an event.
    #[error("invalid event")]
    InvalidEvent,
    /// A driver-specific input error not represented by another variant.
    #[error("other error: {0}")]
    Other(#[doc = "The underlying source error."] Box<dyn core::error::Error>),
}

impl From<InputError> for io::ErrorKind {
    fn from(value: InputError) -> Self {
        match value {
            InputError::NotSupported => io::ErrorKind::Unsupported,
            InputError::Again => io::ErrorKind::Interrupted,
            InputError::NotAvailable => io::ErrorKind::NotAvailable,
            InputError::InvalidEvent => io::ErrorKind::InvalidData,
            InputError::Other(error) => io::ErrorKind::Other(error),
        }
    }
}
