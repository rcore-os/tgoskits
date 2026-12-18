//! 格式协商类型。
//!
//! 涵盖 `v4l2_fmtdesc`、`v4l2_frmsizeenum`、`v4l2_frmivalenum`、
//! `v4l2_format` / `v4l2_pix_format` 以及全部像素格式 fourcc 常量。

use bitflags::bitflags;

use crate::interface::{
    BufType, Field, Fract, Rect,
    colorspace::{Colorspace, Quantization, XferFunc, YcbcrEncoding},
};

// ========================================================================
// 像素格式（v4l2_pix_format）
// ========================================================================

/// Single-planar image format description (`v4l2_pix_format`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PixFormat {
    /// Image width, in pixels.
    pub width: u32, // [inout] 图像宽度（像素）
    /// Image height, in lines.
    pub height: u32, // [inout] 图像高度（像素）
    /// FourCC pixel-format code, such as `PIX_FMT_YUYV`.
    pub pixelformat: u32, // [inout] FourCC 像素格式代码
    /// Field/interlace layout requested or returned by the driver.
    pub field: Field, // [inout] 场顺序
    /// Row stride in bytes; zero asks the driver to select a stride.
    pub bytesperline: u32, // [inout] 每行字节数（0 表示由驱动决定）
    /// Maximum buffer size required for one image, in bytes.
    pub sizeimage: u32, // [out] 帧大小（字节）
    /// Color space of the pixel data.
    pub colorspace: Colorspace, // [inout] 图像的色彩空间
    /// Format-private data whose interpretation depends on `pixelformat`.
    pub priv_data: u32, // [out] 私有数据，取决于像素格式
    /// Pixel-format flags, using `V4L2_PIX_FMT_FLAG_*` bits.
    pub flags: u32, // [out] 格式标志（V4L2_PIX_FMT_FLAG_*）
    /// ycbcr_enc / hsv_enc 联合体 — 与 C 的 `union { __u32 ycbcr_enc; __u32 hsv_enc; }` 对应
    pub ycbcr_enc: u32, // [inout] Y'CbCr / HSV 编码
    /// Quantization range applied to the pixel data.
    pub quantization: Quantization, // [inout] 量化范围
    /// Electro-optical transfer function applied to the pixel data.
    pub xfer_func: XferFunc, // [inout] 传输函数
}

impl Default for PixFormat {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            pixelformat: 0,
            field: Field::ANY,
            bytesperline: 0,
            sizeimage: 0,
            colorspace: Colorspace::DEFAULT,
            priv_data: 0,
            flags: 0,
            ycbcr_enc: YcbcrEncoding::Default as u32,
            quantization: Quantization::DEFAULT,
            xfer_func: XferFunc::DEFAULT,
        }
    }
}

// ========================================================================
// 像素格式常量（fourcc）
// ========================================================================

macro_rules! fourcc {
    ($a:expr, $b:expr, $c:expr, $d:expr) => {
        u32::from_le_bytes([$a, $b, $c, $d])
    };
}

