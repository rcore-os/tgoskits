//! 调谐器结构。

use bitflags::bitflags;

// ── 调谐器类型 ─────────────────────────────────────────────────────

/// 调谐器类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunerType(
    /// Raw `V4L2_TUNER_*` tuner-type value.
    pub u32,
);

impl TunerType {
    /// Radio-frequency audio tuner.
    pub const RADIO: Self = Self(1);
    /// Analog television tuner.
    pub const ANALOG_TV: Self = Self(2);
    /// Digital television tuner.
    pub const DIGITAL_TV: Self = Self(3);
    /// Software-defined radio receiver.
    pub const SDR: Self = Self(4);
    /// General radio-frequency receiver.
    pub const RF: Self = Self(5);
}

impl TunerType {
    /// 尝试将原始 `u32` 转换为 [`TunerType`]。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::RADIO,
            2 => Self::ANALOG_TV,
            3 => Self::DIGITAL_TV,
            4 => Self::SDR,
            5 => Self::RF,
            _ => return None,
        })
    }
}

/// 调谐器。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Tuner {
    /// Zero-based index of the tuner being queried.
    pub index: u32, // [in] 调谐器索引
    /// Null-terminated display name of the tuner.
    pub name: [u8; 32], // [out] 名称
    /// Tuner technology classification.
    pub ty: TunerType, // [out] 调谐器类型
    /// Tuning, seek, and audio capabilities of the tuner.
    pub capability: TunerCap, // [out] 调谐器能力
    /// Lowest tunable frequency in the unit selected by `capability`.
    pub rangelow: u32, // [out] 最低频率（Hz 或 kHz，取决于 LOW）
    /// Highest tunable frequency in the unit selected by `capability`.
    pub rangehigh: u32, // [out] 最高频率
    /// Audio subchannels currently detected by the tuner.
    pub rxsubchans: TunerSubchans, // [out] 子信道
    /// Requested audio mode using `tuner_mode` values.
    pub audmode: u32, // [in] 音频模式（V4L2_TUNER_MODE_* 值）
    /// Signal strength on a driver-defined signed scale.
    pub signal: i32, // [out] 信号强度
    /// Automatic frequency-control error on a driver-defined signed scale.
    pub afc: i32, // [out] AFC 自动频率控制
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 4],
}

bitflags! {
    /// 调谐器能力标志 — `V4L2_TUNER_CAP_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TunerCap: u32 {
        /// Frequency fields use 62.5 Hz units instead of 62.5 kHz units.
        const LOW              = 0x0001;
        /// Tuner can identify analog television norms.
        const NORM             = 0x0002;
        /// Hardware seek supports bounded frequency ranges.
        const HWSEEK_BOUNDED   = 0x0004;
        /// Hardware seek can wrap around at a range boundary.
        const HWSEEK_WRAP      = 0x0008;
        /// Tuner can receive stereo audio.
        const STEREO           = 0x0010;
        /// Tuner can receive a secondary audio language.
        const LANG2            = 0x0020;
        /// Tuner can receive a Second Audio Program (SAP) channel.
        const SAP              = 0x0020;
        /// Tuner can receive the primary audio language.
        const LANG1            = 0x0040;
        /// Tuner supports Radio Data System (RDS) reception.
        const RDS              = 0x0080;
        /// Tuner supports RDS block I/O transfers.
        const RDS_BLOCK_IO     = 0x0100;
        /// Tuner exposes RDS controls through the control API.
        const RDS_CONTROLS     = 0x0200;
        /// Tuner supports enumerating distinct frequency bands.
        const FREQ_BANDS       = 0x0400;
        /// Hardware seek supports programmable frequency limits.
        const HWSEEK_PROG_LIM  = 0x0800;
        /// Frequency fields are expressed in 1 Hz units.
        const HZ               = 0x1000;
    }
}

bitflags! {
    /// 子信道标志 — `V4L2_TUNER_SUB_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TunerSubchans: u32 {
        /// Mono audio is present.
        const MONO   = 0x0001;
        /// Stereo audio is present.
        const STEREO = 0x0002;
        /// Secondary audio language is present.
        const LANG2  = 0x0004;
        /// Second Audio Program (SAP) channel is present.
        const SAP    = 0x0004;
        /// Primary audio language is present.
        const LANG1  = 0x0008;
        /// Radio Data System (RDS) data is present.
        const RDS    = 0x0010;
    }
}

/// 音频模式值 — `V4L2_TUNER_MODE_*`（值有重叠，仅作常量说明用）。
pub mod tuner_mode {
    /// Select mono audio.
    pub const MONO: u32 = 0x0000;
    /// Select stereo audio.
    pub const STEREO: u32 = 0x0001;
    /// Select the secondary audio language.
    pub const LANG2: u32 = 0x0002;
    /// Select the Second Audio Program (SAP) channel.
    pub const SAP: u32 = 0x0002;
    /// Select the primary audio language.
    pub const LANG1: u32 = 0x0003;
    /// Select both primary and secondary audio languages.
    pub const LANG1_LANG2: u32 = 0x0004;
}

/// 频率。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Frequency {
    /// Zero-based index of the tuner to configure.
    pub tuner: u32, // [in] 调谐器索引
    /// Tuner technology classification expected by the driver.
    pub ty: TunerType, // [in] 调谐器类型
    /// Carrier frequency in tuner frequency units.
    pub frequency: u32, // [inout] 频率（Hz 或 kHz）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 8],
}

bitflags! {
    /// 频段调制方式 — `V4L2_BAND_MODULATION_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct BandModulation: u32 {
        /// Vestigial sideband (VSB) modulation.
        const VSB = 1 << 1;
        /// Frequency modulation (FM).
        const FM  = 1 << 2;
        /// Amplitude modulation (AM).
        const AM  = 1 << 3;
    }
}

/// 频率频段。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FrequencyBand {
    /// Zero-based index of the tuner whose bands are enumerated.
    pub tuner: u32, // [in] 调谐器索引
    /// Tuner technology classification.
    pub ty: TunerType, // [in] 调谐器类型
    /// Zero-based index of the frequency band being queried.
    pub index: u32, // [in] 频段索引
    /// Tuning capabilities within this band.
    pub capability: TunerCap, // [out] 频段能力
    /// Lowest frequency in this band in tuner frequency units.
    pub rangelow: u32, // [out] 最低频率
    /// Highest frequency in this band in tuner frequency units.
    pub rangehigh: u32, // [out] 最高频率
    /// Modulation schemes supported in this band.
    pub modulation: BandModulation, // [out] 调制方式
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 9],
}

/// 硬件频率搜索请求。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwFreqSeek {
    /// Zero-based index of the tuner to seek.
    pub tuner: u32, // [in] 调谐器索引
    /// Tuner technology classification.
    pub ty: TunerType, // [in] 调谐器类型
    /// Non-zero searches upward; zero searches downward.
    pub seek_upward: u32, // [in] 向上搜索（否则向下）
    /// Non-zero allows wrapping at a frequency-range boundary.
    pub wrap_around: u32, // [in] 到达边界后回绕
    /// Frequency increment between search steps.
    pub spacing: u32, // [in] 搜索步进
    /// Lower frequency limit for programmable-range seeks.
    pub rangelow: u32, // [in] 最低频率限制
    /// Upper frequency limit for programmable-range seeks.
    pub rangehigh: u32, // [in] 最高频率限制
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 5],
}
