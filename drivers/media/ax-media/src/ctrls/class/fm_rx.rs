//! FM 接收器控件（`V4L2_CTRL_CLASS_FM_RX = 0x00a10000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_FM_RX` —— FM 接收器控件。
pub const CLASS_ID: u32 = CtrlClass::FmRx as u32;

/// `V4L2_CID_FM_RX_CLASS = (V4L2_CTRL_CLASS_FM_RX | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_FM_RX_CLASS_BASE = (V4L2_CTRL_CLASS_FM_RX | 0x900) = 0x00a10900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// `enum v4l2_deemphasis` —— `V4L2_CID_TUNE_DEEMPHASIS` 菜单项。
///
/// 数值与 `v4l2_preemphasis` 一致。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deemphasis {
    /// Disables FM de-emphasis filtering.
    Disabled = 0,
    /// Applies the 50-microsecond FM de-emphasis time constant.
    Us50     = 1,
    /// Applies the 75-microsecond FM de-emphasis time constant.
    Us75     = 2,
}

/// V4L2 FM 接收器类控制 ID（`V4L2_CID_FM_RX_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FmRxClassCtrl {
    /// Menu selecting the FM de-emphasis time constant.
    TuneDeemphasis      = CID_BASE + 1,
    /// Enables Radio Data System reception.
    RdsReception        = CID_BASE + 2,
    /// Program type code reported by RDS.
    RdsRxPty            = CID_BASE + 3,
    /// Program-service name decoded from RDS.
    RdsRxPsName         = CID_BASE + 4,
    /// Radio-text string decoded from RDS.
    RdsRxRadioText      = CID_BASE + 5,
    /// Reports whether a traffic announcement is active.
    RdsRxTrafficAnnouncement = CID_BASE + 6,
    /// Reports whether the current program is a traffic program.
    RdsRxTrafficProgram = CID_BASE + 7,
    /// Reports whether the current program is music or speech.
    RdsRxMusicSpeech    = CID_BASE + 8,
}