// RGB 格式
/// 8-bit packed RGB with 3-3-2 channel widths.
pub const PIX_FMT_RGB332: u32 = fourcc!(b'R', b'G', b'B', b'1');
/// 16-bit packed RGB with 4 bits each for R, G, and B.
pub const PIX_FMT_RGB444: u32 = fourcc!(b'R', b'4', b'4', b'4');
/// 16-bit packed ARGB with 4 bits per channel.
pub const PIX_FMT_ARGB444: u32 = fourcc!(b'A', b'R', b'1', b'2');
/// 16-bit packed XRGB with 4 bits per color channel.
pub const PIX_FMT_XRGB444: u32 = fourcc!(b'X', b'R', b'1', b'2');
/// 16-bit packed RGB with 5 bits each for R, G, and B.
pub const PIX_FMT_RGB555: u32 = fourcc!(b'R', b'G', b'B', b'O');
/// 16-bit packed ARGB with 1-5-5-5 channel widths.
pub const PIX_FMT_ARGB555: u32 = fourcc!(b'A', b'R', b'1', b'5');
/// 16-bit packed XRGB with 5-5-5 color channels.
pub const PIX_FMT_XRGB555: u32 = fourcc!(b'X', b'R', b'1', b'5');
/// 16-bit packed RGB with 5-6-5 channel widths.
pub const PIX_FMT_RGB565: u32 = fourcc!(b'R', b'G', b'B', b'P');
/// 16-bit big-endian RGB with 5-5-5 channel widths.
pub const PIX_FMT_RGB555X: u32 = fourcc!(b'R', b'G', b'B', b'Q');
/// 16-bit big-endian ARGB with 5-5-5 color channels.
pub const PIX_FMT_ARGB555X: u32 = fourcc!(b'A', b'R', b'1', b'5') | (1 << 31);
/// 16-bit big-endian XRGB with 5-5-5 color channels.
pub const PIX_FMT_XRGB555X: u32 = fourcc!(b'X', b'R', b'1', b'5') | (1 << 31);
/// 16-bit big-endian RGB with 5-6-5 channel widths.
pub const PIX_FMT_RGB565X: u32 = fourcc!(b'R', b'G', b'B', b'R');
/// Packed 18-bit BGR with 6 bits per component.
pub const PIX_FMT_BGR666: u32 = fourcc!(b'B', b'G', b'R', b'H');
/// 24-bit packed BGR with 8 bits per component.
pub const PIX_FMT_BGR24: u32 = fourcc!(b'B', b'G', b'R', b'3');
/// 24-bit packed RGB with 8 bits per component.
pub const PIX_FMT_RGB24: u32 = fourcc!(b'R', b'G', b'B', b'3');
/// 32-bit packed BGR format with 8 bits per component.
pub const PIX_FMT_BGR32: u32 = fourcc!(b'B', b'G', b'R', b'4');
/// 32-bit packed BGRA format with 8 bits per component.
pub const PIX_FMT_ABGR32: u32 = fourcc!(b'A', b'R', b'2', b'4');
/// 32-bit packed BGRX format with 8 bits per component.
pub const PIX_FMT_XBGR32: u32 = fourcc!(b'X', b'R', b'2', b'4');
/// 32-bit packed RGB format with 8 bits per component.
pub const PIX_FMT_RGB32: u32 = fourcc!(b'R', b'G', b'B', b'4');
/// 32-bit packed ARGB with 8 bits per channel.
pub const PIX_FMT_ARGB32: u32 = fourcc!(b'B', b'A', b'2', b'4');
/// 32-bit packed XRGB with 8 bits per channel.
pub const PIX_FMT_XRGB32: u32 = fourcc!(b'B', b'X', b'2', b'4');

