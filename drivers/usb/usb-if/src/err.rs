use alloc::{boxed::Box, string::String};

/// Error returned by a USB endpoint transfer or endpoint operation.
#[derive(thiserror::Error, Debug)]
pub enum TransferError {
    /// The endpoint returned a STALL handshake.
    #[error("Stall")]
    Stall,
    /// The host controller or endpoint queue cannot accept another request.
    #[error("Queue full")]
    QueueFull,
    /// The transfer type does not match the endpoint's configured type.
    #[error("Invalid endpoint")]
    InvalidEndpoint,
    /// The endpoint was revoked by an interface reconfiguration.
    #[error("Endpoint was revoked by an interface reconfiguration")]
    EndpointRevoked,
    /// The device was disconnected before the transfer completed.
    #[error("Device disconnected")]
    Disconnected,
    /// No device exists at the requested address or slot.
    #[error("No device")]
    NoDevice,
    /// The endpoint or backend does not support the requested operation.
    #[error("Not supported")]
    NotSupported,
    /// The transfer did not complete before its timeout expired.
    #[error("Timeout")]
    Timeout,
    /// The transfer was cancelled before completion.
    #[error("Cancelled")]
    Cancelled,
    /// A backend-specific or otherwise uncategorized transfer failure.
    #[error("Other error: {0}")]
    Other(
        #[doc = "Underlying error reported by the transport layer."]
        #[from]
        anyhow::Error,
    ),
}

impl From<Box<dyn core::error::Error>> for TransferError {
    fn from(err: Box<dyn core::error::Error>) -> Self {
        TransferError::Other(anyhow::anyhow!("{}", err))
    }
}

/// Error returned by USB host, device, and configuration operations.
#[derive(thiserror::Error, Debug)]
pub enum USBError {
    /// An operation timed out.
    #[error("Timeout")]
    Timeout,
    /// Memory or DMA resources could not be allocated.
    #[error("No memory available")]
    NoMemory,
    /// An endpoint transfer failed.
    #[error("Transfer error: {0}")]
    TransferError(
        #[doc = "The transfer-level failure that caused the host operation to fail."]
        #[from]
        TransferError,
    ),
    /// The host controller or device has not been initialized.
    #[error("Not initialized")]
    NotInitialized,
    /// The requested device, interface, endpoint, or descriptor does not exist.
    #[error("Not found")]
    NotFound,
    /// An argument is invalid for the requested operation or current state.
    #[error("Invalid parameter")]
    InvalidParameter,
    /// The host controller has no free device slots.
    #[error("Slot limit reached")]
    SlotLimitReached,
    /// The operation requires a configuration that has not been selected.
    #[error("Configuration not set")]
    ConfigurationNotSet,
    /// A previous interface error left the USB interface state unrecoverable.
    #[error("USB interface state could not be recovered")]
    InterfaceBroken,
    /// The operation or device feature is not supported.
    #[error("Not supported")]
    NotSupported,
    /// An error that does not fit a more specific USB error category.
    #[error("Other error: {0}")]
    Other(
        #[doc = "Underlying error reported by the USB stack."]
        #[from]
        anyhow::Error,
    ),
}

impl From<&str> for USBError {
    fn from(value: &str) -> Self {
        USBError::Other(anyhow::anyhow!("{value}"))
    }
}

impl From<String> for USBError {
    fn from(value: String) -> Self {
        USBError::Other(anyhow::anyhow!(value))
    }
}

// LIBUSB_SUCCESS
// Success (no error)
//
// LIBUSB_ERROR_IO
// Input/output error.
//
// LIBUSB_ERROR_INVALID_PARAM
// Invalid parameter.
//
// LIBUSB_ERROR_ACCESS
// Access denied (insufficient permissions)
//
// LIBUSB_ERROR_NO_DEVICE
// No such device (it may have been disconnected)
//
// LIBUSB_ERROR_NOT_FOUND
// Entity not found.
//
// LIBUSB_ERROR_BUSY
// Resource busy.
//
// LIBUSB_ERROR_TIMEOUT
// Operation timed out.
//
// LIBUSB_ERROR_OVERFLOW
// Overflow.
//
// LIBUSB_ERROR_PIPE
// Pipe error.
//
// LIBUSB_ERROR_INTERRUPTED
// System call interrupted (perhaps due to signal)
//
// LIBUSB_ERROR_NO_MEM
// Insufficient memory.
//
// LIBUSB_ERROR_NOT_SUPPORTED
// Operation not supported or unimplemented on this platform.
//
// LIBUSB_ERROR_OTHER
// Other error.
