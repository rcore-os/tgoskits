use irq_framework::IrqError;
use rdif_block::{BlkError, RequestOp};

/// Errors owned by the block runtime and its OS capabilities.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum BlockError {
    /// The request geometry, range, or operation is invalid.
    #[error("block request is invalid")]
    InvalidRequest,
    /// The runtime or device is not in a state that permits the operation.
    #[error("block runtime is in an invalid state")]
    InvalidState,
    /// A required runtime or OS capability has not been installed.
    #[error("block runtime capability is not installed")]
    RuntimeUnavailable,
    /// The operation cannot proceed without blocking in the current context.
    #[error("block operation would block in this context")]
    WouldBlock,
    /// Memory allocation for runtime or request state failed.
    #[error("block runtime allocation failed")]
    NoMemory,
    /// The device or runtime does not implement the requested operation.
    #[error("block runtime operation is unsupported")]
    Unsupported,
    /// The operation did not complete before its deadline expired.
    #[error("block operation timed out")]
    TimedOut,
    /// The underlying block operation failed.
    #[error("block runtime I/O failed")]
    Io,
    /// A runtime resource or lifecycle transition is currently busy.
    #[error("block runtime resource is busy")]
    ResourceBusy,
    /// The requested device, queue, or runtime resource was not found.
    #[error("block runtime resource was not found")]
    NotFound,
    /// The interrupt capability rejected a block-device IRQ operation.
    #[error(transparent)]
    Irq(#[from] IrqError),
    /// A block-driver operation failed at the device protocol boundary.
    #[error("block {operation:?} at LBA {lba} failed during {stage}: {source}")]
    Device {
        /// Human-readable lifecycle stage in which the failure occurred.
        stage: &'static str,
        /// Kind of request that failed.
        operation: RequestOp,
        /// Starting logical block address of the failed request.
        lba: u64,
        /// Underlying protocol error reported by the block driver.
        #[source]
        source: BlkError,
    },
}

/// A result returned by the block runtime.
pub type BlockResult<T = ()> = Result<T, BlockError>;

impl From<BlkError> for BlockError {
    fn from(error: BlkError) -> Self {
        match error {
            BlkError::NotSupported => Self::Unsupported,
            BlkError::Retry => Self::WouldBlock,
            BlkError::NoMemory => Self::NoMemory,
            BlkError::InvalidBlockIndex(_) | BlkError::InvalidRequest => Self::InvalidRequest,
            BlkError::TimedOut => Self::TimedOut,
            BlkError::Io | BlkError::Other(_) => Self::Io,
        }
    }
}
