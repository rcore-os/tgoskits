/// V4L2 buffer-request and streaming-buffer structures.
pub mod buffer;
pub mod capability;
/// V4L2 color-space, transfer-function, encoding, and quantization identifiers.
pub mod colorspace;
pub mod crop;
pub mod ctrl;
pub mod dv;
pub mod edid;
pub mod event;
pub mod format;
pub mod inout;
pub mod legacy;
/// V4L2 capture and output streaming parameters.
pub mod stream;

/// A rectangle in V4L2 pixel coordinates.
///
/// `left` and `top` are signed offsets, while `width` and `height` are
/// non-negative dimensions in pixels.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    /// Horizontal offset of the rectangle's left edge, in pixels.
    pub left: i32,
    /// Vertical offset of the rectangle's top edge, in pixels.
    pub top: i32,
    /// Rectangle width, in pixels.
    pub width: u32,
    /// Rectangle height, in pixels.
    pub height: u32,
}

/// 分数（分子/分母）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Fract {
    /// Rational numerator, such as the frame interval in 100 ns units.
    pub numerator: u32,
    /// Rational denominator; a zero value represents an invalid fraction.
    pub denominator: u32,
}

impl Fract {
    /// 创建新的 `Fract`，指定分子和分母。
    pub const fn new(numerator: u32, denominator: u32) -> Self {
        Self {
            numerator,
            denominator,
        }
    }

    /// 使用连分数化简当前分数。
    pub fn simplify(&mut self) {
        let mut an = [0u32; 8];
        let mut x = self.numerator;
        let mut y = self.denominator;
        let mut n: usize = 0;
        while n < 8 && y != 0 {
            an[n] = x / y;
            if an[n] >= 333 {
                if n < 2 {
                    n += 1;
                }
                break;
            }
            let r = x - an[n] * y;
            x = y;
            y = r;
            n += 1;
        }
        // 回展为整数分数，固定 8 项无需堆分配。
        let mut exp_x: u32 = 0;
        let mut exp_y: u32 = 1;
        for i in (0..n).rev() {
            let r = exp_y;
            // 展开时用 u64 避免溢出，超出则截断到 u32::MAX。
            let tmp = (an[i] as u64) * (exp_y as u64) + (exp_x as u64);
            exp_y = if tmp > u32::MAX as u64 {
                u32::MAX
            } else {
                tmp as u32
            };
            exp_x = r;
        }
        self.numerator = exp_y;
        self.denominator = exp_x;
    }

    /// 从 `dwFrameInterval`（100ns 单位）创建 `Fract`。
    ///
    /// 等价于 `interval / 10_000_000` 再经 [`Self::simplify`] 化简，
    pub fn from_interval(interval: u32) -> Self {
        let mut f = Self {
            numerator: interval,
            denominator: 10_000_000,
        };
        f.simplify();
        f
    }

    /// 将本 `Fract`（timeperframe）转换为 `dwFrameInterval`（100ns 单位）。
    pub fn to_interval(self) -> u32 {
        // 分母为 0 或换算会溢出时饱和到 u32::MAX。
        if self.denominator == 0 || self.numerator / self.denominator >= u32::MAX / 10_000_000 {
            return u32::MAX;
        }
        let mut multiplier: u32 = 10_000_000;
        let mut denom = self.denominator;
        let numer = self.numerator;
        while numer > u32::MAX / multiplier {
            multiplier /= 2;
            denom /= 2;
        }
        if denom == 0 {
            return 0;
        }
        numer * multiplier / denom
    }
}

/// 场顺序。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Field(
    /// Raw `V4L2_FIELD_*` field-layout value.
    pub u32,
);

