use crate::interface::{
    buffer::{Buffer, CreateBuffers, Exportbuffer, RemoveBuffers, Requestbuffers},
    capability::Capability,
    crop::{Crop, Cropcap, Selection},
    ctrl::{Control, ExtControls, QueryCtrl, QueryExtCtrl, Querymenu},
    dv::{DvTimings, DvTimingsCap, EnumDvTimings},
    edid::Edid,
    event::{Event, EventSubscription},
    format::{Fmtdesc, Format, FrameIntervalEnum, FrameSizeEnum},
    inout::{Input, Output, StdId},
    legacy::{
        audio::{Audio, AudioOut},
        codec::{DecoderCmd, EncIndex, EncoderCmd},
        debug::{DbgChipInfo, DbgRegister},
        framebuffer::Framebuffer,
        jpegcomp::JpegCompression,
        modulator::Modulator,
        standard::Standard,
        tuner::{Frequency, FrequencyBand, HwFreqSeek, Tuner},
        vbi::SlicedVbiCap,
    },
    stream::StreamParm,
};

// ── IOCTL 编码 ───────────────────────────────────────

const DIR_WRITE: u32 = 1;
const DIR_READ: u32 = 2;
const DIRSHIFT: u32 = 30;
const VT: u8 = b'V';

const fn io(nr: u8) -> u32 {
    ((VT as u32) << 8) | (nr as u32)
}
const fn ior(nr: u8, size: u32) -> u32 {
    (DIR_READ << DIRSHIFT) | ((VT as u32) << 8) | (nr as u32) | (size << 16)
}
const fn iow(nr: u8, size: u32) -> u32 {
    (DIR_WRITE << DIRSHIFT) | ((VT as u32) << 8) | (nr as u32) | (size << 16)
}
const fn iowr(nr: u8, size: u32) -> u32 {
    ((DIR_READ | DIR_WRITE) << DIRSHIFT) | ((VT as u32) << 8) | (nr as u32) | (size << 16)
}

// ── 命令枚举 ────────────────────────────────────────────────────────

macro_rules! ioctl_defs {
    ($name:ident, $(
        $(#[$variant_doc:meta])*
        ($variant:ident, $dir:ident, $nr:expr, $ty:ty)
    ),* $(,)?) => {
        /// V4L2 ioctl 命令。
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u32)]
        pub enum $name {
            $(
                $(#[$variant_doc])*
                $variant = ioctl_defs!(@val $dir, $nr, $ty),
            )*
        }

        impl $name {
            /// Number of ioctl command variants in this enumeration.
            pub const COUNT: usize = [$(Self::$variant),*].len();
            /// All ioctl command variants in declaration order.
            pub const ALL: [$name; $name::COUNT] = [$(Self::$variant),*];

            /// Converts a raw Linux ioctl request code to a matching command.
            ///
            /// Returns `None` when `cmd` is not part of this enumeration.
            pub fn try_from_u32(cmd: u32) -> Option<Self> {
                Some(match cmd {
                    $(c if c == Self::$variant as u32 => Self::$variant,)*
                    _ => return None,
                })
            }
        }
    };
    (@val io, $nr:expr, $ty:ty) => { io($nr) };
    (@val ior, $nr:expr, $ty:ty) => { ior($nr, core::mem::size_of::<$ty>() as u32) };
    (@val iow, $nr:expr, $ty:ty) => { iow($nr, core::mem::size_of::<$ty>() as u32) };
    (@val iowr, $nr:expr, $ty:ty) => { iowr($nr, core::mem::size_of::<$ty>() as u32) };
}

