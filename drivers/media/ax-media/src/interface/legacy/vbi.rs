//! Sliced VBI 能力结构。

use bitflags::bitflags;

/// Sliced VBI 能力。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SlicedVbiCap {
    /// Bitmask of sliced VBI services supported by the device.
    pub service_set: VbiService, // [out] 支持的服务集（位掩码）
    /// Supported service lines for each of the two video fields.
    pub service_lines: [[u16; 24]; 2], // [out] 每场的服务行
    /// Buffer type whose sliced VBI capabilities were queried.
    pub ty: u32, // [in] BufType 枚举
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 3],
}

// ── Sliced VBI 服务标志 — `V4L2_SLICED_*` ─────────────────────────

bitflags! {
    /// Sliced VBI data services supported by a video device.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct VbiService: u16 {
        /// Teletext system B data.
        const TELETEXT_B  = 0x0001;
        /// Video Programming System (VPS) data.
        const VPS         = 0x0400;
        /// 525-line closed-caption data.
        const CAPTION_525 = 0x1000;
        /// 625-line Wide Screen Signalling (WSS) data.
        const WSS_625     = 0x4000;
    }
}
