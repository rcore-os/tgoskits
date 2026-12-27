//! 模拟电视标准结构。

use crate::interface::{Fract, inout::StdId};

/// 视频标准描述。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Standard {
    /// Zero-based index of the analog television standard.
    pub index: u32, // [in] 标准索引
    /// Standard identifier bit used in `StdId` masks.
    pub id: StdId, // [out] 视频标准 ID
    /// Null-terminated display name of the standard.
    pub name: [u8; 24], // [out] 标准名称
    /// Frame duration, in seconds per frame (not per field).
    pub frameperiod: Fract, // [out] 帧周期（帧，非场）
    /// Number of lines in one complete frame.
    pub framelines: u32, // [out] 每帧行数
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 4],
}
