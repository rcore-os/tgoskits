use crate::io;

/// Errors reported by block controllers, queues, and requests.
#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum BlkError {
    /// The requested operation or flag is not supported.
    #[error("operation not supported")]
    NotSupported,
    /// The operation made no progress and should be retried.
    #[error("operation should be retried")]
    Retry,
    /// Insufficient memory or DMA resources were available.
    #[error("insufficient memory")]
    NoMemory,
    /// The logical block range starting at this LBA is invalid or out of bounds.
    #[error("invalid block index: {0}")]
    InvalidBlockIndex(#[doc = "Starting logical block address of the invalid range."] u64),
    /// The request shape, operation, or flags are invalid.
    #[error("invalid block request")]
    InvalidRequest,
    /// The block operation did not complete before its deadline.
    #[error("block I/O timed out")]
    TimedOut,
    /// The underlying block I/O operation failed.
    #[error("block I/O error")]
    Io,
    /// A driver-specific static error description.
    #[error("{0}")]
    Other(#[doc = "Static error description supplied by the driver."] &'static str),
}

impl From<BlkError> for io::ErrorKind {
    fn from(value: BlkError) -> Self {
        match value {
            BlkError::NotSupported => io::ErrorKind::Unsupported,
            BlkError::Retry => io::ErrorKind::Interrupted,
            BlkError::NoMemory => io::ErrorKind::OutOfMemory,
            BlkError::InvalidBlockIndex(_) => io::ErrorKind::NotAvailable,
            BlkError::InvalidRequest => io::ErrorKind::InvalidParameter {
                name: "block request",
            },
            BlkError::TimedOut => io::ErrorKind::TimedOut,
            BlkError::Io => io::ErrorKind::Other("block I/O error".into()),
            BlkError::Other(msg) => io::ErrorKind::Other(msg.into()),
        }
    }
}

impl From<dma_api::DmaError> for BlkError {
    fn from(value: dma_api::DmaError) -> Self {
        match value {
            dma_api::DmaError::NoMemory => BlkError::NoMemory,
            _ => BlkError::Io,
        }
    }
}
