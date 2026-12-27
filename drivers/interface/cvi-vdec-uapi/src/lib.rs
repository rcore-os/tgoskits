//! SG2002 video-decoder userspace ABI.
//!
//! The command numbers and `repr(C)` layouts in this crate mirror Sophgo's
//! 64-bit `cvi_vc_dec` Linux interface. Vendor commands deliberately use
//! `_IO('V', nr)` even when the argument points at a structure.

#![no_std]

use bytemuck::{Pod, Zeroable};

/// Decoder device path used by channel zero.
pub const CVI_VDEC_DEVICE_0: &str = "/dev/cvi_vc_dec0";

const CVI_VC_DRV_IOCTL_MAGIC: u32 = b'V' as u32;

const fn vdec_ioctl(number: u32) -> u32 {
    (CVI_VC_DRV_IOCTL_MAGIC << 8) | number
}

/// Creates the decoder channel from a user-supplied [`VdecChnAttr`].
pub const CVI_VC_VDEC_CREATE_CHN: u32 = vdec_ioctl(47);
/// Destroys the decoder channel and releases its resources.
pub const CVI_VC_VDEC_DESTROY_CHN: u32 = vdec_ioctl(48);
/// Copies the active [`VdecChnAttr`] to user memory.
pub const CVI_VC_VDEC_GET_CHN_ATTR: u32 = vdec_ioctl(49);
/// Replaces channel attributes from a user-supplied [`VdecChnAttr`] while stopped.
pub const CVI_VC_VDEC_SET_CHN_ATTR: u32 = vdec_ioctl(50);
/// Starts accepting encoded streams on the decoder channel.
pub const CVI_VC_VDEC_START_RECV_STREAM: u32 = vdec_ioctl(51);
/// Stops accepting streams once outstanding decoded frames are released.
pub const CVI_VC_VDEC_STOP_RECV_STREAM: u32 = vdec_ioctl(52);
/// Writes current [`VdecChnStatus`] counters and dimensions to user memory.
pub const CVI_VC_VDEC_QUERY_STATUS: u32 = vdec_ioctl(53);
/// Resets channel state, pending frames, and counters while keeping it created.
pub const CVI_VC_VDEC_RESET_CHN: u32 = vdec_ioctl(54);
/// Applies output parameters from a user-supplied [`VdecChnParam`] while stopped.
pub const CVI_VC_VDEC_SET_CHN_PARAM: u32 = vdec_ioctl(55);
/// Copies the active [`VdecChnParam`] to user memory.
pub const CVI_VC_VDEC_GET_CHN_PARAM: u32 = vdec_ioctl(56);
/// Submits an encoded frame through a user-supplied [`VdecStreamEx`].
pub const CVI_VC_VDEC_SEND_STREAM: u32 = vdec_ioctl(57);
/// Writes the pending frame to the [`VideoFrameInfo`] named by [`VideoFrameInfoEx`].
pub const CVI_VC_VDEC_GET_FRAME: u32 = vdec_ioctl(58);
/// Releases the pending frame identified by a user-supplied [`VideoFrameInfo`].
pub const CVI_VC_VDEC_RELEASE_FRAME: u32 = vdec_ioctl(59);

/// StarryOS extension selecting the JPEG hardware scaler.
///
/// Sophgo's high-level VDEC path always programs scale mode zero. Number
/// `0x80` is outside the vendor command range (currently 0 through 80), so the
/// extension remains explicit without changing any vendor command.
pub const CVI_VC_VDEC_SET_JPEG_SCALE: u32 = vdec_ioctl(0x80);

/// Payload type selecting JPEG still-image decoding.
pub const PT_JPEG: i32 = 26;
/// Payload type selecting Motion JPEG decoding.
pub const PT_MJPEG: i32 = 1002;
/// Frame-mode video input selector for [`VdecChnAttr::video_mode`].
pub const VIDEO_MODE_FRAME: i32 = 1;

/// Planar YUV 4:2:2 output pixel format code.
pub const PIXEL_FORMAT_YUV_PLANAR_422: i32 = 12;
/// Planar YUV 4:2:0 output pixel format code.
pub const PIXEL_FORMAT_YUV_PLANAR_420: i32 = 13;
/// Planar YUV 4:4:4 output pixel format code.
pub const PIXEL_FORMAT_YUV_PLANAR_444: i32 = 14;
/// Planar grayscale (YUV 4:0:0) output pixel format code.
pub const PIXEL_FORMAT_YUV_400: i32 = 15;

/// Linear, non-tiled frame storage format.
pub const VIDEO_FORMAT_LINEAR: i32 = 0;
/// Uncompressed frame storage mode.
pub const COMPRESS_MODE_NONE: i32 = 0;
/// 8-bit standard dynamic range transfer characteristic.
pub const DYNAMIC_RANGE_SDR8: i32 = 0;
/// BT.601 color gamut identifier.
pub const COLOR_GAMUT_BT601: i32 = 0;
/// Sentinel returned when a frame is not backed by a video-buffer pool.
pub const VB_INVALID_POOL_ID: u32 = u32::MAX;