impl Field {
    /// Driver may choose no field, top, bottom, or interlaced layout.
    pub const ANY: Self = Self(0); // 驱动可在无、顶场、底场、隔行中自行选择
    /// The device has no field/interlace concept.
    pub const NO_FIELD: Self = Self(1); // 该设备没有场
    /// Buffer contains only the top field.
    pub const TOP: Self = Self(2); // 仅顶场
    /// Buffer contains only the bottom field.
    pub const BOTTOM: Self = Self(3); // 仅底场
    /// Buffer contains both fields interleaved in a single image.
    pub const INTERLACED: Self = Self(4); // 两场隔行
    /// Fields are sequential, with the top field stored first.
    pub const SEQ_TB: Self = Self(5); // 两场顺序，先顶后底
    /// Fields are sequential, with the bottom field stored first.
    pub const SEQ_BT: Self = Self(6); // 两场顺序，先底后顶
    /// The two fields alternate between separate buffers.
    pub const ALTERNATE: Self = Self(7); // 两场交替放入独立的缓冲区
    /// Both fields are interlaced and transferred top field first.
    pub const INTERLACED_TB: Self = Self(8); // 两场隔行，顶场在前，先传输顶场
    /// Both fields are interlaced and transferred bottom field first.
    pub const INTERLACED_BT: Self = Self(9); // 两场隔行，顶场在前，先传输底场
}

impl Field {
    /// 若该 Field 包含顶场则返回 true。
    pub const fn has_top(self) -> bool {
        matches!(
            self,
            Self::TOP
                | Self::INTERLACED
                | Self::INTERLACED_TB
                | Self::INTERLACED_BT
                | Self::SEQ_TB
                | Self::SEQ_BT
        )
    }

    /// 若该 Field 包含底场则返回 true。
    pub const fn has_bottom(self) -> bool {
        matches!(
            self,
            Self::BOTTOM
                | Self::INTERLACED
                | Self::INTERLACED_TB
                | Self::INTERLACED_BT
                | Self::SEQ_TB
                | Self::SEQ_BT
        )
    }

    /// 若该 Field 是隔行则返回 true。
    pub const fn is_interlaced(self) -> bool {
        matches!(
            self,
            Self::INTERLACED | Self::INTERLACED_TB | Self::INTERLACED_BT
        )
    }

    /// 若该 Field 是顺序则返回 true。
    pub const fn is_sequential(self) -> bool {
        matches!(self, Self::SEQ_TB | Self::SEQ_BT)
    }
}

/// 缓冲区 / 流类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufType(
    /// Raw `V4L2_BUF_TYPE_*` stream-type value.
    pub u32,
);

impl BufType {
    /// Single-planar video capture stream.
    pub const VIDEO_CAPTURE: Self = Self(1);
    /// Single-planar video output stream.
    pub const VIDEO_OUTPUT: Self = Self(2);
    /// Video capture rendered directly to a framebuffer overlay.
    pub const VIDEO_OVERLAY: Self = Self(3);
    /// Raw vertical-blanking-interval (VBI) capture stream.
    pub const VBI_CAPTURE: Self = Self(4);
    /// Raw vertical-blanking-interval (VBI) output stream.
    pub const VBI_OUTPUT: Self = Self(5);
    /// Sliced VBI capture stream.
    pub const SLICED_VBI_CAPTURE: Self = Self(6);
    /// Sliced VBI output stream.
    pub const SLICED_VBI_OUTPUT: Self = Self(7);
    /// Video output rendered onto an overlay framebuffer.
    pub const VIDEO_OUTPUT_OVERLAY: Self = Self(8);
    /// Multi-planar video capture stream.
    pub const VIDEO_CAPTURE_MPLANE: Self = Self(9);
    /// Multi-planar video output stream.
    pub const VIDEO_OUTPUT_MPLANE: Self = Self(10);
    /// Software-defined-radio (SDR) capture stream.
    pub const SDR_CAPTURE: Self = Self(11);
    /// Software-defined-radio (SDR) output stream.
    pub const SDR_OUTPUT: Self = Self(12);
    /// Metadata capture stream associated with a media device.
    pub const META_CAPTURE: Self = Self(13);
    /// Metadata output stream associated with a media device.
    pub const META_OUTPUT: Self = Self(14);
    /// Driver-private buffer type.
    pub const PRIVATE: Self = Self(0x80);
}

