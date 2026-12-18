use alloc::{vec, vec::Vec};

use anyhow::anyhow;
use bitflags::bitflags;
use log::trace;
use usb_if::err::USBError;

/// UVC class-specific request codes (UVC Table A.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RequestCode {
    /// Writes a control's current value (`SET_CUR`, 0x01).
    SetCur  = 0x01,
    /// Reads a control's current value (`GET_CUR`, 0x81).
    GetCur  = 0x81,
    /// Reads the minimum value supported by a control (`GET_MIN`, 0x82).
    GetMin  = 0x82,
    /// Reads the maximum value supported by a control (`GET_MAX`, 0x83).
    GetMax  = 0x83,
    /// Reads the resolution or smallest increment of a control (`GET_RES`, 0x84).
    GetRes  = 0x84,
    /// Reads the control payload length in bytes (`GET_LEN`, 0x85).
    GetLen  = 0x85,
    /// Reads control capability and state flags (`GET_INFO`, 0x86).
    GetInfo = 0x86,
    /// Reads a control's default value (`GET_DEF`, 0x87).
    GetDef  = 0x87,
}

/// UVC interface subclasses (UVC Table A.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InterfaceSubclass {
    /// Unspecified or unrecognized UVC interface subclass (0x00).
    Undefined      = 0x00,
    /// VideoControl interface carrying device topology and controls (0x01).
    VideoControl   = 0x01,
    /// VideoStreaming interface carrying format data and payload streams (0x02).
    VideoStreaming = 0x02,
    /// Video Interface Collection grouping a function's UVC interfaces (0x03).
    VideoInterfaceCollection = 0x03,
}

/// UVC interface protocol codes (UVC Table A.3).
pub mod protocol_codes {
    /// Undefined UVC interface protocol code (0x00).
    pub const UNDEFINED: u8 = 0x00;
}

/// VideoControl descriptor subtypes (UVC Table A.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VcDescriptorSubtype {
    /// Reserved or unrecognized VideoControl descriptor subtype.
    Undefined      = 0x00,
    /// VideoControl header carrying version, clock, and interface collection data.
    Header         = 0x01,
    /// Input terminal introducing a video source into the topology.
    InputTerminal  = 0x02,
    /// Output terminal terminating the topology or feeding a streaming interface.
    OutputTerminal = 0x03,
    /// Selector unit choosing one of several input sources.
    SelectorUnit   = 0x04,
    /// Processing unit exposing image adjustment controls.
    ProcessingUnit = 0x05,
    /// Vendor-specific extension unit.
    ExtensionUnit  = 0x06,
}

/// VideoStreaming descriptor subtypes (UVC Table A.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VsDescriptorSubtype {
    /// Reserved or unrecognized VideoStreaming descriptor subtype.
    Undefined           = 0x00,
    /// VideoStreaming input header listing formats and the streaming endpoint.
    InputHeader         = 0x01,
    /// VideoStreaming output header for host-to-device streams.
    OutputHeader        = 0x02,
    /// Still-image frame descriptor.
    StillImageFrame     = 0x03,
    /// Uncompressed video format descriptor.
    FormatUncompressed  = 0x04,
    /// Frame descriptor for an uncompressed video format.
    FrameUncompressed   = 0x05,
    /// Motion-JPEG format descriptor.
    FormatMjpeg         = 0x06,
    /// Frame descriptor for a Motion-JPEG format.
    FrameMjpeg          = 0x07,
    /// MPEG-2 transport stream format descriptor.
    FormatMpeg2Ts       = 0x0A,
    /// DV video format descriptor.
    FormatDv            = 0x0C,
    /// Color matching descriptor defining primaries, transfer, and matrix values.
    Colorformat         = 0x0D,
    /// Frame-based compressed format descriptor.
    FormatFrameBased    = 0x10,
    /// Frame descriptor for a frame-based compressed format.
    FrameFrameBased     = 0x11,
    /// Stream-based payload format descriptor.
    FormatStreamBased   = 0x12,
    /// H.264 format descriptor.
    FormatH264          = 0x13,
    /// Frame descriptor for an H.264 format.
    FrameH264           = 0x14,
    /// H.264 simulcast format descriptor.
    FormatH264Simulcast = 0x15,
}

