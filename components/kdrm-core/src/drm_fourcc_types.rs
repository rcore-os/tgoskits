// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_fourcc.h`

use core::mem::size_of;

#[repr(C)]
/// Per-plane format geometry shared by bytes-per-pixel and block descriptions.
pub union DrmFormatInfoAnon6 {
    /// Bytes per pixel for each of the up to four planes.
    pub cpp: [u8; 4],
    /// Characters per block for each plane of a block-based format.
    pub char_per_block: [u8; 4],
}

#[repr(C)]
/// Static metadata describing a DRM fourcc pixel format.
pub struct DrmFormatInfo {
    /// Fourcc format code (`DRM_FORMAT_*`).
    pub format: u32,
    /// Color depth in bits per pixel.
    pub depth: u8,
    /// Number of memory planes, from one through four.
    pub num_planes: u8,
    /// Per-plane bytes-per-pixel or characters-per-block values.
    pub _anon_6: DrmFormatInfoAnon6,
    /// Horizontal block size in pixels for each plane; one for linear formats.
    pub block_w: [u8; 4],
    /// Vertical block size in pixels for each plane; one for linear formats.
    pub block_h: [u8; 4],
    /// Horizontal chroma subsampling factor, or one for non-subsampled formats.
    pub hsub: u8,
    /// Vertical chroma subsampling factor, or one for non-subsampled formats.
    pub vsub: u8,
    /// Whether the format carries an alpha channel.
    pub has_alpha: bool,
    /// Whether pixels use YCbCr rather than RGB color encoding.
    pub is_yuv: bool,
    /// Whether pixel values index a palette instead of encoding color directly.
    pub is_color_indexed: bool,
}

const _: () = assert!(size_of::<DrmFormatInfoAnon6>() == 4);
const _: () = assert!(size_of::<DrmFormatInfo>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, format) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, depth) == 4);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, num_planes) == 5);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, _anon_6) == 6);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, block_w) == 10);
const _: () = assert!(size_of::<[u8; 4]>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, block_h) == 14);
const _: () = assert!(size_of::<[u8; 4]>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, hsub) == 18);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, vsub) == 19);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, has_alpha) == 20);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, is_yuv) == 21);
const _: () = assert!(core::mem::offset_of!(DrmFormatInfo, is_color_indexed) == 22);