impl BufType {
    /// Returns `true` when this value is one of the standard V4L2 buffer types.
    pub const fn is_valid(self) -> bool {
        matches!(
            self,
            Self::VIDEO_CAPTURE
                | Self::VIDEO_OUTPUT
                | Self::VIDEO_OVERLAY
                | Self::VBI_CAPTURE
                | Self::VBI_OUTPUT
                | Self::SLICED_VBI_CAPTURE
                | Self::SLICED_VBI_OUTPUT
                | Self::VIDEO_OUTPUT_OVERLAY
                | Self::VIDEO_CAPTURE_MPLANE
                | Self::VIDEO_OUTPUT_MPLANE
                | Self::SDR_CAPTURE
                | Self::SDR_OUTPUT
                | Self::META_CAPTURE
                | Self::META_OUTPUT
                | Self::PRIVATE
        )
    }

    /// Returns `true` for multi-planar video capture or output streams.
    pub const fn is_multiplanar(self) -> bool {
        matches!(self, Self::VIDEO_CAPTURE_MPLANE | Self::VIDEO_OUTPUT_MPLANE)
    }

    /// Returns `true` when the buffer type describes an output stream.
    pub const fn is_output(self) -> bool {
        matches!(
            self,
            Self::VIDEO_OUTPUT
                | Self::VIDEO_OUTPUT_MPLANE
                | Self::VIDEO_OUTPUT_OVERLAY
                | Self::VBI_OUTPUT
                | Self::SLICED_VBI_OUTPUT
                | Self::SDR_OUTPUT
                | Self::META_OUTPUT
        )
    }

    /// Returns `true` for valid non-output buffer types, including capture and
    /// overlay streams.
    pub const fn is_capture(self) -> bool {
        self.is_valid() && !self.is_output()
    }

    /// 尝试将原始 u32 值转换为 [`BufType`]。
    ///
    /// 若该值不对应任何已知变体，则返回 `None`。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::VIDEO_CAPTURE,
            2 => Self::VIDEO_OUTPUT,
            3 => Self::VIDEO_OVERLAY,
            4 => Self::VBI_CAPTURE,
            5 => Self::VBI_OUTPUT,
            6 => Self::SLICED_VBI_CAPTURE,
            7 => Self::SLICED_VBI_OUTPUT,
            8 => Self::VIDEO_OUTPUT_OVERLAY,
            9 => Self::VIDEO_CAPTURE_MPLANE,
            10 => Self::VIDEO_OUTPUT_MPLANE,
            11 => Self::SDR_CAPTURE,
            12 => Self::SDR_OUTPUT,
            13 => Self::META_CAPTURE,
            14 => Self::META_OUTPUT,
            0x80 => Self::PRIVATE,
            _ => return None,
        })
    }
}

/// A V4L2 timestamp expressed as whole seconds and microseconds.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Timeval {
    /// Seconds since the timestamp epoch.
    pub tv_sec: i64,
    /// Microseconds within the second, in the range `0..1_000_000`.
    pub tv_usec: i64,
}

/// 内核 timespec — 与 64 位系统上的 `struct __kernel_timespec` 一致（16 字节）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Timespec {
    /// Seconds since the timestamp epoch.
    pub tv_sec: i64,
    /// Nanoseconds within the second, in the range `0..1_000_000_000`.
    pub tv_nsec: i64,
}

/// V4L2 timecode attached to a captured or output frame.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Timecode {
    /// Timecode type identifier, matching `V4L2_TC_TYPE_*`.
    pub ty: u32,
    /// Timecode flags, matching `V4L2_TC_FLAG_*`.
    pub flags: u32,
    /// Frame number within the current second.
    pub frames: u8,
    /// Seconds component, in the range `0..60`.
    pub seconds: u8,
    /// Minutes component, in the range `0..60`.
    pub minutes: u8,
    /// Hours component, in the range `0..24`.
    pub hours: u8,
    /// Four user-defined binary groups encoded as raw bytes.
    pub userbits: [u8; 4],
}

