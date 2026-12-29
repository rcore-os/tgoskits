//! FM 调制器控件（`V4L2_CTRL_CLASS_FM_TX = 0x009b0000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_FM_TX` —— FM 调制器控件。
pub const CLASS_ID: u32 = CtrlClass::FmTx as u32;

/// `V4L2_CID_FM_TX_CLASS = (V4L2_CTRL_CLASS_FM_TX | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_FM_TX_CLASS_BASE = (V4L2_CTRL_CLASS_FM_TX | 0x900) = 0x009b0900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// `enum v4l2_preemphasis` —— `V4L2_CID_TUNE_PREEMPHASIS` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preemphasis {
    /// Disables FM pre-emphasis filtering.
    Disabled = 0,
    /// Applies the 50-microsecond FM pre-emphasis time constant.
    Us50     = 1,
    /// Applies the 75-microsecond FM pre-emphasis time constant.
    Us75     = 2,
}

/// V4L2 FM 调制器类控制 ID（`V4L2_CID_FM_TX_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FmTxClassCtrl {
    /// Frequency deviation of the transmitted RDS subcarrier.
    RdsTxDeviation       = CID_BASE + 1,
    /// Program Identification code transmitted in RDS.
    RdsTxPi              = CID_BASE + 2,
    /// Program Type code transmitted in RDS.
    RdsTxPty             = CID_BASE + 3,
    /// Program-service name transmitted in RDS.
    RdsTxPsName          = CID_BASE + 5,
    /// Radio-text message transmitted in RDS.
    RdsTxRadioText       = CID_BASE + 6,
    /// Mono/stereo indicator transmitted in RDS.
    RdsTxMonoStereo      = CID_BASE + 7,
    /// Enables the RDS artificial-head indicator.
    RdsTxArtificialHead  = CID_BASE + 8,
    /// Enables the RDS compressed-audio indicator.
    RdsTxCompressed      = CID_BASE + 9,
    /// Enables dynamic Program Type code transmission.
    RdsTxDynamicPty      = CID_BASE + 10,
    /// Enables the RDS traffic-announcement flag.
    RdsTxTrafficAnnouncement = CID_BASE + 11,
    /// Enables the RDS traffic-program flag.
    RdsTxTrafficProgram  = CID_BASE + 12,
    /// Selects the RDS music/speech program flag.
    RdsTxMusicSpeech     = CID_BASE + 13,
    /// Enables transmission of the RDS alternate-frequency list.
    RdsTxAltFreqsEnable  = CID_BASE + 14,
    /// Encoded alternate frequencies transmitted in RDS.
    RdsTxAltFreqs        = CID_BASE + 15,
    /// Enables the FM audio limiter.
    AudioLimiterEnabled  = CID_BASE + 64,
    /// Release time of the FM audio limiter.
    AudioLimiterReleaseTime = CID_BASE + 65,
    /// Maximum deviation introduced by the FM audio limiter.
    AudioLimiterDeviation = CID_BASE + 66,
    /// Enables FM audio compression.
    AudioCompressionEnabled = CID_BASE + 80,
    /// Gain applied by the FM audio compressor.
    AudioCompressionGain = CID_BASE + 81,
    /// Threshold at which FM audio compression engages.
    AudioCompressionThreshold = CID_BASE + 82,
    /// Attack time of the FM audio compressor.
    AudioCompressionAttackTime = CID_BASE + 83,
    /// Release time of the FM audio compressor.
    AudioCompressionReleaseTime = CID_BASE + 84,
    /// Enables the FM stereo pilot tone.
    PilotToneEnabled     = CID_BASE + 96,
    /// Frequency deviation of the stereo pilot tone.
    PilotToneDeviation   = CID_BASE + 97,
    /// Frequency of the stereo pilot tone.
    PilotToneFrequency   = CID_BASE + 98,
    /// Menu selecting the FM transmit pre-emphasis time constant.
    TunePreemphasis      = CID_BASE + 112,
    /// Transmitter output power level.
    TunePowerLevel       = CID_BASE + 113,
    /// Selected antenna tuning capacitor setting.
    TuneAntennaCapacitor = CID_BASE + 114,
}