/// VideoStreaming control selectors (UVC Table A.9.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoStreamingControl {
    /// Reserved or unrecognized VideoStreaming control selector.
    Undefined          = 0x00,
    /// Negotiates format, frame, and transfer parameters without starting the stream.
    Probe              = 0x01,
    /// Commits the parameters last returned by the device in response to `Probe`.
    Commit             = 0x02,
    /// Negotiates parameters for still-image capture.
    StillProbe         = 0x03,
    /// Commits the previously negotiated still-image parameters.
    StillCommit        = 0x04,
    /// Triggers a still-image capture.
    StillImageTrigger  = 0x05,
    /// Reads the device's current streaming error code.
    StreamErrorCode    = 0x06,
    /// Requests generation of a key frame from the encoder.
    GenerateKeyFrame   = 0x07,
    /// Requests an update of the current compressed frame segment.
    UpdateFrameSegment = 0x08,
    /// Gets or sets the stream synchronization delay.
    SyncDelay          = 0x09,
}

/// UVC terminal types (UVC Tables B.1 through B.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum TerminalType {
    /// Vendor-specific USB terminal type (0x0100).
    TtVendorSpecific   = 0x0100,
    /// USB streaming terminal type (0x0101).
    TtStreaming        = 0x0101,
    /// Vendor-specific input terminal type (0x0200).
    IttVendorSpecific  = 0x0200,
    /// Camera input terminal type (0x0201).
    IttCamera          = 0x0201,
    /// Media-transport input terminal type (0x0202).
    IttMediaTransportInput = 0x0202,
    /// Vendor-specific output terminal type (0x0300).
    OttVendorSpecific  = 0x0300,
    /// Display output terminal type (0x0301).
    OttDisplay         = 0x0301,
    /// Media-transport output terminal type (0x0302).
    OttMediaTransportOutput = 0x0302,
    /// Vendor-specific external terminal type (0x0400).
    ExternalVendorSpecific = 0x0400,
    /// Composite video connector external terminal type (0x0401).
    CompositeConnector = 0x0401,
    /// S-Video connector external terminal type (0x0402).
    SvideoConnector    = 0x0402,
    /// Component video connector external terminal type (0x0403).
    ComponentConnector = 0x0403,
}

