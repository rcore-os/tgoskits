//! Driver-core error type. Maps to UAPI errno at the `/dev/rga` layer later.
/// Errors returned while validating, scheduling, or executing an RGA operation.
///
/// Variants distinguish invalid input, unsupported operations, resource contention, DMA
/// failures, and hardware or timeout failures so OS glue can map them to its error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RgaError {
    /// The operation geometry, stride, format, or address range is invalid.
    #[error("invalid RGA operation")]
    Invalid,
    /// Checked arithmetic over image dimensions, strides, or extents overflowed.
    #[error("RGA value overflow")]
    Overflow,
    /// The operation or a requested feature is not implemented by the selected backend.
    #[error("RGA operation is not supported")]
    Unsupported,
    /// The engine did not report completion within the caller's polling budget.
    #[error("RGA operation timed out")]
    Timeout,
    /// The engine reported an error status while executing the operation.
    #[error("RGA hardware failure")]
    Hardware,
    /// The core is not idle, so the new operation was not submitted.
    #[error("RGA device is busy")]
    Busy,
    /// A contiguous DMA allocation or mapping could not be created.
    #[error("RGA DMA operation failed")]
    Dma,
}

/// Result alias used by the RGA driver APIs.
pub type Result<T> = core::result::Result<T, RgaError>;
