//! JPEG 压缩控件（`V4L2_CTRL_CLASS_JPEG = 0x009d0000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_JPEG` —— JPEG 压缩控件。
pub const CLASS_ID: u32 = CtrlClass::Jpeg as u32;

/// `V4L2_CID_JPEG_CLASS = (V4L2_CTRL_CLASS_JPEG | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_JPEG_CLASS_BASE = (V4L2_CTRL_CLASS_JPEG | 0x900) = 0x009d0900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// `enum v4l2_jpeg_chroma_subsampling` —— `V4L2_CID_JPEG_CHROMA_SUBSAMPLING` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JpegChromaSubsampling {
    /// 4:4:4 chroma subsampling with no chroma decimation.
    Sub444 = 0,
    /// 4:2:2 chroma subsampling with horizontal decimation.
    Sub422 = 1,
    /// 4:2:0 chroma subsampling with horizontal and vertical decimation.
    Sub420 = 2,
    /// 4:1:1 chroma subsampling.
    Sub411 = 3,
    /// 4:1:0 chroma subsampling.
    Sub410 = 4,
    /// Grayscale output with no chroma components.
    Gray   = 5,
}

/// `V4L2_CID_JPEG_ACTIVE_MARKER` 的 `V4L2_JPEG_ACTIVE_MARKER_*` 位标志。
pub mod active_marker {
    /// Marks the APP0 application segment as active.
    pub const APP0: u32 = 1 << 0;
    /// Marks the APP1 application segment as active.
    pub const APP1: u32 = 1 << 1;
    /// Marks the COM comment segment as active.
    pub const COM: u32 = 1 << 16;
    /// Marks the DQT quantization-table segment as active.
    pub const DQT: u32 = 1 << 17;
    /// Marks the DHT Huffman-table segment as active.
    pub const DHT: u32 = 1 << 18;
}

/// V4L2 JPEG 类控制 ID（`V4L2_CID_JPEG_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JpegClassCtrl {
    /// Selects the JPEG chroma subsampling format.
    ChromaSubsampling  = CID_BASE + 1,
    /// Number of MCUs between restart markers.
    RestartInterval    = CID_BASE + 2,
    /// JPEG encoder compression quality.
    CompressionQuality = CID_BASE + 3,
    /// Bitmask selecting JPEG market segments to emit.
    ActiveMarker       = CID_BASE + 4,
}