// 现代 V4L2 ioctl 命令（47 个）。
ioctl_defs!(
    IoctlCmd,
    // ── 查询与枚举 ──────────────────────────────────────────
    /// Queries device capabilities (`VIDIOC_QUERYCAP`).
    (QueryCap, ior, 0, Capability),
    /// Enumerates supported image formats (`VIDIOC_ENUM_FMT`).
    (EnumFmt, iowr, 2, Fmtdesc),
    /// Enumerates frame sizes for a pixel format
    /// (`VIDIOC_ENUM_FRAMESIZES`).
    (EnumFrameSizes, iowr, 74, FrameSizeEnum),
    /// Enumerates frame intervals for a pixel format and frame size
    /// (`VIDIOC_ENUM_FRAMEINTERVALS`).
    (EnumFrameIntervals, iowr, 75, FrameIntervalEnum),
    // ── 格式协商 ───────────────────────────────────────────
    /// Gets the active image or overlay format (`VIDIOC_G_FMT`).
    (GFmt, iowr, 4, Format),
    /// Sets and negotiates the image or overlay format
    /// (`VIDIOC_S_FMT`).
    (SFmt, iowr, 5, Format),
    /// Validates an image or overlay format without applying it
    /// (`VIDIOC_TRY_FMT`).
    (TryFmt, iowr, 64, Format),
    // ── 缓冲区管理 ────────────────────────────────────────────
    /// Allocates or releases queue buffers (`VIDIOC_REQBUFS`).
    (ReqBufs, iowr, 8, Requestbuffers),
    /// Queries metadata for a queued buffer (`VIDIOC_QUERYBUF`).
    (QueryBuf, iowr, 9, Buffer),
    /// Queues a buffer for capture or output (`VIDIOC_QBUF`).
    (QBuf, iowr, 15, Buffer),
    /// Dequeues a completed or failed buffer (`VIDIOC_DQBUF`).
    (DQBuf, iowr, 17, Buffer),
    /// Prepares a buffer for later queuing (`VIDIOC_PREPARE_BUF`).
    (PrepareBuf, iowr, 93, Buffer),
    /// Creates additional buffers with an explicit format
    /// (`VIDIOC_CREATE_BUFS`).
    (CreateBufs, iowr, 92, CreateBuffers),
    /// Removes a range of buffers from a queue (`VIDIOC_REMOVE_BUFS`).
    (RemoveBufs, iowr, 104, RemoveBuffers),
    /// Exports a buffer as a DMA-BUF descriptor (`VIDIOC_EXPBUF`).
    (ExpBuf, iowr, 16, Exportbuffer),
    // ── 流式传输 ────────────────────────────────────────────────────
    /// Starts streaming on a queue (`VIDIOC_STREAMON`).
    (StreamOn, iow, 18, i32),
    /// Stops streaming on a queue (`VIDIOC_STREAMOFF`).
    (StreamOff, iow, 19, i32),
    // ── 流参数 ─────────────────────────────────────────
    /// Gets capture or output stream parameters (`VIDIOC_G_PARM`).
    (GParm, iowr, 21, StreamParm),
    /// Sets capture or output stream parameters (`VIDIOC_S_PARM`).
    (SParm, iowr, 22, StreamParm),
    // ── 优先级（core 层维护，device.rs 拦截） ──────────────
    /// Gets the file-handle priority (`VIDIOC_G_PRIORITY`).
    (GPriority, ior, 67, u32),
    /// Sets the file-handle priority (`VIDIOC_S_PRIORITY`).
    (SPriority, iow, 68, u32),
    // ── 输入/输出选择 ─────────────────────────────────────
    /// Enumerates video inputs (`VIDIOC_ENUMINPUT`).
    (EnumInput, iowr, 26, Input),
    /// Gets the active video input index (`VIDIOC_G_INPUT`).
    (GInput, ior, 38, i32),
    /// Selects the active video input (`VIDIOC_S_INPUT`).
    (SInput, iowr, 39, i32),
    /// Enumerates video outputs (`VIDIOC_ENUMOUTPUT`).
    (EnumOutput, iowr, 48, Output),
    /// Gets the active video output index (`VIDIOC_G_OUTPUT`).
    (GOutput, ior, 46, i32),
    /// Selects the active video output (`VIDIOC_S_OUTPUT`).
    (SOutput, iowr, 47, i32),
    // ── 控制 ─────────────────────────────────────────────────────
    /// Queries a legacy control descriptor (`VIDIOC_QUERYCTRL`).
    (QueryCtrl, iowr, 36, QueryCtrl),
    /// Queries an extended or compound control descriptor
    /// (`VIDIOC_QUERY_EXT_CTRL`).
    (QueryExtCtrl, iowr, 103, QueryExtCtrl),
    /// Reads one or more extended control values (`VIDIOC_G_EXT_CTRLS`).
    (GExtCtrls, iowr, 71, ExtControls),
    /// Writes one or more extended control values (`VIDIOC_S_EXT_CTRLS`).
    (SExtCtrls, iowr, 72, ExtControls),
    /// Validates extended control values without applying them
    /// (`VIDIOC_TRY_EXT_CTRLS`).
    (TryExtCtrls, iowr, 73, ExtControls),
    /// Queries an entry of a menu control (`VIDIOC_QUERYMENU`).
    (QueryMenu, iowr, 37, Querymenu),
    // ── 裁剪 / Selection ─────────────────────────────────────────
    /// Queries legacy crop capabilities (`VIDIOC_CROPCAP`).
    (CropCap, iowr, 58, Cropcap),
    /// Gets a selection rectangle (`VIDIOC_G_SELECTION`).
    (GSelection, iowr, 94, Selection),
    /// Sets a selection rectangle (`VIDIOC_S_SELECTION`).
    (SSelection, iowr, 95, Selection),
    // ── EDID ─────────────────────────────────────────────────────
    /// Reads EDID blocks from the device (`VIDIOC_G_EDID`).
    (GEdid, iowr, 40, Edid),
    /// Writes EDID blocks to the device (`VIDIOC_S_EDID`).
    (SEdid, iowr, 41, Edid),
    // ── DV timings ───────────────────────────────────────────────
    /// Sets digital-video timings (`VIDIOC_S_DV_TIMINGS`).
    (SDvTimings, iowr, 87, DvTimings),
    /// Gets the active digital-video timings (`VIDIOC_G_DV_TIMINGS`).
    (GDvTimings, iowr, 88, DvTimings),
    /// Enumerates supported digital-video timings
    /// (`VIDIOC_ENUM_DV_TIMINGS`).
    (EnumDvTimings, iowr, 98, EnumDvTimings),
    /// Queries the digital-video timings detected on the input
    /// (`VIDIOC_QUERY_DV_TIMINGS`).
    (QueryDvTimings, ior, 99, DvTimings),
    /// Queries digital-video timing capabilities (`VIDIOC_DV_TIMINGS_CAP`).
    (DvTimingsCap, iowr, 100, DvTimingsCap),
    // ── 日志 ─────────────────────────────────────────────────────
    /// Logs the current device status (`VIDIOC_LOG_STATUS`).
    (LogStatus, io, 70, ()),
    // ── 事件（device.rs 拦截路由到驱动回调） ──────────────────
    /// Dequeues a pending V4L2 event (`VIDIOC_DQEVENT`).
    (DQEvent, ior, 89, Event),
    /// Subscribes to a V4L2 event (`VIDIOC_SUBSCRIBE_EVENT`).
    (SubscribeEvent, iow, 90, EventSubscription),
    /// Unsubscribes from a V4L2 event (`VIDIOC_UNSUBSCRIBE_EVENT`).
    (UnsubscribeEvent, iow, 91, EventSubscription),
);

