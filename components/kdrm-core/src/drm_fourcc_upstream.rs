// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux DRM FourCC layouts and legacy depth conversion (Linux 7.2.3).
//! The supported targets use little-endian host formats.

use crate::{
    drm_device_types::DrmDevice,
    drm_fourcc_types::{DrmFormatInfo, block, layout, pixel},
    uapi_drm_consts::*,
};

// Host-endian aliases (drm_fourcc.h). On little-endian hosts these are the
// plain formats.
pub const DRM_FORMAT_HOST_XRGB1555: u32 = DRM_FORMAT_XRGB1555;
pub const DRM_FORMAT_HOST_RGB565: u32 = DRM_FORMAT_RGB565;
pub const DRM_FORMAT_HOST_XRGB8888: u32 = DRM_FORMAT_XRGB8888;
pub const DRM_FORMAT_HOST_ARGB8888: u32 = DRM_FORMAT_ARGB8888;

// FourCC, legacy depth, chroma subsampling, storage blocks per plane.
// The ABI recognizes more layouts than any individual scanout engine.
static FORMATS: &[DrmFormatInfo] = &[
    layout(DRM_FORMAT_C1, 1, (1, 1), &[block(1, 8, 1)]),
    layout(DRM_FORMAT_C2, 2, (1, 1), &[block(1, 4, 1)]),
    layout(DRM_FORMAT_C4, 4, (1, 1), &[block(1, 2, 1)]),
    layout(DRM_FORMAT_C8, 8, (1, 1), &[pixel(1)]),
    layout(DRM_FORMAT_D1, 1, (1, 1), &[block(1, 8, 1)]),
    layout(DRM_FORMAT_D2, 2, (1, 1), &[block(1, 4, 1)]),
    layout(DRM_FORMAT_D4, 4, (1, 1), &[block(1, 2, 1)]),
    layout(DRM_FORMAT_D8, 8, (1, 1), &[pixel(1)]),
    layout(DRM_FORMAT_R1, 1, (1, 1), &[block(1, 8, 1)]),
    layout(DRM_FORMAT_R2, 2, (1, 1), &[block(1, 4, 1)]),
    layout(DRM_FORMAT_R4, 4, (1, 1), &[block(1, 2, 1)]),
    layout(DRM_FORMAT_R8, 8, (1, 1), &[pixel(1)]),
    layout(DRM_FORMAT_R10, 10, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_R12, 12, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGB332, 8, (1, 1), &[pixel(1)]),
    layout(DRM_FORMAT_BGR233, 8, (1, 1), &[pixel(1)]),
    layout(DRM_FORMAT_XRGB4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_XBGR4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGBX4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_BGRX4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_ARGB4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_ABGR4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGBA4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_BGRA4444, 0, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_XRGB1555, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_XBGR1555, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGBX5551, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_BGRX5551, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_ARGB1555, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_ABGR1555, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGBA5551, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_BGRA5551, 15, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGB565, 16, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_BGR565, 16, (1, 1), &[pixel(2)]),
    layout(DRM_FORMAT_RGB888, 24, (1, 1), &[pixel(3)]),
    layout(DRM_FORMAT_BGR888, 24, (1, 1), &[pixel(3)]),
    layout(DRM_FORMAT_XRGB8888, 24, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_XBGR8888, 24, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_RGBX8888, 24, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_BGRX8888, 24, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_RGB565_A8, 24, (1, 1), &[pixel(2), pixel(1)]),
    layout(DRM_FORMAT_BGR565_A8, 24, (1, 1), &[pixel(2), pixel(1)]),
    layout(DRM_FORMAT_XRGB2101010, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_XBGR2101010, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_RGBX1010102, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_BGRX1010102, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_ARGB2101010, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_ABGR2101010, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_RGBA1010102, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_BGRA1010102, 30, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_RGB161616, 0, (1, 1), &[pixel(6)]),
    layout(DRM_FORMAT_BGR161616, 0, (1, 1), &[pixel(6)]),
    layout(DRM_FORMAT_ARGB8888, 32, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_ABGR8888, 32, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_RGBA8888, 32, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_BGRA8888, 32, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_XRGB16161616F, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_XBGR16161616F, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_ARGB16161616F, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_ABGR16161616F, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_AXBXGXRX106106106106, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_XRGB16161616, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_XBGR16161616, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_ARGB16161616, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_ABGR16161616, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_RGB888_A8, 32, (1, 1), &[pixel(3), pixel(1)]),
    layout(DRM_FORMAT_BGR888_A8, 32, (1, 1), &[pixel(3), pixel(1)]),
    layout(DRM_FORMAT_XRGB8888_A8, 32, (1, 1), &[pixel(4), pixel(1)]),
    layout(DRM_FORMAT_XBGR8888_A8, 32, (1, 1), &[pixel(4), pixel(1)]),
    layout(DRM_FORMAT_RGBX8888_A8, 32, (1, 1), &[pixel(4), pixel(1)]),
    layout(DRM_FORMAT_BGRX8888_A8, 32, (1, 1), &[pixel(4), pixel(1)]),
    layout(
        DRM_FORMAT_YUV410,
        0,
        (4, 4),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YVU410,
        0,
        (4, 4),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YUV411,
        0,
        (4, 1),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YVU411,
        0,
        (4, 1),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YUV420,
        0,
        (2, 2),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YVU420,
        0,
        (2, 2),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YUV422,
        0,
        (2, 1),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YVU422,
        0,
        (2, 1),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YUV444,
        0,
        (1, 1),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(
        DRM_FORMAT_YVU444,
        0,
        (1, 1),
        &[pixel(1), pixel(1), pixel(1)],
    ),
    layout(DRM_FORMAT_Y8, 8, (1, 1), &[pixel(1)]),
    layout(DRM_FORMAT_NV12, 0, (2, 2), &[pixel(1), pixel(2)]),
    layout(DRM_FORMAT_NV21, 0, (2, 2), &[pixel(1), pixel(2)]),
    layout(DRM_FORMAT_NV16, 0, (2, 1), &[pixel(1), pixel(2)]),
    layout(DRM_FORMAT_NV61, 0, (2, 1), &[pixel(1), pixel(2)]),
    layout(DRM_FORMAT_NV24, 0, (1, 1), &[pixel(1), pixel(2)]),
    layout(DRM_FORMAT_NV42, 0, (1, 1), &[pixel(1), pixel(2)]),
    layout(DRM_FORMAT_YUYV, 0, (2, 1), &[pixel(2)]),
    layout(DRM_FORMAT_YVYU, 0, (2, 1), &[pixel(2)]),
    layout(DRM_FORMAT_UYVY, 0, (2, 1), &[pixel(2)]),
    layout(DRM_FORMAT_VYUY, 0, (2, 1), &[pixel(2)]),
    layout(DRM_FORMAT_XYUV8888, 0, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_VUY888, 0, (1, 1), &[pixel(3)]),
    layout(DRM_FORMAT_XVUY2101010, 0, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_AYUV, 0, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_Y210, 0, (2, 1), &[pixel(4)]),
    layout(DRM_FORMAT_Y212, 0, (2, 1), &[pixel(4)]),
    layout(DRM_FORMAT_Y216, 0, (2, 1), &[pixel(4)]),
    layout(DRM_FORMAT_Y410, 0, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_Y412, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_Y416, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_XVYU2101010, 0, (1, 1), &[pixel(4)]),
    layout(DRM_FORMAT_XVYU12_16161616, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_XVYU16161616, 0, (1, 1), &[pixel(8)]),
    layout(DRM_FORMAT_Y0L0, 0, (2, 2), &[block(8, 2, 2)]),
    layout(DRM_FORMAT_X0L0, 0, (2, 2), &[block(8, 2, 2)]),
    layout(DRM_FORMAT_Y0L2, 0, (2, 2), &[block(8, 2, 2)]),
    layout(DRM_FORMAT_X0L2, 0, (2, 2), &[block(8, 2, 2)]),
    layout(DRM_FORMAT_P010, 0, (2, 2), &[pixel(2), pixel(4)]),
    layout(DRM_FORMAT_P012, 0, (2, 2), &[pixel(2), pixel(4)]),
    layout(DRM_FORMAT_P016, 0, (2, 2), &[pixel(2), pixel(4)]),
    layout(DRM_FORMAT_P210, 0, (2, 1), &[pixel(2), pixel(4)]),
    layout(DRM_FORMAT_VUY101010, 0, (1, 1), &[pixel(0)]),
    layout(DRM_FORMAT_YUV420_8BIT, 0, (2, 2), &[pixel(0)]),
    layout(DRM_FORMAT_YUV420_10BIT, 0, (2, 2), &[pixel(0)]),
    layout(
        DRM_FORMAT_NV15,
        0,
        (2, 2),
        &[block(5, 4, 1), block(5, 2, 1)],
    ),
    layout(
        DRM_FORMAT_NV20,
        0,
        (2, 1),
        &[block(5, 4, 1), block(5, 2, 1)],
    ),
    layout(
        DRM_FORMAT_NV30,
        0,
        (1, 1),
        &[block(5, 4, 1), block(5, 2, 1)],
    ),
    layout(DRM_FORMAT_Q410, 0, (1, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_Q401, 0, (1, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(
        DRM_FORMAT_P030,
        0,
        (2, 2),
        &[block(4, 3, 1), block(8, 3, 1)],
    ),
    layout(
        DRM_FORMAT_P230,
        0,
        (2, 1),
        &[block(4, 3, 1), block(8, 3, 1)],
    ),
    layout(DRM_FORMAT_S010, 0, (2, 2), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S210, 0, (2, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S410, 0, (1, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S012, 0, (2, 2), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S212, 0, (2, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S412, 0, (1, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S016, 0, (2, 2), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S216, 0, (2, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_S416, 0, (1, 1), &[pixel(2), pixel(2), pixel(2)]),
    layout(DRM_FORMAT_XYYY2101010, 0, (1, 1), &[block(4, 3, 1)]),
    layout(
        DRM_FORMAT_T430,
        0,
        (1, 1),
        &[block(4, 3, 1), block(4, 3, 1), block(4, 3, 1)],
    ),
];

pub fn drm_format_info(format: u32) -> Option<&'static DrmFormatInfo> {
    FORMATS.iter().find(|info| info.format == format)
}

// upstream: drm_fourcc.c drm_mode_legacy_fb_format()
#[unsafe(no_mangle)]
pub extern "C" fn drm_mode_legacy_fb_format(bpp: u32, depth: u32) -> u32 {
    let mut fmt = DRM_FORMAT_INVALID;
    match bpp {
        1 => {
            if depth == 1 {
                fmt = DRM_FORMAT_C1;
            }
        }
        2 => {
            if depth == 2 {
                fmt = DRM_FORMAT_C2;
            }
        }
        4 => {
            if depth == 4 {
                fmt = DRM_FORMAT_C4;
            }
        }
        8 => {
            if depth == 8 {
                fmt = DRM_FORMAT_C8;
            }
        }
        16 => match depth {
            15 => fmt = DRM_FORMAT_XRGB1555,
            16 => fmt = DRM_FORMAT_RGB565,
            _ => {}
        },
        24 => {
            if depth == 24 {
                fmt = DRM_FORMAT_RGB888;
            }
        }
        32 => match depth {
            24 => fmt = DRM_FORMAT_XRGB8888,
            30 => fmt = DRM_FORMAT_XRGB2101010,
            32 => fmt = DRM_FORMAT_ARGB8888,
            _ => {}
        },
        _ => {}
    }
    fmt
}

// upstream: drm_fourcc.c drm_driver_legacy_fb_format()
#[unsafe(no_mangle)]
/// Returns the legacy framebuffer format for a given bpp and depth, taking driver quirks into account.
///
/// # Safety
/// - `dev` must be non-null, properly aligned, and point to an initialized `DrmDevice`.
/// - `(*dev).mode_config` must be initialized; its quirk flags (`quirk_addfb_prefer_host_byte_order`
///   and `quirk_addfb_prefer_xbgr_30bpp`) must be valid for concurrent immutable reads for the
///   duration of this call.
pub unsafe extern "C" fn drm_driver_legacy_fb_format(
    dev: *mut DrmDevice,
    bpp: u32,
    depth: u32,
) -> u32 {
    let mut fmt = drm_mode_legacy_fb_format(bpp, depth);
    // SAFETY: `dev` is guaranteed non-null, aligned, and live per caller preconditions; borrows
    // `(*dev).mode_config` immutably to read driver byte-order and format quirk flags.
    let mc = unsafe { &(*dev).mode_config };

    if mc.quirk_addfb_prefer_host_byte_order {
        if fmt == DRM_FORMAT_XRGB8888 {
            fmt = DRM_FORMAT_HOST_XRGB8888;
        }
        if fmt == DRM_FORMAT_ARGB8888 {
            fmt = DRM_FORMAT_HOST_ARGB8888;
        }
        if fmt == DRM_FORMAT_RGB565 {
            fmt = DRM_FORMAT_HOST_RGB565;
        }
        if fmt == DRM_FORMAT_XRGB1555 {
            fmt = DRM_FORMAT_HOST_XRGB1555;
        }
    }

    if mc.quirk_addfb_prefer_xbgr_30bpp && fmt == DRM_FORMAT_XRGB2101010 {
        fmt = DRM_FORMAT_XBGR2101010;
    }

    fmt
}

// upstream: drm_fourcc.c drm_driver_color_mode_format()
#[unsafe(no_mangle)]
/// Converts a legacy color depth mode into a standard DRM fourcc format.
///
/// # Safety
/// - `dev` must be non-null, properly aligned, and point to an initialized `DrmDevice` with
///   a valid `mode_config` structure, satisfying all invariants required by [`drm_driver_legacy_fb_format`].
pub unsafe extern "C" fn drm_driver_color_mode_format(dev: *mut DrmDevice, color_mode: u32) -> u32 {
    match color_mode {
        // SAFETY: forwards the valid `dev` pointer to `drm_driver_legacy_fb_format` with fixed 16 bpp and 15 depth for 15-bit RGB555 mode.
        15 => unsafe { drm_driver_legacy_fb_format(dev, 16, 15) },
        // SAFETY: forwards the valid `dev` pointer to `drm_driver_legacy_fb_format` with fixed 32 bpp and 24 depth for 32-bit XRGB8888 mode.
        32 => unsafe { drm_driver_legacy_fb_format(dev, 32, 24) },
        // SAFETY: forwards the valid `dev` pointer to `drm_driver_legacy_fb_format` using `color_mode` as both bpp and depth.
        _ => unsafe { drm_driver_legacy_fb_format(dev, color_mode, color_mode) },
    }
}

// upstream: drm_fourcc.c __drm_format_info()