// YUV 打包格式
/// 8-bit linear greyscale, one luminance byte per pixel.
pub const PIX_FMT_GREY: u32 = fourcc!(b'G', b'R', b'E', b'Y');
/// Packed 4-bit greyscale samples.
pub const PIX_FMT_Y4: u32 = fourcc!(b'Y', b'0', b'4', b' ');
/// Packed 6-bit greyscale samples.
pub const PIX_FMT_Y6: u32 = fourcc!(b'Y', b'0', b'6', b' ');
/// 10-bit greyscale samples.
pub const PIX_FMT_Y10: u32 = fourcc!(b'Y', b'1', b'0', b' ');
/// 12-bit greyscale samples.
pub const PIX_FMT_Y12: u32 = fourcc!(b'Y', b'1', b'2', b' ');
/// 16-bit greyscale samples.
pub const PIX_FMT_Y16: u32 = fourcc!(b'Y', b'1', b'6', b' ');
/// 16-bit big-endian greyscale samples.
pub const PIX_FMT_Y16_BE: u32 = u32::from_le_bytes(*b"Y16 ") | (1u32 << 31);
/// Bit-packed 10-bit greyscale samples.
pub const PIX_FMT_Y10BPACK: u32 = fourcc!(b'Y', b'1', b'0', b'B');
/// 10-bit greyscale in MIPI RAW10 packed layout.
pub const PIX_FMT_Y10P: u32 = fourcc!(b'Y', b'1', b'0', b'P');
/// Intel IPU3 packed 10-bit greyscale format.
pub const PIX_FMT_IPU3_Y10: u32 = fourcc!(b'i', b'p', b'3', b'y');
/// 8-bit palettized image with a separate palette.
pub const PIX_FMT_PAL8: u32 = fourcc!(b'P', b'A', b'L', b'8');
/// 8-bit chrominance-only UV 4:4:4 data.
pub const PIX_FMT_UV8: u32 = fourcc!(b'U', b'V', b'8', b' ');
/// 16-bit packed YUYV 4:2:2.
pub const PIX_FMT_YUYV: u32 = fourcc!(b'Y', b'U', b'Y', b'V');
/// 16-bit packed YYUV 4:2:2.
pub const PIX_FMT_YYUV: u32 = fourcc!(b'Y', b'Y', b'U', b'V');
/// 16-bit packed YVYU 4:2:2.
pub const PIX_FMT_YVYU: u32 = fourcc!(b'Y', b'V', b'Y', b'U');
/// 16-bit packed UYVY 4:2:2.
pub const PIX_FMT_UYVY: u32 = fourcc!(b'U', b'Y', b'V', b'Y');
/// 16-bit packed VYUY 4:2:2.
pub const PIX_FMT_VYUY: u32 = fourcc!(b'V', b'Y', b'U', b'Y');
/// 12-bit packed YUV 4:1:1.
pub const PIX_FMT_Y41P: u32 = fourcc!(b'Y', b'4', b'1', b'P');
/// 16-bit packed YUV 4:4:4 with 4 bits per component.
pub const PIX_FMT_YUV444: u32 = fourcc!(b'Y', b'4', b'4', b'4');
/// 16-bit packed YUV with 5-5-5 component widths.
pub const PIX_FMT_YUV555: u32 = fourcc!(b'Y', b'U', b'V', b'O');
/// 16-bit packed YUV with 5-6-5 component widths.
pub const PIX_FMT_YUV565: u32 = fourcc!(b'Y', b'U', b'V', b'P');
/// 32-bit packed YUV with 8 bits per component.
pub const PIX_FMT_YUV32: u32 = fourcc!(b'Y', b'U', b'V', b'4');
/// 32-bit packed AYUV with 8 bits per channel.
pub const PIX_FMT_AYUV32: u32 = fourcc!(b'A', b'Y', b'U', b'V');
/// 32-bit packed XYUV with 8 bits per channel.
pub const PIX_FMT_XYUV32: u32 = fourcc!(b'X', b'Y', b'U', b'V');
/// 32-bit packed VUYA with 8 bits per channel.
pub const PIX_FMT_VUYA32: u32 = fourcc!(b'V', b'U', b'Y', b'A');
/// 32-bit packed VUYX with 8 bits per channel.
pub const PIX_FMT_VUYX32: u32 = fourcc!(b'V', b'U', b'Y', b'X');
/// 9-bit planar YUV 4:1:0.
pub const PIX_FMT_YUV410: u32 = fourcc!(b'Y', b'U', b'V', b'9');
/// 9-bit planar YVU 4:1:0.
pub const PIX_FMT_YVU410: u32 = fourcc!(b'Y', b'V', b'U', b'9');
/// 12-bit planar YUV 4:1:1.
pub const PIX_FMT_YUV411P: u32 = fourcc!(b'4', b'1', b'1', b'P');
/// 12-bit planar YUV 4:2:0.
pub const PIX_FMT_YUV420: u32 = fourcc!(b'Y', b'U', b'1', b'2');
/// 12-bit planar YVU 4:2:0.
pub const PIX_FMT_YVU420: u32 = fourcc!(b'Y', b'V', b'1', b'2');
/// 16-bit planar YUV 4:2:2.
pub const PIX_FMT_YUV422P: u32 = fourcc!(b'4', b'2', b'2', b'P');
/// Two-plane Y/CbCr 4:2:0 with interleaved chroma.
pub const PIX_FMT_NV12: u32 = fourcc!(b'N', b'V', b'1', b'2');
/// Two-plane Y/CrCb 4:2:0 with interleaved chroma.
pub const PIX_FMT_NV21: u32 = fourcc!(b'N', b'V', b'2', b'1');
/// Two-plane Y/CbCr 4:2:2 with interleaved chroma.
pub const PIX_FMT_NV16: u32 = fourcc!(b'N', b'V', b'1', b'6');
/// Two-plane Y/CrCb 4:2:2 with interleaved chroma.
pub const PIX_FMT_NV61: u32 = fourcc!(b'N', b'V', b'6', b'1');
/// Two-plane Y/CbCr 4:4:4 with interleaved chroma.
pub const PIX_FMT_NV24: u32 = fourcc!(b'N', b'V', b'2', b'4');
/// Two-plane Y/CrCb 4:4:4 with interleaved chroma.
pub const PIX_FMT_NV42: u32 = fourcc!(b'N', b'V', b'4', b'2');