#[cfg(test)]
mod abi_tests {
    use super::{
        buffer::{Buffer, Exportbuffer, Requestbuffers},
        capability::Capability,
        crop::{Crop, Cropcap, Selection},
        ctrl::{Control, ExtControl, QueryCtrl, Querymenu},
        event::{Event, EventSubscription},
        format::{Fmtdesc, Format, FrameIntervalEnum, FrameSizeEnum},
        inout::{Input, Output},
        stream::StreamParm,
    };
    use crate::interface::{
        dv::{BtTimings, BtTimingsCap, DvTimings, DvTimingsCap, EnumDvTimings},
        edid::Edid,
        format::FmtFlag,
        legacy::{
            audio::{Audio, AudioOut},
            codec::{DecoderCmd, EncIndex, EncoderCmd},
            debug::{DbgChipInfo, DbgMatch, DbgRegister},
            framebuffer::Framebuffer,
            jpegcomp::JpegCompression,
            modulator::Modulator,
            standard::Standard,
            tuner::{Frequency, FrequencyBand, HwFreqSeek, Tuner},
            vbi::SlicedVbiCap,
        },
    };

    #[test]
    fn abi_sizes_match_linux() {
        // 核心 UAPI 结构（RISC-V 64 / x86_64，packed）
        assert_eq!(core::mem::size_of::<Capability>(), 104);
        assert_eq!(core::mem::size_of::<Fmtdesc>(), 64);
        assert_eq!(core::mem::size_of::<FrameSizeEnum>(), 44);
        assert_eq!(core::mem::size_of::<FrameIntervalEnum>(), 52);
        assert_eq!(core::mem::size_of::<Format>(), 208);
        assert_eq!(core::mem::size_of::<Requestbuffers>(), 20);
        assert_eq!(core::mem::size_of::<Buffer>(), 88);
        assert_eq!(core::mem::size_of::<Exportbuffer>(), 64);
        assert_eq!(core::mem::size_of::<Cropcap>(), 44);
        assert_eq!(core::mem::size_of::<Crop>(), 20);
        assert_eq!(core::mem::size_of::<Selection>(), 64);
        assert_eq!(core::mem::size_of::<Control>(), 8);
        assert_eq!(core::mem::size_of::<ExtControl>(), 20);
        assert_eq!(core::mem::size_of::<QueryCtrl>(), 68);
        assert_eq!(core::mem::size_of::<Querymenu>(), 44);
        assert_eq!(core::mem::size_of::<Input>(), 80);
        assert_eq!(core::mem::size_of::<Output>(), 72);
        assert_eq!(core::mem::size_of::<StreamParm>(), 204);
        assert_eq!(core::mem::size_of::<EventSubscription>(), 32);
        assert_eq!(core::mem::size_of::<Event>(), 136);
        assert_eq!(core::mem::size_of::<FmtFlag>(), 4);
        // 遗留/编解码/调谐等（与 videodev2.h / v4l2-common.h 一致）
        assert_eq!(core::mem::size_of::<Framebuffer>(), 48);
        assert_eq!(core::mem::size_of::<Standard>(), 72);
        assert_eq!(core::mem::size_of::<Tuner>(), 84);
        assert_eq!(core::mem::size_of::<Modulator>(), 68);
        assert_eq!(core::mem::size_of::<Frequency>(), 44);
        assert_eq!(core::mem::size_of::<FrequencyBand>(), 64);
        assert_eq!(core::mem::size_of::<HwFreqSeek>(), 48);
        assert_eq!(core::mem::size_of::<Audio>(), 52);
        assert_eq!(core::mem::size_of::<AudioOut>(), 52);
        assert_eq!(core::mem::size_of::<JpegCompression>(), 140);
        assert_eq!(core::mem::size_of::<SlicedVbiCap>(), 116);
        assert_eq!(core::mem::size_of::<EncIndex>(), 2072);
        assert_eq!(core::mem::size_of::<EncoderCmd>(), 40);
        assert_eq!(core::mem::size_of::<DecoderCmd>(), 72);
        assert_eq!(core::mem::size_of::<DbgMatch>(), 36);
        assert_eq!(core::mem::size_of::<DbgRegister>(), 56);
        assert_eq!(core::mem::size_of::<DbgChipInfo>(), 200);
        assert_eq!(core::mem::size_of::<BtTimings>(), 124);
        assert_eq!(core::mem::size_of::<DvTimings>(), 132);
        assert_eq!(core::mem::size_of::<EnumDvTimings>(), 148);
        assert_eq!(core::mem::size_of::<BtTimingsCap>(), 104);
        assert_eq!(core::mem::size_of::<DvTimingsCap>(), 144);
        assert_eq!(core::mem::size_of::<Edid>(), 40);
    }
}
