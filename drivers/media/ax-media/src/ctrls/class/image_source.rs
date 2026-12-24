//! 图像源控件（`V4L2_CTRL_CLASS_IMAGE_SOURCE = 0x009e0000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_IMAGE_SOURCE` —— 图像源控件。
pub const CLASS_ID: u32 = CtrlClass::ImageSource as u32;

/// `V4L2_CID_IMAGE_SOURCE_CLASS = (V4L2_CTRL_CLASS_IMAGE_SOURCE | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_IMAGE_SOURCE_CLASS_BASE = (V4L2_CTRL_CLASS_IMAGE_SOURCE | 0x900) = 0x009e0900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// V4L2 图像源类控制 ID（`V4L2_CID_IMAGE_SOURCE_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageSourceClassCtrl {
    /// Vertical blanking interval in lines.
    Vblank            = CID_BASE + 1,
    /// Horizontal blanking interval in pixel clocks.
    Hblank            = CID_BASE + 2,
    /// Analogue gain applied at the image-source stage.
    AnalogueGain      = CID_BASE + 3,
    /// Controlled red value of the source test pattern.
    TestPatternRed    = CID_BASE + 4,
    /// Controlled green value of the red/blue test-pattern row.
    TestPatternGreenR = CID_BASE + 5,
    /// Controlled blue value of the source test pattern.
    TestPatternBlue   = CID_BASE + 6,
    /// Controlled green value of the green/blue test-pattern row.
    TestPatternGreenB = CID_BASE + 7,
    /// Size of one sensor unit cell in nanometers.
    UnitCellSize      = CID_BASE + 8,
    /// Gain notification control for image-source devices.
    NotifyGains       = CID_BASE + 9,
}
