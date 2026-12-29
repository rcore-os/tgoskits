/// SCMI status codes mapped to Rust errors.
///
/// These correspond to the completion statuses defined in the ARM SCMI
/// specification (DEN0056).
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmiError {
    /// The platform does not support the requested protocol or command.
    #[error("Not supported")]
    NotSupported,
    /// One or more command parameters are invalid.
    #[error("Invalid parameters")]
    InvalidParameters,
    /// The agent lacks permission for the requested operation.
    #[error("Access denied")]
    AccessDenied,
    /// The requested protocol, object, or identifier was not found.
    #[error("Not found")]
    NotFound,
    /// A command parameter is outside the platform-supported range.
    #[error("Value out of range")]
    OutOfRange,
    /// The target resource or channel is busy.
    #[error("Device busy")]
    Busy,
    /// The transport or shared-memory channel failed.
    #[error("Communication error")]
    CommunicationError,
    /// The platform reported an unspecified failure.
    #[error("Generic error")]
    GenericError,
    /// The platform reported a hardware failure.
    #[error("Hardware error")]
    HardwareError,
    /// The peer sent a malformed or unexpected protocol message.
    #[error("Protocol error")]
    ProtocolError,
    /// An unknown or vendor-specific SCMI status code.
    #[error("Unknown SCMI error {0}")]
    Unknown(#[doc = "Raw SCMI status value returned by the platform."] i32),
}

impl ScmiError {
    /// SCMI success status (0).
    pub const SUCCESS: i32 = 0;

    /// Convert a raw SCMI status integer to `Result<(), ScmiError>`.
    pub fn from_status(status: i32) -> Result<(), Self> {
        match status {
            0 => Ok(()),
            -1 => Err(ScmiError::NotSupported),
            -2 => Err(ScmiError::InvalidParameters),
            -3 => Err(ScmiError::AccessDenied),
            -4 => Err(ScmiError::NotFound),
            -5 => Err(ScmiError::OutOfRange),
            -6 => Err(ScmiError::Busy),
            -7 => Err(ScmiError::CommunicationError),
            -8 => Err(ScmiError::GenericError),
            -9 => Err(ScmiError::HardwareError),
            -10 => Err(ScmiError::ProtocolError),
            other => Err(ScmiError::Unknown(other)),
        }
    }
}
