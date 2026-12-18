//! 视频输入与输出结构。
//!
//! Input、Output 及相关常量。

use bitflags::bitflags;

/// 视频标准 ID（64 位位掩码）。
pub type StdId = u64;

/// 视频输入。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Input {
    /// Zero-based index of the video input being queried.
    pub index: u32, // [in] 哪个输入
    /// Null-terminated display name of the input.
    pub name: [u8; 32], // [out] 标签
    /// Source category that supplies this input.
    pub ty: InputType, // [out] 输入类型
    /// Bitmask of audio inputs associated with this video input.
    pub audioset: u32, // [out] 关联的音频（位域）
    /// Index of the tuner associated with this input, if any.
    pub tuner: u32, // [out] 调谐器索引
    /// Bitmask of analog television standards supported by the input.
    pub std: StdId, // [out] 支持的视频标准
    /// Current connection and signal-lock status.
    pub status: InStatus, // [out] 输入状态标志
    /// Input timing and standard configuration capabilities.
    pub capabilities: InCap, // [out] 输入能力
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 3],
}

// ── 输入类型 ───────────────────────────────────────────────────────────

/// 视频输入类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputType(
    /// Raw `V4L2_INPUT_TYPE_*` input-type value.
    pub u32,
);

impl InputType {
    /// Input is supplied by a radio-frequency tuner.
    pub const TUNER: Self = Self(1);
    /// Input is supplied by a camera or image sensor.
    pub const CAMERA: Self = Self(2);
    /// Input is supplied by a touch controller.
    pub const TOUCH: Self = Self(3);
}

impl InputType {
    /// 尝试将原始 `u32` 转换为 [`InputType`]。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::TUNER,
            2 => Self::CAMERA,
            3 => Self::TOUCH,
            _ => return None,
        })
    }
}

// ── 输入状态标志 ───────────────────────────────────────────────────

bitflags! {
    /// Connection, signal-lock, and orientation status of a video input.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InStatus: u32 {
        /// The attached input device is powered off.
        const NO_POWER      = 0x0000_0001;
        /// No signal is detected on the input.
        const NO_SIGNAL     = 0x0000_0002;
        /// The incoming signal has no color information.
        const NO_COLOR      = 0x0000_0004;
        /// Frames are flipped horizontally.
        const HFLIP         = 0x0000_0010;
        /// Frames are flipped vertically.
        const VFLIP         = 0x0000_0020;
        /// Horizontal synchronization is not locked.
        const NO_H_LOCK     = 0x0000_0100;
        /// The color-killer circuit is active.
        const COLOR_KILL    = 0x0000_0200;
        /// Vertical synchronization is not locked.
        const NO_V_LOCK     = 0x0000_0400;
        /// The video standard has not been identified or locked.
        const NO_STD_LOCK   = 0x0000_0800;
        /// Signal synchronization is not locked.
        const NO_SYNC       = 0x0001_0000;
        /// Equalizer lock has not been acquired.
        const NO_EQU        = 0x0002_0000;
        /// Carrier recovery failed.
        const NO_CARRIER    = 0x0004_0000;
        /// Macrovision copy protection was detected.
        const MACROVISION   = 0x0100_0000;
        /// Conditional-access decryption was denied.
        const NO_ACCESS     = 0x0200_0000;
        /// The source uses VTR time constants.
        const VTR           = 0x0400_0000;
    }
}

// ── 输入能力标志 ───────────────────────────────────────────────

bitflags! {
    /// Configuration operations supported by a video input.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InCap: u32 {
        /// Input supports `VIDIOC_S_DV_TIMINGS`.
        const DV_TIMINGS  = 0x0000_0002;
        /// Input supports `VIDIOC_S_STD`.
        const STD         = 0x0000_0004;
        /// Input supports selecting its native size.
        const NATIVE_SIZE = 0x0000_0008;
    }
}

/// 视频输出。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Output {
    /// Zero-based index of the video output being queried.
    pub index: u32, // [in] 哪个输出
    /// Null-terminated display name of the output.
    pub name: [u8; 32], // [out] 标签
    /// Sink category to which this output drives video.
    pub ty: OutputType, // [out] 输出类型
    /// Bitmask of audio outputs associated with this video output.
    pub audioset: u32, // [out] 关联的音频（位域）
    /// Index of the modulator associated with this output, if any.
    pub modulator: u32, // [out] 关联的调制器
    /// Bitmask of analog television standards supported by the output.
    pub std: StdId, // [out] 支持的视频标准
    /// Output timing and standard configuration capabilities.
    pub capabilities: OutCap, // [out] 输出能力
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 3],
}

// ── 输出类型 ──────────────────────────────────────────────────────────

/// 视频输出类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputType(
    /// Raw `V4L2_OUTPUT_TYPE_*` output-type value.
    pub u32,
);

impl OutputType {
    /// Output drives an RF modulator.
    pub const MODULATOR: Self = Self(1);
    /// Output drives an analog video connector.
    pub const ANALOG: Self = Self(2);
    /// Output drives an analog VGA overlay framebuffer.
    pub const ANALOG_VGA_OVERLAY: Self = Self(3);
}

impl OutputType {
    /// 尝试将原始 `u32` 转换为 [`OutputType`]。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::MODULATOR,
            2 => Self::ANALOG,
            3 => Self::ANALOG_VGA_OVERLAY,
            _ => return None,
        })
    }
}

// ── 输出能力标志 ──────────────────────────────────────────────

bitflags! {
    /// Configuration operations supported by a video output.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct OutCap: u32 {
        /// Output supports `VIDIOC_S_DV_TIMINGS`.
        const DV_TIMINGS  = 0x0000_0002;
        /// Output supports `VIDIOC_S_STD`.
        const STD         = 0x0000_0004;
        /// Output supports selecting its native size.
        const NATIVE_SIZE = 0x0000_0008;
    }
}
