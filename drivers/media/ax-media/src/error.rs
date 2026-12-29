use thiserror::Error;

/// V4L2 操作结果。
pub type Result<T> = core::result::Result<T, V4l2Error>;

/// V4L2 错误码。
#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum V4l2Error {
    /// An ioctl or driver operation received a malformed or unsupported argument.
    #[error("invalid argument")]
    InvalidArgument,
    /// The requested device or device node does not exist.
    #[error("no such device")]
    NoSuchDevice,
    /// The underlying device I/O operation failed.
    #[error("I/O error")]
    Io,
    /// The device or driver does not implement the requested operation.
    #[error("operation not supported")]
    NotSupported,
    /// The device or a resource it needs is currently busy.
    #[error("device or resource busy")]
    Busy,
    /// The operation did not complete before its deadline.
    #[error("timed out")]
    Timeout,
    /// Memory needed to complete the operation could not be allocated.
    #[error("out of memory")]
    NoMemory,
    /// The caller lacks permission to access the device or operation.
    #[error("access denied")]
    AccessDenied,
    /// The supplied file descriptor is not valid for the operation.
    #[error("bad file descriptor")]
    BadFileDescriptor,
    /// A non-blocking operation has no result yet and should be retried later.
    #[error("try again")]
    WouldBlock,
    /// The requested file, entry, or control does not exist.
    #[error("no such file or entry")]
    NoEntry,
    /// No device or address matches the requested operation.
    #[error("no such device or address")]
    NoSuchDeviceOrAddress,
    /// The caller is not permitted to perform the requested operation.
    #[error("operation not permitted")]
    OperationNotPermitted,
    /// The operation was interrupted and may be retried.
    #[error("interrupted")]
    Interrupted,
    /// The target is not an ioctl-capable device.
    #[error("inappropriate ioctl for device")]
    NotATty,
    /// The backing storage has no space for the requested data.
    #[error("no space left on device")]
    StorageFull,
    /// The supplied value or computed result is outside the supported range.
    #[error("result out of range")]
    OutOfRange,
    /// The supplied message or payload exceeds the protocol size limit.
    #[error("message too long")]
    MessageTooLong,
}