// MJPEG 压缩
/// Motion-JPEG compressed frames.
pub const PIX_FMT_MJPEG: u32 = fourcc!(b'M', b'J', b'P', b'G');
/// JFIF JPEG compressed frames.
pub const PIX_FMT_JPEG: u32 = fourcc!(b'J', b'P', b'E', b'G');
/// H.264 elementary stream including start codes.
pub const PIX_FMT_H264: u32 = fourcc!(b'H', b'2', b'6', b'4');

// Bayer 拜耳
/// 8-bit Bayer pattern with rows BGGR and GRGR.
pub const PIX_FMT_SBGGR8: u32 = fourcc!(b'B', b'A', b'8', b'1');
/// 8-bit Bayer pattern with rows GBRG and RGRG.
pub const PIX_FMT_SGBRG8: u32 = fourcc!(b'G', b'B', b'R', b'G');
/// 8-bit Bayer pattern with rows GRBG and BGBG.
pub const PIX_FMT_SGRBG8: u32 = fourcc!(b'G', b'R', b'B', b'G');
/// 8-bit Bayer pattern with rows RGGB and GBGB.
pub const PIX_FMT_SRGGB8: u32 = fourcc!(b'R', b'G', b'G', b'B');

// ========================================================================
// 格式描述（v4l2_fmtdesc）
// ========================================================================

bitflags! {
    /// Properties advertised for a pixel format by `VIDIOC_ENUM_FMT`.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FmtFlag: u32 {
        /// Pixel data is compressed.
        const COMPRESSED = 1 << 0;
        /// The driver emulates this pixel format in software.
        const EMULATED = 1 << 1;
        /// Compressed frames form a single continuous bytestream.
        const CONTINUOUS_BUF = 1 << 2;
        /// The format permits resolution changes while streaming.
        const DYN_RESOLUTION = 1 << 3;
        /// Frame rates can be enumerated for this format.
        const ENUM_FRMRATES = 1 << 4;
    }
}

/// Pixel format description returned by `VIDIOC_ENUM_FMT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Fmtdesc {
    /// Zero-based format index being queried.
    pub index: u32, // [in] 格式索引
    /// Buffer type whose supported formats are enumerated.
    pub ty: BufType, // [in] 缓冲区类型
    /// Properties and capabilities of the pixel format.
    pub flags: FmtFlag, // [out] 格式标志
    /// Null-terminated human-readable format description.
    pub description: [u8; 32], // [out] 格式描述
    /// FourCC pixel-format code.
    pub pixelformat: u32, // [out] 像素格式（fourcc）
    /// Media-bus code for raw sensor formats, or zero when not applicable.
    pub mbus_code: u32, // [out] 媒体总线代码（用于原始格式）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 3],
}

// ========================================================================
// 帧大小枚举（v4l2_frmsizeenum）
// ========================================================================

/// One discrete frame size supported for a pixel format.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FrmsizeDiscrete {
    /// Frame width, in pixels.
    pub width: u32,
    /// Frame height, in lines.
    pub height: u32,
}

/// Stepped range of supported frame sizes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FrmsizeStepwise {
    /// Minimum supported width, in pixels.
    pub min_width: u32,
    /// Maximum supported width, in pixels.
    pub max_width: u32,
    /// Width increment between supported sizes, in pixels.
    pub step_width: u32,
    /// Minimum supported height, in lines.
    pub min_height: u32,
    /// Maximum supported height, in lines.
    pub max_height: u32,
    /// Height increment between supported sizes, in lines.
    pub step_height: u32,
}