/// Uncompressed video format GUIDs.
pub mod format_guids {
    /// UVC GUID for packed YUY2 (YUYV) 4:2:2 video.
    pub const YUY2: [u8; 16] = [
        0x59, 0x55, 0x59, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    /// UVC GUID for semi-planar NV12 4:2:0 video.
    pub const NV12: [u8; 16] = [
        0x4e, 0x56, 0x31, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    /// UVC GUID for the 24-bit RGB3 (RGB888) format.
    pub const RGB24: [u8; 16] = [
        0x52, 0x47, 0x42, 0x33, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];

    /// UVC GUID for packed UYVY 4:2:2 video.
    pub const UYVY: [u8; 16] = [
        0x55, 0x59, 0x56, 0x59, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    /// UVC GUID for the 8-bit Y800 grayscale format.
    pub const GREY: [u8; 16] = [
        0x59, 0x38, 0x30, 0x30, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    /// GUID for the legacy 24-bit BGR24 uncompressed format.
    pub const BGR24: [u8; 16] = [
        0x7d, 0xeb, 0x36, 0xe4, 0x4f, 0x52, 0xce, 0x11, 0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b, 0xa7,
        0x70,
    ];
    /// UVC GUID for the 24-bit BGR3 (BGR888) four-character-code format.
    pub const BGR3: [u8; 16] = [
        0x42, 0x47, 0x52, 0x33, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    /// GUID for the 32-bit XBGR32 (BGRX8888) uncompressed format.
    pub const XBGR32: [u8; 16] = [
        0x7e, 0xeb, 0x36, 0xe4, 0x4f, 0x52, 0xce, 0x11, 0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b, 0xa7,
        0x70,
    ];
}

bitflags! {
    /// UVC control capability flags returned by `GET_INFO`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ControlCapabilities: u8 {
        /// The control supports reading its current value (bit 0).
        const GET = 1 << 0;
        /// The control supports writing a new value (bit 1).
        const SET = 1 << 1;
        /// The control is currently disabled (bit 2).
        const DISABLED = 1 << 2;
        /// The control value may change automatically without a host write (bit 3).
        const AUTOUPDATE = 1 << 3;
        /// Control changes may be reported asynchronously by the device (bit 4).
        const ASYNCHRONOUS = 1 << 4;
    }
}

impl From<u8> for InterfaceSubclass {
    fn from(v: u8) -> Self {
        match v {
            0x01 => Self::VideoControl,
            0x02 => Self::VideoStreaming,
            0x03 => Self::VideoInterfaceCollection,
            _ => Self::Undefined,
        }
    }
}

impl From<u8> for VcDescriptorSubtype {
    fn from(v: u8) -> Self {
        match v {
            0x01 => Self::Header,
            0x02 => Self::InputTerminal,
            0x03 => Self::OutputTerminal,
            0x04 => Self::SelectorUnit,
            0x05 => Self::ProcessingUnit,
            0x06 => Self::ExtensionUnit,
            _ => Self::Undefined,
        }
    }
}

impl From<u8> for VsDescriptorSubtype {
    fn from(v: u8) -> Self {
        match v {
            0x01 => Self::InputHeader,
            0x02 => Self::OutputHeader,
            0x03 => Self::StillImageFrame,
            0x04 => Self::FormatUncompressed,
            0x05 => Self::FrameUncompressed,
            0x06 => Self::FormatMjpeg,
            0x07 => Self::FrameMjpeg,
            0x0A => Self::FormatMpeg2Ts,
            0x0C => Self::FormatDv,
            0x0D => Self::Colorformat,
            0x10 => Self::FormatFrameBased,
            0x11 => Self::FrameFrameBased,
            0x12 => Self::FormatStreamBased,
            0x13 => Self::FormatH264,
            0x14 => Self::FrameH264,
            0x15 => Self::FormatH264Simulcast,
            _ => Self::Undefined,
        }
    }
}

impl From<RequestCode> for u8 {
    fn from(v: RequestCode) -> u8 {
        v as u8
    }
}

impl From<InterfaceSubclass> for u8 {
    fn from(v: InterfaceSubclass) -> u8 {
        v as u8
    }
}

impl From<VideoStreamingControl> for u8 {
    fn from(v: VideoStreamingControl) -> u8 {
        v as u8
    }
}

impl From<TerminalType> for u16 {
    fn from(v: TerminalType) -> u16 {
        v as u16
    }
}

impl From<RequestCode> for usb_if::transfer::Request {
    fn from(v: RequestCode) -> Self {
        (v as u8).into()
    }
}

fn checked_descriptor(data: &[u8], minimum: usize) -> Result<&[u8], USBError> {
    let length = data.first().copied().unwrap_or(0) as usize;
    if length < minimum || length > data.len() {
        return Err(anyhow!(
            "UVC descriptor length {length} is invalid for {} received bytes (minimum {minimum})",
            data.len()
        )
        .into());
    }
    Ok(&data[..length])
}

/// Parser for class-specific UVC descriptors.
pub struct DescriptorParser;

impl DescriptorParser {
    /// Creates a stateless parser for class-specific UVC descriptors.
    pub fn new() -> Self {
        Self
    }

    /// Parses a UVC input terminal descriptor from `data`.
    ///
    /// The declared `bLength` must fit `data` and be at least 15 bytes. Camera
    /// terminals (`wTerminalType == IttCamera`) of at least 18 bytes are
    /// returned as [`InputTerminalDescriptor::Camera`]; other terminals and
    /// shorter camera descriptors are returned as
    /// [`InputTerminalDescriptor::Generic`]. Camera controls are copied only
    /// when the declared length covers `bControlSize` bytes.
    ///
    /// Returns a [`USBError`] if the declared descriptor length is below 15
    /// bytes or exceeds the supplied buffer.
    pub fn parse_input_terminal(&self, data: &[u8]) -> Result<InputTerminalDescriptor, USBError> {
        let data = checked_descriptor(data, 15)?;

        let length = data[0] as usize;
        let terminal_id = data[3];
        let terminal_type = u16::from_le_bytes([data[4], data[5]]);
        let associated_terminal = data[6];

        trace!(
            "Input Terminal: ID={terminal_id}, type=0x{terminal_type:04x}, \
             associated={associated_terminal}"
        );

        if terminal_type == TerminalType::IttCamera.into() && length >= 18 {
            let objective_focal_length_min = u16::from_le_bytes([data[8], data[9]]);
            let objective_focal_length_max = u16::from_le_bytes([data[10], data[11]]);
            let ocular_focal_length = u16::from_le_bytes([data[12], data[13]]);
            let controls_size = data[14] as usize;

            let controls = if length >= 15 + controls_size {
                data[15..15 + controls_size].to_vec()
            } else {
                vec![]
            };

            Ok(InputTerminalDescriptor::Camera {
                length,
                terminal_id,
                terminal_type,
                associated_terminal,
                objective_focal_length_min,
                objective_focal_length_max,
                ocular_focal_length,
                controls,
            })
        } else {
            Ok(InputTerminalDescriptor::Generic {
                length,
                terminal_id,
                terminal_type,
                associated_terminal,
            })
        }
    }

    /// Parses a UVC processing unit descriptor from `data`.
    ///
    /// The declared `bLength` must fit `data` and be at least 10 bytes, and it
    /// must include the fixed eight-byte header plus `bControlSize` control
    /// bitmap bytes. Returns [`USBError`] when either length check fails.
    pub fn parse_processing_unit(&self, data: &[u8]) -> Result<ProcessingUnitDescriptor, USBError> {
        let data = checked_descriptor(data, 10)?;

        let length = data[0] as usize;
        let unit_id = data[3];
        let source_id = data[4];
        let max_multiplier = u16::from_le_bytes([data[5], data[6]]);
        let controls_size = data[7] as usize;

        if length < 8 + controls_size {
            Err(anyhow!("Processing unit controls data incomplete"))?;
        }

        let controls = data[8..8 + controls_size].to_vec();

        trace!(
            "Processing Unit: ID={unit_id}, source={source_id}, max_mult={max_multiplier}, \
             controls={controls:02x?}"
        );

        Ok(ProcessingUnitDescriptor {
            length,
            unit_id,
            source_id,
            max_multiplier,
            controls,
        })
    }

    /// Parses a fixed-layout uncompressed format descriptor from `data`.
    ///
    /// The declared `bLength` must fit `data` and be at least 27 bytes.
    /// Returns [`USBError`] if the declared descriptor is truncated.
    pub fn parse_uncompressed_format(
        &self,
        data: &[u8],
    ) -> Result<UncompressedFormatDescriptor, USBError> {
        let data = checked_descriptor(data, 27)?;

        let length = data[0] as usize;
        let format_index = data[3];
        let num_frame_descriptors = data[4];
        let mut guid = [0u8; 16];
        guid.copy_from_slice(&data[5..21]);
        let bits_per_pixel = data[21];
        let default_frame_index = data[22];
        let aspect_ratio_x = data[23];
        let aspect_ratio_y = data[24];
        let interlace_flags = data[25];
        let copy_protect = data[26];

        trace!(
            "Uncompressed Format: index={format_index}, frames={num_frame_descriptors}, \
             GUID={guid:02x?}, bpp={bits_per_pixel}"
        );

        Ok(UncompressedFormatDescriptor {
            length,
            format_index,
            num_frame_descriptors,
            guid,
            bits_per_pixel,
            default_frame_index,
            aspect_ratio_x,
            aspect_ratio_y,
            interlace_flags,
            copy_protect,
        })
    }

    /// Parses a UVC frame descriptor and its advertised frame intervals.
    ///
    /// The declared `bLength` must fit `data` and be at least 26 bytes.
    /// Continuous intervals (`bFrameIntervalType == 0`) are decoded as
    /// `[minimum, maximum, step]` when at least 12 trailing bytes are present;
    /// positive types decode up to that many discrete intervals.
    ///
    /// Returns [`USBError`] when the declared descriptor length is invalid.
    pub fn parse_frame_descriptor(&self, data: &[u8]) -> Result<FrameDescriptor, USBError> {
        let data = checked_descriptor(data, 26)?;

        let length = data[0] as usize;
        let frame_index = data[3];
        let capabilities = data[4];
        let width = u16::from_le_bytes([data[5], data[6]]);
        let height = u16::from_le_bytes([data[7], data[8]]);
        let min_bit_rate = u32::from_le_bytes([data[9], data[10], data[11], data[12]]);
        let max_bit_rate = u32::from_le_bytes([data[13], data[14], data[15], data[16]]);
        let max_video_frame_buffer_size =
            u32::from_le_bytes([data[17], data[18], data[19], data[20]]);
        let default_frame_interval = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
        let frame_interval_type = data[25];

        trace!(
            "Frame: {width}x{height}, bitrate={min_bit_rate}-{max_bit_rate}, \
             buffer_size={max_video_frame_buffer_size}, interval={default_frame_interval}, \
             type={frame_interval_type}"
        );

        let mut frame_intervals = Vec::new();
        let mut pos = 26;

        match frame_interval_type {
            0 if length >= pos + 12 => {
                let min_frame_interval =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                let max_frame_interval = u32::from_le_bytes([
                    data[pos + 4],
                    data[pos + 5],
                    data[pos + 6],
                    data[pos + 7],
                ]);
                let step_frame_interval = u32::from_le_bytes([
                    data[pos + 8],
                    data[pos + 9],
                    data[pos + 10],
                    data[pos + 11],
                ]);

                frame_intervals = vec![min_frame_interval, max_frame_interval, step_frame_interval];
            }
            n if n > 0 => {
                for _ in 0..n {
                    if pos + 4 <= length {
                        let interval = u32::from_le_bytes([
                            data[pos],
                            data[pos + 1],
                            data[pos + 2],
                            data[pos + 3],
                        ]);
                        frame_intervals.push(interval);
                        pos += 4;
                    }
                }
            }
            _ => {}
        }

        Ok(FrameDescriptor {
            length,
            frame_index,
            capabilities,
            width,
            height,
            min_bit_rate,
            max_bit_rate,
            max_video_frame_buffer_size,
            default_frame_interval,
            frame_interval_type,
            frame_intervals,
        })
    }

    /// Parses a VideoStreaming input header descriptor.
    ///
    /// The declared `bLength` must fit `data`, be at least 13 bytes, and cover
    /// `13 + bControlSize * bNumFormats` bytes. A zero `bNumFormats` value is
    /// rejected. Returns [`USBError`] if any of these checks fail.
    pub fn parse_input_header(&self, data: &[u8]) -> Result<InputHeaderDescriptor, USBError> {
        let data = checked_descriptor(data, 13)?;
        let length = data.len();
        // The caller identifies the CS_INTERFACE input header.
        let num_formats = data[3];
        let total_length = u16::from_le_bytes([data[4], data[5]]);
        let endpoint_address = data[6];
        let info = data[7];
        let terminal_link = data[8];
        let still_capture_method = data[9];
        let trigger_support = data[10];
        let trigger_usage = data[11];
        let control_size = data[12] as usize;

        // bLength includes the control array for every advertised format.
        let expected = 13usize + control_size * num_formats as usize;
        if length < expected {
            Err(anyhow!(
                "InputHeader bLength {length} smaller than 13+p*n {expected}"
            ))?;
        }
        if num_formats == 0 {
            Err(anyhow!("InputHeader bNumFormats is 0"))?;
        }

        let controls = data[13..expected].to_vec();

        trace!(
            "InputHeader: formats={num_formats}, total={total_length}, \
             ep=0x{endpoint_address:02x}, link={terminal_link}, \
             still_method={still_capture_method}, controls={controls:02x?}"
        );

        Ok(InputHeaderDescriptor {
            length,
            num_formats,
            total_length,
            endpoint_address,
            info,
            terminal_link,
            still_capture_method,
            trigger_support,
            trigger_usage,
            control_size: control_size as u8,
            controls,
        })
    }

    /// Parses a VideoStreaming output header descriptor.
    ///
    /// The declared `bLength` must fit `data`, be at least 9 bytes, and cover
    /// `9 + bControlSize * bNumFormats` bytes. Returns [`USBError`] when these
    /// length checks fail.
    pub fn parse_output_header(&self, data: &[u8]) -> Result<OutputHeaderDescriptor, USBError> {
        let data = checked_descriptor(data, 9)?;
        let length = data.len();
        let num_formats = data[3];
        let total_length = u16::from_le_bytes([data[4], data[5]]);
        let endpoint_address = data[6];
        let terminal_link = data[7];
        let control_size = data[8] as usize;

        let expected = 9usize + control_size * num_formats as usize;
        if length < expected {
            Err(anyhow!(
                "OutputHeader bLength {length} smaller than 9+p*n {expected}"
            ))?;
        }

        let controls = data[9..expected].to_vec();

        trace!(
            "OutputHeader: formats={num_formats}, total={total_length}, \
             ep=0x{endpoint_address:02x}, link={terminal_link}, controls={controls:02x?}"
        );

        Ok(OutputHeaderDescriptor {
            length,
            num_formats,
            total_length,
            endpoint_address,
            terminal_link,
            control_size: control_size as u8,
            controls,
        })
    }

    /// Parses a VideoControl interface header descriptor.
    ///
    /// The declared `bLength` must fit `data` and be at least 12 bytes.
    /// Interface numbers are accepted even when the device's `bInCollection`
    /// count exceeds the bytes present in the descriptor, retaining all
    /// available entries. Returns [`USBError`] when the base header is invalid.
    pub fn parse_vc_header(&self, data: &[u8]) -> Result<VcHeaderDescriptor, USBError> {
        let data = checked_descriptor(data, 12)?;
        let length = data.len();
        let bcd_uvc = u16::from_le_bytes([data[3], data[4]]);
        let total_length = u16::from_le_bytes([data[5], data[6]]);
        let clock_frequency = u32::from_le_bytes([data[7], data[8], data[9], data[10]]);
        let in_collection = data[11];
        // Some devices report bInCollection without including all interface numbers.
        let interface_numbers = if data.len() >= 12 + in_collection as usize {
            data[12..12 + in_collection as usize].to_vec()
        } else if length > 12 {
            data[12..length].to_vec()
        } else {
            vec![]
        };

        trace!(
            "VC Header: bcd=0x{bcd_uvc:04x}, total={total_length}, clk={clock_frequency}, \
             in_col={in_collection}, ifs={interface_numbers:02x?}"
        );

        Ok(VcHeaderDescriptor {
            length,
            bcd_uvc,
            total_length,
            clock_frequency,
            in_collection,
            interface_numbers,
        })
    }

    /// Convert a 100 ns frame interval to frames per second.
    pub fn interval_to_fps(interval: u32) -> u32 {
        10_000_000u32.checked_div(interval).unwrap_or(0)
    }

    /// Convert frames per second to a 100 ns frame interval.
    pub fn fps_to_interval(fps: u32) -> u32 {
        10_000_000u32.checked_div(fps).unwrap_or(0)
    }
}

/// Parsed VideoControl input terminal.
#[derive(Debug, Clone)]
pub enum InputTerminalDescriptor {
    /// Camera input terminal with focal-length fields and control bitmap.
    Camera {
        /// Declared descriptor length in bytes (`bLength`).
        length: usize,
        /// Unique terminal ID within the VideoControl interface (`bTerminalID`).
        terminal_id: u8,
        /// UVC terminal type code (`wTerminalType`), normally `IttCamera`.
        terminal_type: u16,
        /// ID of the associated terminal (`bAssocTerminal`), or 0 when unassociated.
        associated_terminal: u8,
        /// Minimum objective focal length, in millimeters (`wObjectiveFocalLengthMin`).
        objective_focal_length_min: u16,
        /// Maximum objective focal length, in millimeters (`wObjectiveFocalLengthMax`).
        objective_focal_length_max: u16,
        /// Ocular focal length, in millimeters (`wOcularFocalLength`).
        ocular_focal_length: u16,
        /// Raw camera control bitmap (`bmControls`); its bits advertise the
        /// selectors defined in [`camera_terminal_controls`].
        controls: Vec<u8>,
    },
    /// Input terminal carrying only the common identifying fields.
    Generic {
        /// Declared descriptor length in bytes (`bLength`).
        length: usize,
        /// Unique terminal ID within the VideoControl interface (`bTerminalID`).
        terminal_id: u8,
        /// UVC terminal type code (`wTerminalType`).
        terminal_type: u16,
        /// ID of the associated terminal (`bAssocTerminal`), or 0 when unassociated.
        associated_terminal: u8,
    },
}

/// Parsed VideoControl processing unit.
#[derive(Debug, Clone)]
pub struct ProcessingUnitDescriptor {
    /// Declared descriptor length in bytes (`bLength`).
    pub length: usize,
    /// Unique processing unit ID within the VideoControl topology (`bUnitID`).
    pub unit_id: u8,
    /// ID of the terminal or unit feeding this processing unit (`bSourceID`).
    pub source_id: u8,
    /// Maximum digital magnification multiplier reported by the unit (`wMaxMultiplier`).
    pub max_multiplier: u16,
    /// Raw processing-unit control bitmap (`bmControls`); its bits advertise
    /// the selectors defined in [`processing_unit_controls`].
    pub controls: Vec<u8>,
}

/// Parsed uncompressed format descriptor.
#[derive(Debug, Clone)]
pub struct UncompressedFormatDescriptor {
    /// Declared descriptor length in bytes (`bLength`).
    pub length: usize,
    /// One-based format index within the VideoStreaming interface (`bFormatIndex`).
    pub format_index: u8,
    /// Number of frame descriptors associated with this format
    /// (`bNumFrameDescriptors`).
    pub num_frame_descriptors: u8,
    /// 16-byte uncompressed-format GUID (`guidFormat`).
    pub guid: [u8; 16],
    /// Bits stored per pixel in the uncompressed format (`bBitsPerPixel`).
    pub bits_per_pixel: u8,
    /// One-based index of the default frame descriptor (`bDefaultFrameIndex`).
    pub default_frame_index: u8,
    /// Horizontal component of the pixel aspect ratio (`bAspectRatioX`).
    pub aspect_ratio_x: u8,
    /// Vertical component of the pixel aspect ratio (`bAspectRatioY`).
    pub aspect_ratio_y: u8,
    /// Raw interface flags describing interlacing and field order (`bmInterlaceFlags`).
    pub interlace_flags: u8,
    /// Copy-protection setting advertised for this format (`bCopyProtect`).
    pub copy_protect: u8,
}

/// Parsed video frame descriptor and supported intervals.
#[derive(Debug, Clone)]
pub struct FrameDescriptor {
    /// Declared descriptor length in bytes (`bLength`).
    pub length: usize,
    /// One-based frame descriptor index within its parent format (`bFrameIndex`).
    pub frame_index: u8,
    /// Raw frame capability bits (`bmCapabilities`).
    pub capabilities: u8,
    /// Frame width in pixels (`wWidth`).
    pub width: u16,
    /// Frame height in pixels (`wHeight`).
    pub height: u16,
    /// Minimum stream bit rate in bits per second (`dwMinBitRate`).
    pub min_bit_rate: u32,
    /// Maximum stream bit rate in bits per second (`dwMaxBitRate`).
    pub max_bit_rate: u32,
    /// Maximum bytes required to hold one frame (`dwMaxVideoFrameBufferSize`).
    pub max_video_frame_buffer_size: u32,
    /// Default frame interval in 100 ns units (`dwDefaultFrameInterval`).
    pub default_frame_interval: u32,
    /// Frame interval encoding (`bFrameIntervalType`): 0 for continuous mode
    /// and a positive count for discrete intervals.
    pub frame_interval_type: u8,
    /// Frame intervals in 100 ns units. Continuous mode stores
    /// `[minimum, maximum, step]`; discrete mode stores each listed interval.
    pub frame_intervals: Vec<u32>,
}

/// Parsed VideoStreaming input header.
#[derive(Debug, Clone)]
pub struct InputHeaderDescriptor {
    /// Declared descriptor length in bytes (`bLength`).
    pub length: usize,
    /// Number of format descriptors in the VideoStreaming interface (`bNumFormats`).
    pub num_formats: u8,
    /// Total length in bytes of class-specific descriptors in this interface
    /// (`wTotalLength`).
    pub total_length: u16,
    /// USB endpoint address of the isochronous video stream (`bEndpointAddress`).
    pub endpoint_address: u8,
    /// Raw streaming capability bits (`bmInfo`).
    pub info: u8,
    /// ID of the terminal connected to this streaming interface (`bTerminalLink`).
    pub terminal_link: u8,
    /// Still-image capture method advertised by the device (`bStillCaptureMethod`).
    pub still_capture_method: u8,
    /// Hardware trigger support (`bTriggerSupport`; 0 = unsupported, 1 = supported).
    pub trigger_support: u8,
    /// Trigger usage mode advertised by the device (`bTriggerUsage`).
    pub trigger_usage: u8,
    /// Size in bytes of each format's control bitmap (`bControlSize`).
    pub control_size: u8,
    /// Concatenated format control bitmaps (`bmaControls`) with
    /// `control_size * num_formats` bytes.
    pub controls: Vec<u8>,
}

/// Parsed VideoStreaming output header.
#[derive(Debug, Clone)]
pub struct OutputHeaderDescriptor {
    /// Declared descriptor length in bytes (`bLength`).
    pub length: usize,
    /// Number of format descriptors in the output streaming interface (`bNumFormats`).
    pub num_formats: u8,
    /// Total length in bytes of class-specific descriptors in this interface
    /// (`wTotalLength`).
    pub total_length: u16,
    /// USB endpoint address of the output payload stream (`bEndpointAddress`).
    pub endpoint_address: u8,
    /// ID of the terminal connected to this streaming interface (`bTerminalLink`).
    pub terminal_link: u8,
    /// Size in bytes of each format's control bitmap (`bControlSize`).
    pub control_size: u8,
    /// Concatenated format control bitmaps (`bmaControls`) with
    /// `control_size * num_formats` bytes.
    pub controls: Vec<u8>,
}

/// Parsed VideoControl header.
#[derive(Debug, Clone)]
pub struct VcHeaderDescriptor {
    /// Declared descriptor length in bytes (`bLength`).
    pub length: usize,
    /// UVC specification version in binary-coded decimal (`bcdUVC`), such as
    /// `0x0110` for version 1.10.
    pub bcd_uvc: u16,
    /// Total length in bytes of class-specific VideoControl descriptors
    /// (`wTotalLength`).
    pub total_length: u16,
    /// Device clock frequency in Hz (`dwClockFrequency`).
    pub clock_frequency: u32,
    /// Number of VideoStreaming interfaces in this collection (`bInCollection`).
    pub in_collection: u8,
    /// Interface numbers in the streaming collection (`baInterfaceNr`).
    pub interface_numbers: Vec<u8>,
}

/// Camera terminal control selector values (UVC Table A.9.4).
pub mod camera_terminal_controls {
    /// Reserved camera terminal control selector (0x00).
    pub const UNDEFINED: u8 = 0x00;
    /// Selects interleaved or progressive scanning mode (0x01).
    pub const SCANNING_MODE: u8 = 0x01;
    /// Selects manual and automatic exposure modes (0x02).
    pub const AE_MODE: u8 = 0x02;
    /// Controls auto-exposure priority between frame rate and exposure time (0x03).
    pub const AE_PRIORITY: u8 = 0x03;
    /// Absolute exposure time in 100 µs units (0x04).
    pub const EXPOSURE_TIME_ABSOLUTE: u8 = 0x04;
    /// Relative exposure-time adjustment (0x05).
    pub const EXPOSURE_TIME_RELATIVE: u8 = 0x05;
    /// Absolute focus distance (0x06).
    pub const FOCUS_ABSOLUTE: u8 = 0x06;
    /// Relative focus adjustment (0x07).
    pub const FOCUS_RELATIVE: u8 = 0x07;
    /// Enables or disables automatic focus (0x08).
    pub const FOCUS_AUTO: u8 = 0x08;
    /// Absolute iris or lens-aperture control (0x09).
    pub const IRIS_ABSOLUTE: u8 = 0x09;
    /// Relative iris adjustment (0x0A).
    pub const IRIS_RELATIVE: u8 = 0x0A;
    /// Absolute optical zoom control (0x0B).
    pub const ZOOM_ABSOLUTE: u8 = 0x0B;
    /// Relative optical zoom adjustment (0x0C).
    pub const ZOOM_RELATIVE: u8 = 0x0C;
    /// Absolute pan and tilt control (0x0D).
    pub const PANTILT_ABSOLUTE: u8 = 0x0D;
    /// Relative pan and tilt adjustment (0x0E).
    pub const PANTILT_RELATIVE: u8 = 0x0E;
    /// Absolute camera roll control (0x0F).
    pub const ROLL_ABSOLUTE: u8 = 0x0F;
    /// Relative camera roll adjustment (0x10).
    pub const ROLL_RELATIVE: u8 = 0x10;
    /// Privacy control that disables video capture when enabled (0x11).
    pub const PRIVACY: u8 = 0x11;
    /// Simplified focus control introduced by UVC 1.5 (0x12).
    pub const FOCUS_SIMPLE: u8 = 0x12;
    /// Digital window selection control introduced by UVC 1.5 (0x13).
    pub const DIGITAL_WINDOW: u8 = 0x13;
    /// Region-of-interest control introduced by UVC 1.5 (0x14).
    pub const REGION_OF_INTEREST: u8 = 0x14;
}

/// Processing unit control selector values (UVC Table A.9.5).
pub mod processing_unit_controls {
    /// Reserved processing unit control selector (0x00).
    pub const UNDEFINED: u8 = 0x00;
    /// Backlight compensation level (0x01).
    pub const BACKLIGHT_COMPENSATION: u8 = 0x01;
    /// Image brightness (0x02).
    pub const BRIGHTNESS: u8 = 0x02;
    /// Image contrast (0x03).
    pub const CONTRAST: u8 = 0x03;
    /// Analog or digital gain (0x04).
    pub const GAIN: u8 = 0x04;
    /// Anti-flicker power-line frequency selection (0x05).
    pub const POWER_LINE_FREQUENCY: u8 = 0x05;
    /// Image hue (0x06).
    pub const HUE: u8 = 0x06;
    /// Color saturation (0x07).
    pub const SATURATION: u8 = 0x07;
    /// Image sharpness (0x08).
    pub const SHARPNESS: u8 = 0x08;
    /// Gamma correction value (0x09).
    pub const GAMMA: u8 = 0x09;
    /// White-balance color temperature in kelvin (0x0A).
    pub const WHITE_BALANCE_TEMPERATURE: u8 = 0x0A;
    /// Automatic white-balance temperature control (0x0B).
    pub const WHITE_BALANCE_TEMPERATURE_AUTO: u8 = 0x0B;
    /// Manual red/blue white-balance component control (0x0C).
    pub const WHITE_BALANCE_COMPONENT: u8 = 0x0C;
    /// Automatic white-balance component control (0x0D).
    pub const WHITE_BALANCE_COMPONENT_AUTO: u8 = 0x0D;
    /// Digital magnification multiplier (0x0E).
    pub const DIGITAL_MULTIPLIER: u8 = 0x0E;
    /// Maximum digital magnification multiplier (0x0F).
    pub const DIGITAL_MULTIPLIER_LIMIT: u8 = 0x0F;
    /// Automatic hue control (0x10).
    pub const HUE_AUTO: u8 = 0x10;
    /// Analog video standard selection (0x11).
    pub const ANALOG_VIDEO_STANDARD: u8 = 0x11;
    /// Analog video lock-status readout (0x12).
    pub const ANALOG_LOCK_STATUS: u8 = 0x12;
    /// Automatic contrast control (0x13).
    pub const CONTRAST_AUTO: u8 = 0x13;
}

impl Default for DescriptorParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claimed_length_must_fit_received_descriptor() {
        let truncated_camera_terminal = [18, 0x24, 0x02, 1, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 3];
        assert!(
            DescriptorParser::new()
                .parse_input_terminal(&truncated_camera_terminal)
                .is_err()
        );
    }
}
