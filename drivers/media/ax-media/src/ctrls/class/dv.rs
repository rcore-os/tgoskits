//! 数字视频控件（`V4L2_CTRL_CLASS_DV = 0x00a00000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_DV` —— 数字视频控件。
pub const CLASS_ID: u32 = CtrlClass::Dv as u32;

/// `V4L2_CID_DV_CLASS = (V4L2_CTRL_CLASS_DV | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_DV_CLASS_BASE = (V4L2_CTRL_CLASS_DV | 0x900) = 0x00a00900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// `enum v4l2_dv_tx_mode` —— `V4L2_CID_DV_TX_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DvTxMode {
    /// Transmit DVI-D without HDMI-only signaling.
    DviD = 0,
    /// Transmit HDMI signaling.
    Hdmi = 1,
}

/// `enum v4l2_dv_rgb_range` —— `V4L2_CID_DV_TX_RGB_RANGE` / `V4L2_CID_DV_RX_RGB_RANGE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DvRgbRange {
    /// Let the driver select the RGB quantization range automatically.
    Auto    = 0,
    /// Use limited (16-235) RGB quantization.
    Limited = 1,
    /// Use full (0-255) RGB quantization.
    Full    = 2,
}

/// `enum v4l2_dv_it_content_type` —— `V4L2_CID_DV_TX_IT_CONTENT_TYPE` / `V4L2_CID_DV_RX_IT_CONTENT_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DvItContentType {
    /// Computer graphics content.
    Graphics = 0,
    /// Still-photography content.
    Photo    = 1,
    /// Cinema or film content.
    Cinema   = 2,
    /// Video-game content.
    Game     = 3,
    /// No IT content type applies.
    NoItc    = 4,
}

/// V4L2 数字视频类控制 ID（`V4L2_CID_DV_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DvClassCtrl {
    /// Reports whether the transmitter hotplug signal is asserted.
    TxHotplug       = CID_BASE + 1,
    /// Reports whether a receiver is sensed on the transmitter output.
    TxRxsense       = CID_BASE + 2,
    /// Reports whether the transmitter detects an EDID.
    TxEdidPresent   = CID_BASE + 3,
    /// Menu selecting the HDMI or DVI-D transmit mode.
    TxMode          = CID_BASE + 4,
    /// Selects the transmitter's RGB quantization range.
    TxRgbRange      = CID_BASE + 5,
    /// Selects the IT content type signaled by the transmitter.
    TxItContentType = CID_BASE + 6,
    /// Reports whether power is present at the receiver input.
    RxPowerPresent  = CID_BASE + 100,
    /// Selects the receiver's RGB quantization range.
    RxRgbRange      = CID_BASE + 101,
    /// Selects the IT content type signaled to the receiver.
    RxItContentType = CID_BASE + 102,
}