// 遗留 V4L2 ioctl 命令（36 个）
ioctl_defs!(
    LegacyIoctlCmd,
    // ── G/S_CTRL ───────
    /// Gets a legacy scalar control value (`VIDIOC_G_CTRL`).
    (GCtrl, iowr, 27, Control),
    /// Sets a legacy scalar control value (`VIDIOC_S_CTRL`).
    (SCtrl, iowr, 28, Control),
    // ── Overlay 帧缓冲 ──────────────────────────────────────
    /// Gets overlay framebuffer parameters (`VIDIOC_G_FBUF`).
    (GFbuf, ior, 10, Framebuffer),
    /// Sets overlay framebuffer parameters (`VIDIOC_S_FBUF`).
    (SFbuf, iow, 11, Framebuffer),
    /// Enables or disables overlay video output (`VIDIOC_OVERLAY`).
    (Overlay, iow, 14, i32),
    // ── 模拟电视标准 ───────────────────────────────────
    /// Gets the active analog television standard (`VIDIOC_G_STD`).
    (GStd, ior, 23, StdId),
    /// Selects the analog television standard (`VIDIOC_S_STD`).
    (SStd, iow, 24, StdId),
    /// Enumerates supported analog television standards
    /// (`VIDIOC_ENUMSTD`).
    (EnumStd, iowr, 25, Standard),
    /// Detects the currently received analog television standard
    /// (`VIDIOC_QUERYSTD`).
    (QueryStd, ior, 63, StdId),
    // ── Tuner/Radio ────────────────────────────────────
    /// Gets tuner status and capabilities (`VIDIOC_G_TUNER`).
    (GTuner, iowr, 29, Tuner),
    /// Sets tuner audio mode and parameters (`VIDIOC_S_TUNER`).
    (STuner, iow, 30, Tuner),
    /// Gets the tuner or radio frequency (`VIDIOC_G_FREQUENCY`).
    (GFrequency, iowr, 56, Frequency),
    /// Sets the tuner or radio frequency (`VIDIOC_S_FREQUENCY`).
    (SFrequency, iow, 57, Frequency),
    /// Enumerates supported tuner frequency bands
    /// (`VIDIOC_ENUM_FREQ_BANDS`).
    (EnumFreqBands, iowr, 101, FrequencyBand),
    /// Starts a hardware-assisted frequency search
    /// (`VIDIOC_S_HW_FREQ_SEEK`).
    (SHwFreqSeek, iow, 82, HwFreqSeek),
    // ── 调制器 ─────────────────────────────────────────
    /// Gets modulator capabilities and state (`VIDIOC_G_MODULATOR`).
    (GModulator, iowr, 54, Modulator),
    /// Sets modulator audio subchannels (`VIDIOC_S_MODULATOR`).
    (SModulator, iow, 55, Modulator),
    // ── 音频 I/O ───────────────────────────────────────
    /// Gets audio-input parameters (`VIDIOC_G_AUDIO`).
    (GAudio, ior, 33, Audio),
    /// Sets audio-input parameters (`VIDIOC_S_AUDIO`).
    (SAudio, iow, 34, Audio),
    /// Enumerates audio inputs (`VIDIOC_ENUMAUDIO`).
    (EnumAudio, iowr, 65, Audio),
    /// Gets audio-output parameters (`VIDIOC_G_AUDOUT`).
    (GAudioOut, ior, 49, AudioOut),
    /// Sets audio-output parameters (`VIDIOC_S_AUDOUT`).
    (SAudioOut, iow, 50, AudioOut),
    /// Enumerates audio outputs (`VIDIOC_ENUMAUDOUT`).
    (EnumAudioOut, iowr, 66, AudioOut),
    // ── 裁剪旧 API ─────────────────────────────────────
    /// Gets the legacy crop rectangle (`VIDIOC_G_CROP`).
    (GCrop, iowr, 59, Crop),
    /// Sets the legacy crop rectangle (`VIDIOC_S_CROP`).
    (SCrop, iow, 60, Crop),
    // ── JPEG 压缩旧 API ────────────────────────────────
    /// Gets legacy JPEG compression parameters (`VIDIOC_G_JPEGCOMP`).
    (GJpegComp, ior, 61, JpegCompression),
    /// Sets legacy JPEG compression parameters (`VIDIOC_S_JPEGCOMP`).
    (SJpegComp, iow, 62, JpegCompression),
    // ── Sliced VBI ─────────────────────────────────────
    /// Queries sliced VBI capabilities (`VIDIOC_G_SLICED_VBI_CAP`).
    (GSlicedVbiCap, iowr, 69, SlicedVbiCap),
    // ── Stateful codec ─────────────────────────────────
    /// Gets encoder frame-index entries (`VIDIOC_G_ENC_INDEX`).
    (GEncIndex, ior, 76, EncIndex),
    /// Executes an encoder command (`VIDIOC_ENCODER_CMD`).
    (EncoderCmd, iowr, 77, EncoderCmd),
    /// Validates an encoder command without executing it
    /// (`VIDIOC_TRY_ENCODER_CMD`).
    (TryEncoderCmd, iowr, 78, EncoderCmd),
    /// Executes a decoder command (`VIDIOC_DECODER_CMD`).
    (DecoderCmd, iowr, 96, DecoderCmd),
    /// Validates a decoder command without executing it
    /// (`VIDIOC_TRY_DECODER_CMD`).
    (TryDecoderCmd, iowr, 97, DecoderCmd),
    // ── 调试 ───────────────────────────────────────────
    /// Writes a debug register (`VIDIOC_DBG_S_REGISTER`).
    (DbgSRegister, iow, 79, DbgRegister),
    /// Reads a debug register (`VIDIOC_DBG_G_REGISTER`).
    (DbgGRegister, iowr, 80, DbgRegister),
    /// Queries debug chip information (`VIDIOC_DBG_G_CHIP_INFO`).
    (DbgGChipInfo, iowr, 102, DbgChipInfo),
);

