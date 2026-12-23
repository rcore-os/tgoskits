//! 编码器/解码器命令结构。

use bitflags::bitflags;

// ── 编码器索引 ────────────────────────────────────────────────────

/// Number of frame-index entries carried by [`EncIndex`].
pub const ENC_IDX_ENTRIES: usize = 64;

/// 编码器索引条目。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EncIndexEntry {
    /// Byte offset of the frame from the start of the encoded stream.
    pub offset: u64, // [out] 帧在流中的偏移
    /// Presentation timestamp of the frame.
    pub pts: u64, // [out] 帧的 PTS 时间戳
    /// Encoded frame length, in bytes.
    pub length: u32, // [out] 帧长度
    /// Frame type encoded with [`EncIdxFrame`] values.
    pub flags: u32, // [out] 帧类型（EncIdxFrame 值）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
}

/// 编码器索引帧类型 — `V4L2_ENC_IDX_FRAME_*`。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncIdxFrame {
    /// Intra-coded (key) frame.
    I = 0,
    /// Predicted frame encoded from an earlier reference frame.
    P = 1,
    /// Bidirectionally predicted frame.
    B = 2,
}

/// 编码器索引。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EncIndex {
    /// Number of valid entries in `entry`.
    pub entries: u32, // [out] 条目数量
    /// Maximum number of entries the driver can report.
    pub entries_cap: u32, // [out] 条目容量
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 4],
    /// Fixed-size table whose first `entries` slots contain valid indices.
    pub entry: [EncIndexEntry; ENC_IDX_ENTRIES],
}

// ── 编码器命令 ────────────────────────────────────────────────────

/// 编码器命令 — `V4L2_ENC_CMD_*`。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncCmd(
    /// Raw `V4L2_ENC_CMD_*` encoder-command value.
    pub u32,
);

impl EncCmd {
    /// Start encoding.
    pub const START: Self = Self(0);
    /// Stop encoding.
    pub const STOP: Self = Self(1);
    /// Pause encoding while preserving state.
    pub const PAUSE: Self = Self(2);
    /// Resume encoding after a pause.
    pub const RESUME: Self = Self(3);
}

bitflags! {
    /// 编码器命令标志 — `V4L2_ENC_CMD_STOP_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct EncCmdFlags: u32 {
        /// Stop only after completing the current group of pictures.
        const STOP_AT_GOP_END = 1 << 0;
    }
}

/// 编码器命令。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EncoderCmd {
    /// Encoder command to execute.
    pub cmd: EncCmd, // [in] 命令
    /// Command-specific modifier flags.
    pub flags: EncCmdFlags, // [in] 命令标志
    /// Command-specific word payload.
    pub data: [u32; 8], // [inout] 命令数据
}

// ── 解码器命令 ────────────────────────────────────────────────────

/// 解码器命令 — `V4L2_DEC_CMD_*`。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecCmd(
    /// Raw `V4L2_DEC_CMD_*` decoder-command value.
    pub u32,
);

impl DecCmd {
    /// Start or resume decoding.
    pub const START: Self = Self(0);
    /// Stop decoding.
    pub const STOP: Self = Self(1);
    /// Pause decoding while preserving state.
    pub const PAUSE: Self = Self(2);
    /// Resume decoding after a pause.
    pub const RESUME: Self = Self(3);
    /// Flush queued decoder state without changing the stream.
    pub const FLUSH: Self = Self(4);
}

bitflags! {
    /// 解码器命令标志 — `V4L2_DEC_CMD_START_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DecStartFlags: u32 {
        /// Mute audio output when decoding starts.
        const MUTE_AUDIO = 1 << 0;
    }
}

bitflags! {
    /// 解码器命令标志 — `V4L2_DEC_CMD_PAUSE_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DecPauseFlags: u32 {
        /// Display black frames while decoding is paused.
        const TO_BLACK = 1 << 0;
    }
}

bitflags! {
    /// 解码器命令标志 — `V4L2_DEC_CMD_STOP_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DecStopFlags: u32 {
        /// Display black frames instead of frozen output when stopped.
        const TO_BLACK     = 1 << 0;
        /// Stop immediately instead of draining queued frames.
        const IMMEDIATELY  = 1 << 1;
    }
}

/// 解码器 STOP 参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DecStop {
    /// Presentation timestamp at which decoding should stop.
    pub pts: u64,
}

/// 解码器 START 参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DecStart {
    /// Playback speed in thousandths; zero or 1000 is normal, while 1 and -1
    /// step a single frame forward or backward.
    pub speed: i32,
    /// Start-format requirement (`V4L2_DEC_START_FMT_*`).
    pub format: u32,
}

/// 解码器载荷联合。
#[repr(C)]
#[derive(Clone, Copy)]
pub union DecoderPayload {
    /// Parameters for [`DecCmd::STOP`].
    pub stop: DecStop,
    /// Parameters for [`DecCmd::START`].
    pub start: DecStart,
    /// Raw payload storage preserving the ABI-sized union.
    pub raw: [u32; 16],
}

impl core::fmt::Debug for DecoderPayload {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // 按原始 64 字节打印，不解引用具体语义字段。
        f.debug_tuple("DecoderPayload")
            .field(&unsafe { self.raw })
            .finish()
    }
}

/// 解码器命令。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DecoderCmd {
    /// Decoder command to execute.
    pub cmd: DecCmd, // [in] 命令
    /// Command-specific modifier bits for `cmd`.
    pub flags: u32, // [in] 命令标志（按命令解释为对应位集）
    /// Command-specific argument union.
    pub payload: DecoderPayload, // [inout] 命令载荷
}
