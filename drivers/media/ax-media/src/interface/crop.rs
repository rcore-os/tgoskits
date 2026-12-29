//! 裁剪（cropping）、合成（composing）与 Selection 结构。
//!
//! Cropcap、Crop、Selection。

use bitflags::bitflags;

use crate::interface::{Fract, Rect};

/// 裁剪能力。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Cropcap {
    /// Buffer type whose crop capabilities are queried.
    pub ty: u32, // [in] BufType 枚举
    /// Maximum crop rectangle supported by the device.
    pub bounds: Rect, // [out] 最大裁剪矩形
    /// Default crop rectangle selected after format configuration.
    pub defrect: Rect, // [out] 默认裁剪矩形
    /// Pixel aspect ratio of the cropped image.
    pub pixelaspect: Fract, // [out] 像素宽高比
}

/// 裁剪矩形。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Crop {
    /// Buffer type whose crop rectangle is read or updated.
    pub ty: u32, // [in] BufType 枚举
    /// Crop rectangle returned by `G_CROP` or supplied to `S_CROP`.
    pub c: Rect, // [inout] 裁剪矩形（G_CROP：输出，S_CROP：输入）
}

/// Selection 目标 — `V4L2_SEL_TGT_*`（见 uapi/linux/v4l2-common.h）。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionTarget(
    /// Raw `V4L2_SEL_TGT_*` selection-target value.
    pub u32,
);

impl SelectionTarget {
    /// Active crop rectangle.
    pub const CROP: Self = Self(0x0000);
    /// Default crop rectangle for the current format.
    pub const CROP_DEFAULT: Self = Self(0x0001);
    /// Maximum rectangle available for cropping.
    pub const CROP_BOUNDS: Self = Self(0x0002);
    /// Native sensor size before cropping or scaling.
    pub const NATIVE_SIZE: Self = Self(0x0003);
    /// Active composition rectangle applied to the captured or output image.
    pub const COMPOSE: Self = Self(0x0100);
    /// Default composition rectangle for the current format.
    pub const COMPOSE_DEFAULT: Self = Self(0x0101);
    /// Maximum rectangle available for composition.
    pub const COMPOSE_BOUNDS: Self = Self(0x0102);
    /// Composition rectangle including padding required to reach native size.
    pub const COMPOSE_PADDED: Self = Self(0x0103);
}

impl SelectionTarget {
    /// 尝试将原始 `u32` 转换为 [`SelectionTarget`]。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0x0000 => Self::CROP,
            0x0001 => Self::CROP_DEFAULT,
            0x0002 => Self::CROP_BOUNDS,
            0x0003 => Self::NATIVE_SIZE,
            0x0100 => Self::COMPOSE,
            0x0101 => Self::COMPOSE_DEFAULT,
            0x0102 => Self::COMPOSE_BOUNDS,
            0x0103 => Self::COMPOSE_PADDED,
            _ => return None,
        })
    }
}

bitflags! {
    /// Selection 约束标志 — `V4L2_SEL_FLAG_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SelectionFlags: u32 {
        /// Driver may enlarge the returned rectangle to a supported size.
        const GE = 1 << 0;
        /// Driver may shrink the returned rectangle to a supported size.
        const LE = 1 << 1;
        /// Driver must preserve the current configuration if the request cannot
        /// be applied exactly.
        const KEEP_CONFIG = 1 << 2;
    }
}

/// Selection 矩形（许多设备用它替代裁剪）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Selection {
    /// Buffer type whose selection rectangle is read or updated.
    pub ty: u32, // [in] BufType 枚举
    /// Selection target that identifies the rectangle being addressed.
    pub target: SelectionTarget, // [in] Selection 目标
    /// Constraints that control how the driver may round the rectangle.
    pub flags: SelectionFlags, // [in] Selection 约束标志
    /// Selection rectangle returned by `G_SELECTION` or supplied to
    /// `S_SELECTION`.
    pub r: Rect, // [inout] Selection 矩形
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 9],
}
