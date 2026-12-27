//! RF 调谐器控件（`V4L2_CTRL_CLASS_RF_TUNER = 0x00a20000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_RF_TUNER` —— RF 调谐器控件。
pub const CLASS_ID: u32 = CtrlClass::RfTuner as u32;

/// `V4L2_CID_RF_TUNER_CLASS = (V4L2_CTRL_CLASS_RF_TUNER | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_RF_TUNER_CLASS_BASE = (V4L2_CTRL_CLASS_RF_TUNER | 0x900) = 0x00a20900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// V4L2 RF 调谐器类控制 ID（`V4L2_CID_RF_TUNER_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfTunerClassCtrl {
    /// Enables automatic RF bandwidth selection.
    BandwidthAuto = CID_BASE + 11,
    /// Selects the RF bandwidth manually.
    Bandwidth     = CID_BASE + 12,
    /// Overall RF signal gain.
    RfGain        = CID_BASE + 32,
    /// Enables automatic low-noise-amplifier gain selection.
    LnaGainAuto   = CID_BASE + 41,
    /// Manual low-noise-amplifier gain.
    LnaGain       = CID_BASE + 42,
    /// Enables automatic mixer-stage gain selection.
    MixerGainAuto = CID_BASE + 51,
    /// Manual mixer-stage gain.
    MixerGain     = CID_BASE + 52,
    /// Enables automatic intermediate-frequency gain selection.
    IfGainAuto    = CID_BASE + 61,
    /// Manual intermediate-frequency gain.
    IfGain        = CID_BASE + 62,
    /// Reports whether the tuner phase-locked loop is locked.
    PllLock       = CID_BASE + 91,
}
