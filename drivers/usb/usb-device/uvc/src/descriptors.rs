//! Compatibility names for the existing direct USB UVC driver.

/// Re-exports the shared descriptor types and constants from `uvc_if`.
pub use uvc_if::descriptors::*;

/// Raw UVC class-specific request codes (UVC Table A.8).
pub mod request_codes {
    /// Writes a control's current value (`SET_CUR`, 0x01).
    pub const SET_CUR: u8 = uvc_if::descriptors::RequestCode::SetCur as u8;
    /// Reads a control's current value (`GET_CUR`, 0x81).
    pub const GET_CUR: u8 = uvc_if::descriptors::RequestCode::GetCur as u8;
    /// Reads a control's minimum supported value (`GET_MIN`, 0x82).
    pub const GET_MIN: u8 = uvc_if::descriptors::RequestCode::GetMin as u8;
    /// Reads a control's maximum supported value (`GET_MAX`, 0x83).
    pub const GET_MAX: u8 = uvc_if::descriptors::RequestCode::GetMax as u8;
    /// Reads a control's resolution or smallest increment (`GET_RES`, 0x84).
    pub const GET_RES: u8 = uvc_if::descriptors::RequestCode::GetRes as u8;
    /// Reads a control payload's length in bytes (`GET_LEN`, 0x85).
    pub const GET_LEN: u8 = uvc_if::descriptors::RequestCode::GetLen as u8;
    /// Reads a control's capability and state flags (`GET_INFO`, 0x86).
    pub const GET_INFO: u8 = uvc_if::descriptors::RequestCode::GetInfo as u8;
    /// Reads a control's default value (`GET_DEF`, 0x87).
    pub const GET_DEF: u8 = uvc_if::descriptors::RequestCode::GetDef as u8;
}

/// Raw UVC interface subclass values (UVC Table A.2).
pub mod interface_subclass {
    /// Undefined or unrecognized interface subclass (0x00).
    pub const UNDEFINED: u8 = uvc_if::descriptors::InterfaceSubclass::Undefined as u8;
    /// VideoControl interface carrying topology and controls (0x01).
    pub const VIDEO_CONTROL: u8 = uvc_if::descriptors::InterfaceSubclass::VideoControl as u8;
    /// VideoStreaming interface carrying format data and video payloads (0x02).
    pub const VIDEO_STREAMING: u8 = uvc_if::descriptors::InterfaceSubclass::VideoStreaming as u8;
    /// Video Interface Collection grouping a function's UVC interfaces (0x03).
    pub const VIDEO_INTERFACE_COLLECTION: u8 =
        uvc_if::descriptors::InterfaceSubclass::VideoInterfaceCollection as u8;
}

/// Class-specific VideoControl descriptor subtype values (UVC Table A.5).
pub mod vc_descriptor_subtypes {
    /// Reserved or unrecognized VideoControl descriptor subtype (0x00).
    pub const UNDEFINED: u8 = uvc_if::descriptors::VcDescriptorSubtype::Undefined as u8;
    /// VideoControl header descriptor containing version and collection data (0x01).
    pub const HEADER: u8 = uvc_if::descriptors::VcDescriptorSubtype::Header as u8;
    /// Input terminal descriptor introducing a video source (0x02).
    pub const INPUT_TERMINAL: u8 = uvc_if::descriptors::VcDescriptorSubtype::InputTerminal as u8;
    /// Output terminal descriptor terminating or forwarding the video topology (0x03).
    pub const OUTPUT_TERMINAL: u8 = uvc_if::descriptors::VcDescriptorSubtype::OutputTerminal as u8;
    /// Selector unit descriptor choosing among multiple input sources (0x04).
    pub const SELECTOR_UNIT: u8 = uvc_if::descriptors::VcDescriptorSubtype::SelectorUnit as u8;
    /// Processing unit descriptor exposing image adjustment controls (0x05).
    pub const PROCESSING_UNIT: u8 = uvc_if::descriptors::VcDescriptorSubtype::ProcessingUnit as u8;
    /// Vendor-specific extension unit descriptor (0x06).
    pub const EXTENSION_UNIT: u8 = uvc_if::descriptors::VcDescriptorSubtype::ExtensionUnit as u8;
}

