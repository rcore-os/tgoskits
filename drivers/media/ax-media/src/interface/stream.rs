// === 采集 / 输出参数 ===

use bitflags::bitflags;

use crate::interface::{BufType, Fract};

bitflags! {
    /// 流参数能力标志。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct StreamParmCap: u32 {
        /// `timeperframe` 字段有效。
        const TIMEPERFRAME = 0x1000;
    }

    /// 流参数模式标志。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct StreamParmMode: u32 {
        /// 高质量模式。
        const HIGHQUALITY = 0x0001;
    }
}

/// 采集参数
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CaptureParm {
    /// Streaming modes supported by the capture queue.
    pub capability: StreamParmCap, // [out] 支持的模式
    /// Capture mode currently selected by the driver.
    pub capturemode: StreamParmMode, // [inout] 当前模式
    /// Time between captured frames, expressed as seconds per frame.
    pub timeperframe: Fract, // [inout] 每帧时间（秒）
    /// Driver-specific extended mode bits.
    pub extendedmode: u32, // [inout] 驱动特有扩展
    /// Number of buffers required when using `read`.
    pub readbuffers: u32, // [out] 用于读取的缓冲区数量
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 4],
}

/// 输出参数
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OutputParm {
    /// Streaming modes supported by the output queue.
    pub capability: StreamParmCap, // [out] 支持的模式
    /// Output mode currently selected by the driver.
    pub outputmode: StreamParmMode, // [inout] 当前模式
    /// Time between output frames, expressed as seconds per frame.
    pub timeperframe: Fract, // [inout] 每帧时间（秒）
    /// Driver-specific extended mode bits.
    pub extendedmode: u32, // [inout] 驱动特有扩展
    /// Number of buffers required when using `write`.
    pub writebuffers: u32, // [out] 用于写入的缓冲区数量
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 4],
}

/// 流参数（与类型相关）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StreamParm {
    /// Stream type that selects the active member of `parm`.
    pub ty: BufType, // [in] 缓冲区类型
    /// Type-specific capture or output parameters.
    pub parm: StreamParmUnion, // [inout] 流参数
}

/// Type-dependent capture or output parameters (`v4l2_streamparm.parm`).
#[repr(C)]
#[derive(Clone, Copy)]
pub union StreamParmUnion {
    /// Parameters for a video capture stream.
    pub capture: CaptureParm,
    /// Parameters for a video output stream.
    pub output: OutputParm,
    /// Raw payload storage preserving the ABI-sized union.
    pub raw_data: [u8; 200],
}
