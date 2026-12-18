//! JPEG 压缩结构。

use bitflags::bitflags;

/// JPEG 压缩参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct JpegCompression {
    /// JPEG quality factor; higher values preserve more detail.
    pub quality: i32, // [inout] 质量
    /// APPn marker number in the range `0..=15`.
    pub appn: i32, // [in] APP 段编号（0..15）
    /// Number of valid bytes in `app_data`.
    pub app_len: i32, // [in] APP 段数据长度
    /// Payload copied into the JPEG APPn segment.
    pub app_data: [u8; 60], // [in] APP 段数据
    /// Number of valid bytes in `com_data`.
    pub com_len: i32, // [in] COM 段数据长度
    /// Payload copied into the JPEG COM segment.
    pub com_data: [u8; 60], // [in] COM 段数据
    /// JPEG markers emitted in the compressed stream.
    pub jpeg_markers: JpegMarkers, // [in] 哪些标记写入 JPEG 输出
}

// ── JPEG 标记标志 — `V4L2_JPEG_MARKER_*` ─────────────────────────

bitflags! {
    /// JPEG segments that the driver may emit in compressed output.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct JpegMarkers: u32 {
        /// Emit the Define Huffman Tables (DHT) marker.
        const DHT  = 1 << 3;
        /// Emit the Define Quantization Tables (DQT) marker.
        const DQT  = 1 << 4;
        /// Emit the Define Restart Interval (DRI) marker.
        const DRI  = 1 << 5;
        /// Emit the Comment (COM) segment.
        const COM  = 1 << 6;
        /// Emit the Application (APPn) segment.
        const APP  = 1 << 7;
    }
}