/// Class-specific VideoStreaming descriptor subtype values (UVC Table A.6).
pub mod vs_descriptor_subtypes {
    /// Reserved or unrecognized VideoStreaming descriptor subtype (0x00).
    pub const UNDEFINED: u8 = uvc_if::descriptors::VsDescriptorSubtype::Undefined as u8;
    /// VideoStreaming input header listing formats and the stream endpoint (0x01).
    pub const INPUT_HEADER: u8 = uvc_if::descriptors::VsDescriptorSubtype::InputHeader as u8;
    /// VideoStreaming output header for host-to-device streams (0x02).
    pub const OUTPUT_HEADER: u8 = uvc_if::descriptors::VsDescriptorSubtype::OutputHeader as u8;
    /// Still-image frame descriptor (0x03).
    pub const STILL_IMAGE_FRAME: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::StillImageFrame as u8;
    /// Uncompressed format descriptor (0x04).
    pub const FORMAT_UNCOMPRESSED: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::FormatUncompressed as u8;
    /// Uncompressed frame descriptor (0x05).
    pub const FRAME_UNCOMPRESSED: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::FrameUncompressed as u8;
    /// Motion-JPEG format descriptor (0x06).
    pub const FORMAT_MJPEG: u8 = uvc_if::descriptors::VsDescriptorSubtype::FormatMjpeg as u8;
    /// Motion-JPEG frame descriptor (0x07).
    pub const FRAME_MJPEG: u8 = uvc_if::descriptors::VsDescriptorSubtype::FrameMjpeg as u8;
    /// MPEG-2 transport stream format descriptor (0x0A).
    pub const FORMAT_MPEG2TS: u8 = uvc_if::descriptors::VsDescriptorSubtype::FormatMpeg2Ts as u8;
    /// DV video format descriptor (0x0C).
    pub const FORMAT_DV: u8 = uvc_if::descriptors::VsDescriptorSubtype::FormatDv as u8;
    /// Color matching descriptor for primaries, transfer, and matrix values (0x0D).
    pub const COLORFORMAT: u8 = uvc_if::descriptors::VsDescriptorSubtype::Colorformat as u8;
    /// Frame-based compressed format descriptor (0x10).
    pub const FORMAT_FRAME_BASED: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::FormatFrameBased as u8;
    /// Frame descriptor for a frame-based compressed format (0x11).
    pub const FRAME_FRAME_BASED: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::FrameFrameBased as u8;
    /// Stream-based payload format descriptor (0x12).
    pub const FORMAT_STREAM_BASED: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::FormatStreamBased as u8;
    /// H.264 format descriptor (0x13).
    pub const FORMAT_H264: u8 = uvc_if::descriptors::VsDescriptorSubtype::FormatH264 as u8;
    /// H.264 frame descriptor (0x14).
    pub const FRAME_H264: u8 = uvc_if::descriptors::VsDescriptorSubtype::FrameH264 as u8;
    /// H.264 simulcast format descriptor (0x15).
    pub const FORMAT_H264_SIMULCAST: u8 =
        uvc_if::descriptors::VsDescriptorSubtype::FormatH264Simulcast as u8;
}