/// Frame-size payload selected by [`FrameSizeType`].
#[repr(C)]
#[derive(Clone, Copy)]
pub union FrmsizeUnion {
    /// Single discrete frame size.
    pub discrete: FrmsizeDiscrete,
    /// Stepped range of frame sizes.
    pub stepwise: FrmsizeStepwise,
}

/// Frame-size enumeration request and result (`v4l2_frmsizeenum`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FrameSizeEnum {
    /// Zero-based frame-size index being queried.
    pub index: u32, // [in] 帧大小索引
    /// FourCC pixel format whose frame sizes are enumerated.
    pub pixel_format: u32, // [in] 像素格式（fourcc）
    /// Layout of the `size` union.
    pub ty: FrameSizeType, // [out] 帧大小类型
    /// Supported frame size or range.
    pub size: FrmsizeUnion, // [out] 帧大小（离散或步进）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
}

/// 帧大小枚举类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSizeType(
    /// Raw `V4L2_FRMSIZE_TYPE_*` frame-size-type value.
    pub u32,
);

impl FrameSizeType {
    /// The format supports a finite list of discrete sizes.
    pub const DISCRETE: Self = Self(1);
    /// The format supports a continuous range of sizes.
    pub const CONTINUOUS: Self = Self(2);
    /// The format supports sizes at fixed steps within a range.
    pub const STEPWISE: Self = Self(3);
}

impl FrameSizeType {
    /// Converts a raw frame-size-type value, returning `None` if unknown.
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::DISCRETE,
            2 => Self::CONTINUOUS,
            3 => Self::STEPWISE,
            _ => return None,
        })
    }
}

// ========================================================================
// 帧间隔枚举（v4l2_frmivalenum）
// ========================================================================

/// Stepped range of supported frame intervals.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FrmivalStepwise {
    /// Minimum frame interval, in seconds per frame.
    pub min: Fract,
    /// Maximum frame interval, in seconds per frame.
    pub max: Fract,
    /// Increment between supported frame intervals.
    pub step: Fract,
}

/// Frame-interval payload selected by [`FrameIntervalType`].
#[repr(C)]
#[derive(Clone, Copy)]
pub union FrmivalUnion {
    /// One discrete frame interval.
    pub discrete: Fract,
    /// Stepped range of frame intervals.
    pub stepwise: FrmivalStepwise,
}

/// Frame-interval enumeration request and result (`v4l2_frmivalenum`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FrameIntervalEnum {
    /// Zero-based frame-interval index being queried.
    pub index: u32, // [in] 帧间隔索引
    /// FourCC pixel format for the queried image.
    pub pixel_format: u32, // [in] 像素格式（fourcc）
    /// Image width, in pixels.
    pub width: u32, // [in] 帧宽度
    /// Image height, in lines.
    pub height: u32, // [in] 帧高度
    /// Layout of the `interval` union.
    pub ty: FrameIntervalType, // [out] 帧间隔类型
    /// Supported frame interval or range.
    pub interval: FrmivalUnion, // [out] 帧间隔（离散或步进）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
}

/// 帧间隔枚举类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameIntervalType(
    /// Raw `V4L2_FRMIVAL_TYPE_*` frame-interval-type value.
    pub u32,
);

impl FrameIntervalType {
    /// The format supports a finite list of discrete frame intervals.
    pub const DISCRETE: Self = Self(1);
    /// The format supports a continuous range of frame intervals.
    pub const CONTINUOUS: Self = Self(2);
    /// The format supports frame intervals at fixed steps within a range.
    pub const STEPWISE: Self = Self(3);
}

impl FrameIntervalType {
    /// Converts a raw frame-interval-type value, returning `None` if unknown.
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::DISCRETE,
            2 => Self::CONTINUOUS,
            3 => Self::STEPWISE,
            _ => return None,
        })
    }
}

// ========================================================================
// 叠加窗口（v4l2_window）
// ========================================================================

