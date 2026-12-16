// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_format_helper.h`

use core::{ffi::c_void, mem::size_of};

#[repr(C)]
/// Temporary scratch allocation reused by DRM format conversion helpers.
pub struct DrmFormatConvStateTmp {
    /// Pointer to the scratch buffer, or null when no buffer is allocated.
    pub mem: *mut c_void,
    /// Capacity of `mem` in bytes.
    pub size: usize,
    /// Whether `mem` was supplied by the caller instead of allocated by DRM.
    pub preallocated: bool,
}

#[repr(C)]
/// Reusable conversion state passed across DRM format conversion operations.
pub struct DrmFormatConvState {
    /// Temporary scratch buffer state retained between conversion calls.
    pub tmp: DrmFormatConvStateTmp,
}

const _: () = assert!(size_of::<DrmFormatConvStateTmp>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFormatConvStateTmp, mem) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFormatConvStateTmp, size) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFormatConvStateTmp, preallocated) == 16);
const _: () = assert!(size_of::<DrmFormatConvState>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFormatConvState, tmp) == 0);