/// VideoStreaming control selector values (UVC Table A.9.7).
pub mod video_streaming_controls {
    /// Reserved VideoStreaming control selector (0x00).
    pub const UNDEFINED: u8 = uvc_if::descriptors::VideoStreamingControl::Undefined as u8;
    /// Negotiates streaming format, frame, and transfer parameters (0x01).
    pub const PROBE: u8 = uvc_if::descriptors::VideoStreamingControl::Probe as u8;
    /// Commits the parameters returned by the last probe (0x02).
    pub const COMMIT: u8 = uvc_if::descriptors::VideoStreamingControl::Commit as u8;
    /// Negotiates still-image capture parameters (0x03).
    pub const STILL_PROBE: u8 = uvc_if::descriptors::VideoStreamingControl::StillProbe as u8;
    /// Commits the negotiated still-image parameters (0x04).
    pub const STILL_COMMIT: u8 = uvc_if::descriptors::VideoStreamingControl::StillCommit as u8;
    /// Triggers a still-image capture (0x05).
    pub const STILL_IMAGE_TRIGGER: u8 =
        uvc_if::descriptors::VideoStreamingControl::StillImageTrigger as u8;
    /// Reads the current streaming error code (0x06).
    pub const STREAM_ERROR_CODE: u8 =
        uvc_if::descriptors::VideoStreamingControl::StreamErrorCode as u8;
    /// Requests that the encoder generate a key frame (0x07).
    pub const GENERATE_KEY_FRAME: u8 =
        uvc_if::descriptors::VideoStreamingControl::GenerateKeyFrame as u8;
    /// Requests an update of the current compressed frame segment (0x08).
    pub const UPDATE_FRAME_SEGMENT: u8 =
        uvc_if::descriptors::VideoStreamingControl::UpdateFrameSegment as u8;
    /// Gets or sets the stream synchronization delay (0x09).
    pub const SYNC_DELAY: u8 = uvc_if::descriptors::VideoStreamingControl::SyncDelay as u8;
}

/// Raw UVC terminal type codes (UVC Tables B.1 through B.4).
pub mod terminal_types {
    /// Vendor-specific USB terminal type (0x0100).
    pub const TT_VENDOR_SPECIFIC: u16 = uvc_if::descriptors::TerminalType::TtVendorSpecific as u16;
    /// USB streaming terminal type (0x0101).
    pub const TT_STREAMING: u16 = uvc_if::descriptors::TerminalType::TtStreaming as u16;
    /// Vendor-specific input terminal type (0x0200).
    pub const ITT_VENDOR_SPECIFIC: u16 =
        uvc_if::descriptors::TerminalType::IttVendorSpecific as u16;
    /// Camera input terminal type (0x0201).
    pub const ITT_CAMERA: u16 = uvc_if::descriptors::TerminalType::IttCamera as u16;
    /// Media-transport input terminal type (0x0202).
    pub const ITT_MEDIA_TRANSPORT_INPUT: u16 =
        uvc_if::descriptors::TerminalType::IttMediaTransportInput as u16;
    /// Vendor-specific output terminal type (0x0300).
    pub const OTT_VENDOR_SPECIFIC: u16 =
        uvc_if::descriptors::TerminalType::OttVendorSpecific as u16;
    /// Display output terminal type (0x0301).
    pub const OTT_DISPLAY: u16 = uvc_if::descriptors::TerminalType::OttDisplay as u16;
    /// Media-transport output terminal type (0x0302).
    pub const OTT_MEDIA_TRANSPORT_OUTPUT: u16 =
        uvc_if::descriptors::TerminalType::OttMediaTransportOutput as u16;
    /// Vendor-specific external terminal type (0x0400).
    pub const EXTERNAL_VENDOR_SPECIFIC: u16 =
        uvc_if::descriptors::TerminalType::ExternalVendorSpecific as u16;
    /// Composite video connector external terminal type (0x0401).
    pub const COMPOSITE_CONNECTOR: u16 =
        uvc_if::descriptors::TerminalType::CompositeConnector as u16;
    /// S-Video connector external terminal type (0x0402).
    pub const SVIDEO_CONNECTOR: u16 = uvc_if::descriptors::TerminalType::SvideoConnector as u16;
    /// Component video connector external terminal type (0x0403).
    pub const COMPONENT_CONNECTOR: u16 =
        uvc_if::descriptors::TerminalType::ComponentConnector as u16;
}