/// Capture or output window used by overlay video modes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Window {
    /// Position and size of the overlay window.
    pub w: Rect, // [inout] 窗口矩形
    /// Field/interlace layout of the overlay image.
    pub field: Field, // [inout] 场顺序
    /// Chroma-key color used when keying is enabled.
    pub chromakey: u32, // [inout] 色键（chroma key）颜色
    /// __user *clips（裁剪矩形数组的用户态指针）
    pub clips: usize, // [in] 指向 clip 数组的用户态指针
    /// Number of clipping rectangles referenced by `clips`.
    pub clipcount: u32, // [inout] clip 数量
    /// __user *bitmap（位图用户态指针）
    pub bitmap: usize, // [in] 指向位图（bitmap）的用户态指针
    /// Global alpha value, where 0 is transparent and 255 is opaque.
    pub global_alpha: u8, // [inout] 全局 alpha 值
}

// ========================================================================
// 格式联合体（v4l2_format）
// ========================================================================

/// Multi-planar image format description (`v4l2_pix_format_mplane`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PixFormatMplane {
    /// Image width, in pixels.
    pub width: u32, // [inout] 图像宽度（像素）
    /// Image height, in lines.
    pub height: u32, // [inout] 图像高度（像素）
    /// FourCC pixel-format code.
    pub pixelformat: u32, // [inout] FourCC 像素格式代码
    /// Raw `V4L2_FIELD_*` field-layout value.
    pub field: u32, // [inout] 场顺序
    /// Raw `V4L2_COLORSPACE_*` color-space value.
    pub colorspace: u32, // [inout] 图像的色彩空间
    /// Number of populated entries in `plane_fmt`.
    pub num_planes: u8, // [inout] plane 数量
    /// Pixel-format flags, using `V4L2_PIX_FMT_FLAG_*` bits.
    pub flags: u8, // [out] 格式标志（V4L2_PIX_FMT_FLAG_*）
    /// Raw `V4L2_YCBCR_ENC_*` Y'CbCr encoding value.
    pub ycbcr_enc: u8, // [inout] Y'CbCr 编码
    /// Raw `V4L2_HSV_ENC_*` HSV encoding value when HSV is selected.
    pub hsv_enc: u8, // [inout] HSV 编码
    /// Raw `V4L2_QUANTIZATION_*` quantization-range value.
    pub quantization: u8, // [inout] 量化范围
    /// Raw `V4L2_XFER_FUNC_*` transfer-function value.
    pub xfer_func: u8, // [inout] 传输函数
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u8; 7],
    /// Per-plane image layout for up to eight planes.
    pub plane_fmt: [PlanePixFormat; 8], // [inout] 每个 plane 的格式
}

/// Image layout for one plane of a multi-planar format.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PlanePixFormat {
    /// Plane size, in bytes.
    pub sizeimage: u32, // [inout] plane 大小（字节）
    /// Row stride within the plane, in bytes.
    pub bytesperline: u32, // [inout] 每行字节数
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u16; 6],
}

/// Software-defined-radio (SDR) format description.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SdrFormat {
    /// FourCC sample-format code.
    pub pixelformat: u32, // [inout] FourCC 像素格式代码
    /// Maximum sample buffer size, in bytes.
    pub buffersize: u32, // [out] 最大缓冲区大小（字节）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u8; 24],
}

/// Metadata buffer format description.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MetaFormat {
    /// FourCC metadata-format code.
    pub dataformat: u32, // [inout] FourCC 数据格式代码
    /// Maximum metadata buffer size, in bytes.
    pub buffersize: u32, // [out] 最大缓冲区大小（字节）
}

/// Format payload selected by [`Format::ty`].
#[repr(C)]
#[derive(Clone, Copy)]
pub union FormatUnion {
    /// Single-planar video image format.
    pub pix: PixFormat,
    /// Multi-planar video image format.
    pub pix_mp: PixFormatMplane,
    /// Overlay window format.
    pub win: Window,
    /// Software-defined-radio sample format.
    pub sdr: SdrFormat,
    /// Metadata buffer format.
    pub meta: MetaFormat,
    /// Raw payload storage preserving the ABI-sized union.
    pub raw_data: [u8; 200],
}

/// Type-tagged image or metadata format (`v4l2_format`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Format {
    /// Buffer type that determines the active member of `fmt`.
    pub ty: BufType, // [in] 缓冲区类型
    /// Type-specific format parameters.
    pub fmt: FormatUnion, // [inout] 格式数据
}
