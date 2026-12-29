//! 调制器结构。

use crate::interface::legacy::tuner::{TunerCap, TunerType};

/// 调制器。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Modulator {
    /// Zero-based index of the modulator being queried.
    pub index: u32, // [in] 调制器索引
    /// Null-terminated display name of the modulator.
    pub name: [u8; 32], // [out] 名称
    /// Tuning and audio capabilities of the modulator.
    pub capability: TunerCap, // [out] 调制器能力
    /// Lowest supported carrier frequency in tuner frequency units.
    pub rangelow: u32, // [out] 最低频率
    /// Highest supported carrier frequency in tuner frequency units.
    pub rangehigh: u32, // [out] 最高频率
    /// Audio subchannels currently transmitted by the modulator.
    pub txsubchans: u32, // [out] 发送子信道
    /// Tuner/modulator technology classification.
    pub ty: TunerType, // [out] 调谐器类型
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 3],
}
