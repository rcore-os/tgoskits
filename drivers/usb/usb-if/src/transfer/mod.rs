use num_enum::{FromPrimitive, IntoPrimitive};

#[repr(u8)]
/// The direction of the data transfer.
#[derive(Copy, Clone, Debug, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub enum Direction {
    /// Out (Write Data)
    Out = 0,
    /// In (Read Data)
    In  = 1,
}

impl Direction {
    /// Extracts the transfer direction from bit 7 of a USB endpoint address.
    ///
    /// Addresses with bit 7 set are IN endpoints; all others are OUT endpoints.
    pub fn from_address(addr: u8) -> Direction {
        match addr & Self::MASK {
            0 => Self::Out,
            _ => Self::In,
        }
    }
    const MASK: u8 = 0x80;

    /// Converts a raw direction value, treating `0` as OUT and any nonzero value as IN.
    pub fn from_raw(raw: u8) -> Direction {
        match raw {
            0 => Self::Out,
            _ => Self::In,
        }
    }
}

/// Decoded form of the USB `bmRequestType` field for a control request.
#[repr(C)]
#[derive(Debug, Clone)]
pub struct BmRequestType {
    /// Direction of the optional data stage.
    pub direction: Direction,
    /// Whether the request is standard, class-specific, vendor, or reserved.
    pub request_type: RequestType,
    /// The device, interface, endpoint, or other recipient of the request.
    pub recipient: Recipient,
}

impl BmRequestType {
    /// Constructs a request type from its direction, category, and recipient fields.
    pub const fn new(
        direction: Direction,
        transfer_type: RequestType,
        recipient: Recipient,
    ) -> BmRequestType {
        BmRequestType {
            direction,
            request_type: transfer_type,
            recipient,
        }
    }
}

impl From<BmRequestType> for u8 {
    fn from(value: BmRequestType) -> Self {
        ((value.direction as u8) << 7) | ((value.request_type as u8) << 5) | value.recipient as u8
    }
}

/// Standard request category encoded in `bmRequestType` bits 6:5.
#[derive(Copy, Clone, Debug)]
#[repr(u8)]
pub enum RequestType {
    /// Request defined by the USB specification for all devices.
    Standard = 0,
    /// Request defined by the device's USB class specification.
    Class    = 1,
    /// Request defined by the device vendor.
    Vendor   = 2,
    /// Reserved request category value.
    Reserved = 3,
}

/// Entity targeted by a control request, encoded in `bmRequestType` bits 4:0.
#[derive(Copy, Clone, Debug)]
#[repr(u8)]
pub enum Recipient {
    /// The USB device as a whole.
    Device    = 0,
    /// A specific interface selected by `wIndex`.
    Interface = 1,
    /// A specific endpoint selected by `wIndex`.
    Endpoint  = 2,
    /// Another recipient or a reserved recipient value.
    Other     = 3,
}

/// Standard USB request code carried in `bRequest`.
#[derive(Debug, Clone, FromPrimitive, IntoPrimitive, Copy)]
#[repr(u8)]
pub enum Request {
    /// Returns the status of the selected device, interface, or endpoint.
    GetStatus         = 0,
    /// Clears a feature or endpoint halt on the selected recipient.
    ClearFeature      = 1,
    /// Enables a feature on the selected recipient.
    SetFeature        = 3,
    /// Assigns a unique USB address to the device.
    SetAddress        = 5,
    /// Reads a device, configuration, string, or other descriptor.
    GetDescriptor     = 6,
    /// Updates a descriptor, when supported by the device.
    SetDescriptor     = 7,
    /// Returns the currently selected configuration value.
    GetConfiguration  = 8,
    /// Selects the active device configuration.
    SetConfiguration  = 9,
    /// Returns the active alternate setting for an interface.
    GetInterface      = 10,
    /// Selects an alternate setting for an interface.
    SetInterface      = 11,
    /// Returns the synchronization frame number for an isochronous endpoint.
    SynchFrame        = 12,
    /// Configures Wireless USB link encryption.
    SetEncryption     = 13,
    /// Reads the current Wireless USB link encryption state.
    GetEncryption     = 14,
    /// Configures Wireless USB handshake handling.
    SetHandshake      = 15,
    /// Reads the current Wireless USB handshake state.
    GetHandshake      = 16,
    /// Establishes or updates a Wireless USB connection.
    SetConnection     = 17,
    /// Writes Wireless USB security data.
    SetSecurityData   = 18,
    /// Reads Wireless USB security data.
    GetSecurityData   = 19,
    /// Writes protocol data for a Wireless USB transaction.
    SetWusbData       = 20,
    /// Writes data to the link loopback diagnostic path.
    LoopbackDataWrite = 21,
    /// Reads data from the link loopback diagnostic path.
    LoopbackDataRead  = 22,
    /// Selects the Wireless USB device-service set for an interface.
    SetInterfaceDs    = 23,
    /// Reads firmware status information from the device.
    GetFwStatus       = 26,
    /// Updates firmware status information on the device.
    SetFwStatus       = 27,
    /// Configures USB 3.x system exit latency and U1/U2 timeouts.
    SetSel            = 48,
    /// Configures the isochronous timestamp delay used by USB 3.x devices.
    SetIsochDelay     = 49,
    /// A request code not represented by a named USB standard request.
    #[num_enum(catch_all)]
    Other(#[doc = "Raw `bRequest` value."] u8),
}
