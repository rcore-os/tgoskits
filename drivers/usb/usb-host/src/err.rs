use core::fmt::Display;

pub use usb_if::err::{TransferError, USBError};
use xhci::ring::trb::event::CompletionCode;

/// Result type used by host operations, defaulting to `()` for unit-returning calls.
pub type Result<T = ()> = core::result::Result<T, USBError>;

/// Converts an xHCI completion status code into a transfer result.
pub trait ConvertXhciError {
    /// Converts this completion code into `Ok(())` or a [`TransferError`].
    ///
    /// `Success` and `ShortPacket` are successful; `StallError` maps to
    /// [`TransferError::Stall`], and other codes map to [`TransferError::Other`].
    fn to_result(self) -> core::result::Result<(), TransferError>;
}

impl ConvertXhciError for CompletionCode {
    fn to_result(self) -> core::result::Result<(), TransferError> {
        match self {
            CompletionCode::Success => Ok(()),
            CompletionCode::ShortPacket => Ok(()),
            CompletionCode::StallError => Err(TransferError::Stall),
            CompletionCode::MissedServiceError => {
                // MissedServiceError 通常是暂时性的，可以重试
                Err(TransferError::Other(anyhow!(
                    "XHCI temporary error: {self:?}"
                )))
            }
            _ => Err(TransferError::Other(anyhow!("XHCI error: {self:?}"))),
        }
    }
}

/// Host-layer error wrapper used to bridge DMA and controller errors into [`USBError`].
#[derive(thiserror::Error, Debug)]
pub struct HostError(USBError);

impl Display for HostError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<dma_api::DmaError> for HostError {
    fn from(value: dma_api::DmaError) -> Self {
        match value {
            dma_api::DmaError::NoMemory => Self(USBError::NoMemory),
            dma_api::DmaError::AddressOutOfRange { .. } => Self(USBError::NoMemory),
            dma_api::DmaError::Unsupported(_) => Self(USBError::NotSupported),
            e => Self(USBError::Other(e.into())),
        }
    }
}

impl From<HostError> for USBError {
    fn from(value: HostError) -> Self {
        value.0
    }
}