/// Raw USB and class-specific descriptor type values used by UVC.
pub mod descriptor_types {
    use usb_if::descriptor::DescriptorType;
    /// USB device descriptor type (0x01).
    pub const DEVICE: u8 = DescriptorType::DEVICE.0;
    /// USB configuration descriptor type (0x02).
    pub const CONFIGURATION: u8 = DescriptorType::CONFIGURATION.0;
    /// USB string descriptor type (0x03).
    pub const STRING: u8 = DescriptorType::STRING.0;
    /// USB interface descriptor type (0x04).
    pub const INTERFACE: u8 = DescriptorType::INTERFACE.0;
    /// USB endpoint descriptor type (0x05).
    pub const ENDPOINT: u8 = DescriptorType::ENDPOINT.0;
    /// Class-specific interface descriptor type used by UVC VC/VS descriptors (0x24).
    pub const CS_INTERFACE: u8 = DescriptorType::CLASS_SPECIFIC_INTERFACE.0;
    /// Class-specific endpoint descriptor type used by UVC endpoint descriptors (0x25).
    pub const CS_ENDPOINT: u8 = DescriptorType::CLASS_SPECIFIC_ENDPOINT.0;
}

/// Uncompressed video format GUIDs and the legacy `BGR24` alias.
pub mod format_guids {
    /// Re-exports the common uncompressed format GUIDs from `uvc_if`.
    pub use uvc_if::descriptors::format_guids::{NV12, RGB24, UYVY, YUY2};
    /// Historical `BGR24` name for the 24-bit BGR3 (BGR888) format GUID.
    pub const BGR24: [u8; 16] = uvc_if::descriptors::format_guids::BGR3;
}

/// Positional masks for fields in the UVC payload header information byte.
pub mod payload_header_flags {
    use uvc_if::payload::PayloadHeaderFlags;
    /// End-of-header indicator in `bmHeaderInfo` (bit 7, `0x80`).
    pub const EOH: u8 = PayloadHeaderFlags::EOH.bits();
    /// Device-reported error flag; consumers should discard the frame (bit 6, `0x40`).
    pub const ERR: u8 = PayloadHeaderFlags::ERR.bits();
    /// Still-image payload flag (bit 5, `0x20`).
    pub const STI: u8 = PayloadHeaderFlags::STI.bits();
    /// Reserved bit in `bmHeaderInfo` (bit 4, `0x10`).
    pub const RES: u8 = PayloadHeaderFlags::RES.bits();
    /// Source clock reference fields are present (bit 3, `0x08`).
    pub const SCR: u8 = PayloadHeaderFlags::SCR.bits();
    /// Presentation timestamp field is present (bit 2, `0x04`).
    pub const PTS: u8 = PayloadHeaderFlags::PTS.bits();
    /// Final payload packet of a video frame (bit 1, `0x02`).
    pub const EOF: u8 = PayloadHeaderFlags::EOF.bits();
    /// Frame identifier bit toggled between consecutive frames (bit 0, `0x01`).
    pub const FID: u8 = PayloadHeaderFlags::FID.bits();
}

/// Capability bits returned by the UVC `GET_INFO` control request.
pub mod control_capabilities {
    use uvc_if::descriptors::ControlCapabilities;
    /// Control supports reading its current value (`GET`, bit 0).
    pub const GET: u8 = ControlCapabilities::GET.bits();
    /// Control supports writing a new value (`SET`, bit 1).
    pub const SET: u8 = ControlCapabilities::SET.bits();
    /// Control is currently disabled (bit 2).
    pub const DISABLED: u8 = ControlCapabilities::DISABLED.bits();
    /// Control may change automatically without a host write (bit 3).
    pub const AUTOUPDATE: u8 = ControlCapabilities::AUTOUPDATE.bits();
    /// Control changes may be reported asynchronously by the device (bit 4).
    pub const ASYNCHRONOUS: u8 = ControlCapabilities::ASYNCHRONOUS.bits();
}
