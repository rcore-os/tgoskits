/// Errors owned by the kernel capability boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum KlibError {
    #[error("kernel capability input is invalid")]
    /// The caller supplied an invalid parameter to a kernel capability.
    InvalidInput,
    #[error("kernel capability allocation failed")]
    /// A kernel capability could not allocate required memory.
    NoMemory,
    #[error("kernel mapping already exists")]
    /// A kernel mapping or resource already exists.
    AlreadyExists,
    #[error("kernel address is invalid")]
    /// A physical or virtual address is invalid for the operation.
    BadAddress,
    #[error("kernel capability is in an invalid state")]
    /// The kernel capability or object is not in a valid state.
    BadState,
    #[error("kernel capability is unsupported")]
    /// The requested operation is not supported by the platform.
    Unsupported,
    #[error("kernel capability operation timed out")]
    /// A kernel capability operation did not complete before its timeout.
    TimedOut,
    #[error("kernel capability resource is busy")]
    /// A required kernel resource is currently busy.
    ResourceBusy,
    #[error("kernel capability resource was not found")]
    /// A requested kernel resource was not found.
    NotFound,
    #[error("kernel capability I/O failed")]
    /// An underlying device or I/O operation failed.
    Io,
}

/// A result returned by a [`crate::Klib`] capability.
pub type KlibResult<T = ()> = Result<T, KlibError>;