/// Full-resolution JPEG output (1:1).
pub const CVI_VDEC_JPEG_SCALE_FULL: u32 = 0;
/// Half-resolution JPEG output (1:2 in each dimension).
pub const CVI_VDEC_JPEG_SCALE_HALF: u32 = 1;
/// Quarter-resolution JPEG output (1:4 in each dimension).
pub const CVI_VDEC_JPEG_SCALE_QUARTER: u32 = 2;
/// Eighth-resolution JPEG output (1:8 in each dimension).
pub const CVI_VDEC_JPEG_SCALE_EIGHTH: u32 = 3;

/// Channel attributes supplied when creating or reconfiguring a decoder channel.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VdecChnAttr {
    /// Codec payload type, such as [`PT_JPEG`] or [`PT_MJPEG`].
    pub payload_type: i32,
    /// Decode mode, such as [`VIDEO_MODE_FRAME`].
    pub video_mode: i32,
    /// Maximum picture width in pixels.
    pub picture_width: u32,
    /// Maximum picture height in pixels.
    pub picture_height: u32,
    /// Maximum encoded stream size in bytes accepted per submission.
    pub stream_buffer_size: u32,
    /// Maximum decoded frame buffer size in bytes.
    pub frame_buffer_size: u32,
    /// Number of frame buffers allocated for the channel.
    pub frame_buffer_count: u32,
    /// Wire storage for the anonymous `VDEC_ATTR_VIDEO_S` union member.
    pub video_attr: [u32; 3],
}

impl VdecChnAttr {
    /// Builds a frame-mode JPEG channel with one frame buffer.
    ///
    /// `picture_width` and `picture_height` are in pixels, while
    /// `stream_buffer_size` and `frame_buffer_size` are byte capacities.
    pub const fn jpeg_frame(
        picture_width: u32,
        picture_height: u32,
        stream_buffer_size: u32,
        frame_buffer_size: u32,
    ) -> Self {
        Self {
            payload_type: PT_JPEG,
            video_mode: VIDEO_MODE_FRAME,
            picture_width,
            picture_height,
            stream_buffer_size,
            frame_buffer_size,
            frame_buffer_count: 1,
            video_attr: [0; 3],
        }
    }
}

/// Output format and frame-retention parameters for a decoder channel.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VdecChnParam {
    /// Codec payload type; must match the active channel attribute.
    pub payload_type: i32,
    /// Output pixel format code (`PIXEL_FORMAT_*`).
    pub pixel_format: i32,
    /// Number of decoded frames held for display.
    pub display_frame_count: u32,
    /// Wire storage for the largest anonymous parameter union member.
    pub codec_param: [u32; 5],
}

impl VdecChnParam {
    /// Creates JPEG parameters selecting planar YUV 4:2:0 with no retained frames.
    pub const fn jpeg_yuv420() -> Self {
        Self {
            payload_type: PT_JPEG,
            pixel_format: PIXEL_FORMAT_YUV_PLANAR_420,
            display_frame_count: 0,
            codec_param: [0; 5],
        }
    }
}

/// Encoded frame descriptor submitted through [`CVI_VC_VDEC_SEND_STREAM`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VdecStream {
    /// Encoded bitstream length in bytes; must fit within the stream buffer.
    pub length: u32,
    #[doc(hidden)]
    pub padding_before_pts: [u8; 4],
    /// Presentation timestamp copied into the decoded frame metadata.
    pub pts: u64,
    /// Set to `1` when the buffer ends a complete encoded frame.
    pub end_of_frame: u8,
    /// Set to `1` on the final stream packet; zero while more packets follow.
    pub end_of_stream: u8,
    /// Set to `1` to make the decoded picture available for retrieval and display.
    pub display: u8,
    #[doc(hidden)]
    pub padding_before_address: [u8; 5],
    /// User virtual address of the encoded bytes; never a kernel or DMA address.
    pub address: u64,
}

impl VdecStream {
    /// Creates a single-frame submission with end-of-frame and display enabled.
    ///
    /// `address` is a user virtual address, `length` is in bytes, and `pts` is
    /// copied unchanged into the decoded frame metadata.
    pub const fn frame(address: u64, length: u32, pts: u64) -> Self {
        Self {
            length,
            padding_before_pts: [0; 4],
            pts,
            end_of_frame: 1,
            end_of_stream: 0,
            display: 1,
            padding_before_address: [0; 5],
            address,
        }
    }
}

/// Extended submission wrapper accepted by [`CVI_VC_VDEC_SEND_STREAM`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VdecStreamEx {
    /// User virtual address of the [`VdecStream`] describing the encoded frame.
    pub stream: u64,
    /// Driver timeout in milliseconds for processing the submission.
    pub timeout_ms: i32,
    #[doc(hidden)]
    pub trailing_padding: [u8; 4],
}

impl VdecStreamEx {
    /// Wraps a user `stream` address with a processing `timeout_ms`.
    pub const fn new(stream: u64, timeout_ms: i32) -> Self {
        Self {
            stream,
            timeout_ms,
            trailing_padding: [0; 4],
        }
    }
}

