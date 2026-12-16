// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_color_mgmt.h`

/// YCbCr color encoding standard selected by a plane property.
pub type DrmColorEncoding = u32;
/// ITU-R BT.601 YCbCr encoding.
pub const DRM_COLOR_YCBCR_BT601: DrmColorEncoding = 0;
/// ITU-R BT.709 YCbCr encoding.
pub const DRM_COLOR_YCBCR_BT709: DrmColorEncoding = 1;
/// ITU-R BT.2020 YCbCr encoding.
pub const DRM_COLOR_YCBCR_BT2020: DrmColorEncoding = 2;
/// Exclusive upper bound for `DrmColorEncoding` values.
pub const DRM_COLOR_ENCODING_MAX: DrmColorEncoding = 3;

/// Quantization range used for YCbCr samples.
pub type DrmColorRange = u32;
/// Studio/limited-range YCbCr encoding.
pub const DRM_COLOR_YCBCR_LIMITED_RANGE: DrmColorRange = 0;
/// Full-range YCbCr encoding.
pub const DRM_COLOR_YCBCR_FULL_RANGE: DrmColorRange = 1;
/// Exclusive upper bound for `DrmColorRange` values.
pub const DRM_COLOR_RANGE_MAX: DrmColorRange = 2;
