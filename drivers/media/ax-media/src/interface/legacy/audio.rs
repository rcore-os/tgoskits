//! 音频输入/输出结构。

use bitflags::bitflags;

/// 音频输入。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Audio {
    /// Zero-based index of the audio input being queried.
    pub index: u32, // [in] 音频输入索引
    /// Null-terminated display name of the audio input.
    pub name: [u8; 32], // [out] 名称
    /// Audio capabilities supported by the input.
    pub capability: AudioCap, // [out] 音频能力
    /// Current driver-specific audio mode.
    pub mode: u32, // [inout] 音频模式
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
}

/// 音频输出。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AudioOut {
    /// Zero-based index of the audio output being queried.
    pub index: u32, // [in] 音频输出索引
    /// Null-terminated display name of the audio output.
    pub name: [u8; 32], // [out] 名称
    /// Audio capabilities supported by the output.
    pub capability: AudioCap, // [out] 音频能力
    /// Current driver-specific audio mode.
    pub mode: u32, // [inout] 音频模式
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
}

// ── 音频能力标志 ───────────────────────────────────────────────────

bitflags! {
    /// Capability flags advertised by an audio input or output.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct AudioCap: u32 {
        /// Input or output supports stereo audio.
        const STEREO = 0x0001;
        /// Input or output supports Automatic Volume Level (AVL) control.
        const AVL    = 0x0002;
    }
}
