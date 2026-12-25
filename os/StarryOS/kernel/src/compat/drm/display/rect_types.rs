// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_rect.h`

use core::mem::size_of;

#[repr(C)]
/// Half-open integer rectangle with an inclusive top-left and exclusive bottom-right.
pub struct DrmRect {
    /// Left edge coordinate in pixels, inclusive.
    pub x1: i32,
    /// Top edge coordinate in pixels, inclusive.
    pub y1: i32,
    /// Right edge coordinate in pixels, exclusive.
    pub x2: i32,
    /// Bottom edge coordinate in pixels, exclusive.
    pub y2: i32,
}

const _: () = assert!(size_of::<DrmRect>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmRect, x1) == 0);
const _: () = assert!(core::mem::offset_of!(DrmRect, y1) == 4);
const _: () = assert!(core::mem::offset_of!(DrmRect, x2) == 8);
const _: () = assert!(core::mem::offset_of!(DrmRect, y2) == 12);