/// Decoder error counters grouped by failure class.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VdecDecodeError {
    /// Bitstream format errors detected by the decoder.
    pub format_error: i32,
    /// Picture dimensions rejected as unsupported.
    pub picture_size_error: i32,
    /// Streams using unsupported codec features or profiles.
    pub unsupported_stream: i32,
    /// Malformed packet or packet-header errors.
    pub packet_error: i32,
    /// Invalid codec or protocol parameter values.
    pub protocol_number_error: i32,
    /// Missing or invalid reference-picture errors.
    pub reference_error: i32,
    /// Decoded picture buffer size overflows.
    pub picture_buffer_size_error: i32,
    /// Encoded streams that exceeded the configured stream buffer.
    pub stream_size_overflow: i32,
    /// Submissions rejected because the previous decoded frame was not released.
    pub stream_not_released: i32,
}

/// Runtime decoder channel status returned by [`CVI_VC_VDEC_QUERY_STATUS`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VdecChnStatus {
    /// Active codec payload type.
    pub payload_type: i32,
    /// Encoded bytes still waiting to be consumed.
    pub left_stream_bytes: i32,
    /// Encoded frames still waiting to be decoded.
    pub left_stream_frames: i32,
    /// Decoded pictures waiting to be retrieved or released.
    pub left_pictures: i32,
    /// Nonzero while the channel is accepting streams.
    pub receiving_stream: u8,
    #[doc(hidden)]
    pub padding_after_receiving_stream: [u8; 3],
    /// Total number of stream frames received by the channel.
    pub received_stream_frames: u32,
    /// Total number of stream frames decoded successfully.
    pub decoded_stream_frames: u32,
    /// Error counters accumulated by failure class.
    pub decode_error: VdecDecodeError,
    /// Width in pixels of the pending decoded picture, or zero if none.
    pub width: u32,
    /// Height in pixels of the pending decoded picture, or zero if none.
    pub height: u32,
}

/// Decoded picture metadata and plane memory returned by [`CVI_VC_VDEC_GET_FRAME`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VideoFrame {
    /// Visible picture width in pixels.
    pub width: u32,
    /// Visible picture height in pixels.
    pub height: u32,
    /// Pixel format code (`PIXEL_FORMAT_*`).
    pub pixel_format: i32,
    /// Bayer sensor pattern code, or zero when not applicable.
    pub bayer_format: i32,
    /// Frame memory layout, such as [`VIDEO_FORMAT_LINEAR`].
    pub video_format: i32,
    /// Frame compression mode, such as [`COMPRESS_MODE_NONE`].
    pub compress_mode: i32,
    /// Dynamic range identifier, such as [`DYNAMIC_RANGE_SDR8`].
    pub dynamic_range: i32,
    /// Color gamut identifier, such as [`COLOR_GAMUT_BT601`].
    pub color_gamut: i32,
    /// Row stride in bytes for each of up to three image planes.
    pub stride: [u32; 3],
    #[doc(hidden)]
    pub padding_before_physical_address: [u8; 4],
    /// Device-physical base address of each plane, or zero when unused.
    pub physical_address: [u64; 3],
    /// CPU virtual address of each plane, or zero when not mapped.
    pub virtual_address: [u64; 3],
    /// Size in bytes of each plane buffer.
    pub length: [u32; 3],
    /// Top crop offset in pixels.
    pub offset_top: i16,
    /// Bottom crop offset in pixels.
    pub offset_bottom: i16,
    /// Left crop offset in pixels.
    pub offset_left: i16,
    /// Right crop offset in pixels.
    pub offset_right: i16,
    /// Decoder-internal sequence reference for the picture.
    pub time_ref: u32,
    /// Presentation timestamp carried from [`VdecStream::pts`].
    pub pts: u64,
    /// Driver-private token that identifies the frame when it is released.
    pub private_data: u64,
    /// Decoder-specific frame status flags.
    pub frame_flag: u32,
    #[doc(hidden)]
    pub trailing_padding: [u8; 4],
}

/// Decoded frame handoff returned by [`CVI_VC_VDEC_GET_FRAME`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VideoFrameInfo {
    /// Decoded frame layout, addresses, and metadata.
    pub frame: VideoFrame,
    /// Video-buffer pool identifier, or [`VB_INVALID_POOL_ID`] when not pool-backed.
    pub pool_id: u32,
    #[doc(hidden)]
    pub trailing_padding: [u8; 4],
}

/// Extended frame retrieval request accepted by [`CVI_VC_VDEC_GET_FRAME`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct VideoFrameInfoEx {
    /// User virtual address of the [`VideoFrameInfo`] output buffer.
    pub frame_info: u64,
    /// Timeout in milliseconds while waiting for a decoded frame.
    pub timeout_ms: i32,
    #[doc(hidden)]
    pub trailing_padding: [u8; 4],
}

impl VideoFrameInfoEx {
    /// Wraps a user `frame_info` address with a retrieval `timeout_ms`.
    pub const fn new(frame_info: u64, timeout_ms: i32) -> Self {
        Self {
            frame_info,
            timeout_ms,
            trailing_padding: [0; 4],
        }
    }
}