// ── 统一命令枚举（modern + legacy）──────────────────────────

/// Normalized modern or legacy V4L2 ioctl command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoIoctl {
    /// A modern V4L2 ioctl command.
    Modern(
        /// The modern command represented by `IoctlCmd`.
        IoctlCmd,
    ),
    /// A legacy V4L2 ioctl command.
    Legacy(
        /// The legacy command represented by `LegacyIoctlCmd`.
        LegacyIoctlCmd,
    ),
}

impl VideoIoctl {
    /// 由原始 ioctl 命令号归一化；未知命令返回 `None`（对应 ENOTTY）。
    pub fn try_from_u32(cmd: u32) -> Option<Self> {
        IoctlCmd::try_from_u32(cmd)
            .map(Self::Modern)
            .or_else(|| LegacyIoctlCmd::try_from_u32(cmd).map(Self::Legacy))
    }

    /// 原始命令号。
    pub(crate) fn raw(self) -> u32 {
        match self {
            Self::Modern(c) => c as u32,
            Self::Legacy(c) => c as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验 priority 编码。
    #[test]
    fn priority_ioctl_codes_match_linux() {
        assert_eq!(IoctlCmd::GPriority as u32, 0x8004_5643);
        assert_eq!(IoctlCmd::SPriority as u32, 0x4004_5644);
        assert_eq!(
            IoctlCmd::try_from_u32(0x8004_5643),
            Some(IoctlCmd::GPriority)
        );
        assert_eq!(
            IoctlCmd::try_from_u32(0x4004_5644),
            Some(IoctlCmd::SPriority)
        );
    }

    /// 无效 ioctl 校验。
    #[test]
    fn unknown_and_normalization() {
        assert_eq!(IoctlCmd::try_from_u32(0xdead_beef), None);
        assert_eq!(IoctlCmd::try_from_u32(0x8004_562D), None); // 表外 nr=45
        assert_eq!(LegacyIoctlCmd::try_from_u32(0xdead_beef), None);
        assert_eq!(VideoIoctl::try_from_u32(0xdead_beef), None);
        assert_eq!(
            VideoIoctl::try_from_u32(IoctlCmd::QueryCtrl as u32),
            Some(VideoIoctl::Modern(IoctlCmd::QueryCtrl))
        );
        assert_eq!(
            VideoIoctl::try_from_u32(LegacyIoctlCmd::GCtrl as u32),
            Some(VideoIoctl::Legacy(LegacyIoctlCmd::GCtrl))
        );
        assert_eq!(IoctlCmd::try_from_u32(LegacyIoctlCmd::GCtrl as u32), None);
        assert_eq!(IoctlCmd::try_from_u32(LegacyIoctlCmd::SCtrl as u32), None);
    }

    /// 覆盖率检查。
    #[test]
    fn ioctl_count_matches_linux() {
        assert_eq!(IoctlCmd::COUNT, 47);
        assert_eq!(LegacyIoctlCmd::COUNT, 36);
        assert_eq!(IoctlCmd::COUNT + LegacyIoctlCmd::COUNT, 83);
        for c in IoctlCmd::ALL {
            assert_eq!(IoctlCmd::try_from_u32(c as u32), Some(c));
        }
        for c in LegacyIoctlCmd::ALL {
            assert_eq!(LegacyIoctlCmd::try_from_u32(c as u32), Some(c));
        }
        // 现代/遗留命令号互不重叠。
        for m in IoctlCmd::ALL {
            assert_eq!(LegacyIoctlCmd::try_from_u32(m as u32), None);
        }
        for l in LegacyIoctlCmd::ALL {
            assert_eq!(IoctlCmd::try_from_u32(l as u32), None);
        }
    }
}
