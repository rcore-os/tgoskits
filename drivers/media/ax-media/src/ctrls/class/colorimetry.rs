//! 颜色计量控件（`V4L2_CTRL_CLASS_COLORIMETRY = 0x00a50000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_COLORIMETRY` —— 颜色计量控件。
pub const CLASS_ID: u32 = CtrlClass::Colorimetry as u32;

/// `V4L2_CID_COLORIMETRY_CLASS = (V4L2_CTRL_CLASS_COLORIMETRY | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_COLORIMETRY_CLASS_BASE = (V4L2_CTRL_CLASS_COLORIMETRY | 0x900) = 0x00a50900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

// ── HDR10 常量 ─────────────────────────────────────────────

/// Minimum valid HDR10 mastering-display primary x coordinate (5 x 0.00002).
pub const HDR10_MASTERING_PRIMARIES_X_LOW: u32 = 5;
/// Maximum valid HDR10 mastering-display primary x coordinate (37000 x 0.00002).
pub const HDR10_MASTERING_PRIMARIES_X_HIGH: u32 = 37000;
/// Minimum valid HDR10 mastering-display primary y coordinate (5 x 0.00002).
pub const HDR10_MASTERING_PRIMARIES_Y_LOW: u32 = 5;
/// Maximum valid HDR10 mastering-display primary y coordinate (42000 x 0.00002).
pub const HDR10_MASTERING_PRIMARIES_Y_HIGH: u32 = 42000;
/// Minimum valid HDR10 white-point x coordinate (5 x 0.00002).
pub const HDR10_MASTERING_WHITE_POINT_X_LOW: u32 = 5;
/// Maximum valid HDR10 white-point x coordinate (37000 x 0.00002).
pub const HDR10_MASTERING_WHITE_POINT_X_HIGH: u32 = 37000;
/// Minimum valid HDR10 white-point y coordinate (5 x 0.00002).
pub const HDR10_MASTERING_WHITE_POINT_Y_LOW: u32 = 5;
/// Maximum valid HDR10 white-point y coordinate (42000 x 0.00002).
pub const HDR10_MASTERING_WHITE_POINT_Y_HIGH: u32 = 42000;
/// Minimum valid HDR10 mastering-display luminance (50000 x 0.0001 cd/m²).
pub const HDR10_MASTERING_MAX_LUMA_LOW: u32 = 50000;
/// Maximum valid HDR10 mastering-display luminance (100000000 x 0.0001 cd/m²).
pub const HDR10_MASTERING_MAX_LUMA_HIGH: u32 = 100000000;
/// Minimum valid HDR10 minimum-luminance value (1 x 0.0001 cd/m²).
pub const HDR10_MASTERING_MIN_LUMA_LOW: u32 = 1;
/// Maximum valid HDR10 minimum-luminance value (50000 x 0.0001 cd/m²).
pub const HDR10_MASTERING_MIN_LUMA_HIGH: u32 = 50000;

// ── 复合控件结构体 ────────────────────────────────────────

/// `struct v4l2_ctrl_hdr10_cll_info` —— HDR10 内容亮度级别信息。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHdr10CllInfo {
    /// Maximum content light level across the stream, in cd/m².
    pub max_content_light_level: u16,
    /// Maximum picture-average light level across the stream, in cd/m².
    pub max_pic_average_light_level: u16,
}

/// `struct v4l2_ctrl_hdr10_mastering_display` —— HDR10 母版显示信息。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHdr10MasteringDisplay {
    /// Red, green, and blue primary x coordinates in 0.00002 units.
    pub display_primaries_x: [u16; 3],
    /// Red, green, and blue primary y coordinates in 0.00002 units.
    pub display_primaries_y: [u16; 3],
    /// White-point x coordinate in 0.00002 units.
    pub white_point_x: u16,
    /// White-point y coordinate in 0.00002 units.
    pub white_point_y: u16,
    /// Maximum mastering-display luminance in 0.0001 cd/m² units.
    pub max_display_mastering_luminance: u32,
    /// Minimum mastering-display luminance in 0.0001 cd/m² units.
    pub min_display_mastering_luminance: u32,
}

/// V4L2 颜色计量类控制 ID（`V4L2_CID_COLORIMETRY_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorimetryClassCtrl {
    /// HDR10 content-light-level metadata control.
    Hdr10CllInfo = CID_BASE,
    /// HDR10 mastering-display color and luminance metadata control.
    Hdr10MasteringDisplay = CID_BASE + 1,
}
