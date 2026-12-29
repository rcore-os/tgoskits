use crate::transfer::{Recipient, Request, RequestType};

/// Standard hub class requests, port features, descriptors, and link speeds.
pub mod hub;

/// Standard control request header from a USB SETUP packet.
#[derive(Debug, Clone)]
pub struct ControlSetup {
    /// Request category encoded in `bmRequestType` bits 6:5.
    pub request_type: RequestType,
    /// Entity that must handle the request, encoded in `bmRequestType` bits 4:0.
    pub recipient: Recipient,
    /// Standard, class-specific, or vendor request code (`bRequest`).
    pub request: Request,
    /// Request-specific 16-bit parameter from the SETUP packet (`wValue`).
    pub value: u16,
    /// Request-specific index, such as an interface, endpoint, or language ID.
    pub index: u16,
}
