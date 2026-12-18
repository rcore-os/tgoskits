// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_ioctl.h`

use core::{
    ffi::{c_char, c_void},
    mem::size_of,
};

#[repr(C)]
/// Dispatch metadata for one DRM ioctl command.
pub struct DrmIoctlDesc {
    /// Encoded Linux ioctl command number.
    pub cmd: u32,
    /// Access-control flags required to invoke this command.
    pub flags: DrmIoctlFlags,
    /// Type-erased ioctl handler pointer whose signature depends on `cmd`.
    pub func: *mut c_void,
    /// NUL-terminated command name used for diagnostics and fdinfo.
    pub name: *mut c_char,
}

/// Bitmask of DRM ioctl access-control requirements and allowances.
pub type DrmIoctlFlags = u32;
/// Caller must hold an authenticated DRM client.
pub const DRM_AUTH: DrmIoctlFlags = 1;
/// Caller must be the current DRM master.
pub const DRM_MASTER: DrmIoctlFlags = 2;
/// Caller must have superuser privileges.
pub const DRM_ROOT_ONLY: DrmIoctlFlags = 4;
/// Command is also allowed on render-only DRM nodes.
pub const DRM_RENDER_ALLOW: DrmIoctlFlags = 32;

unsafe impl Sync for DrmIoctlDesc {}
unsafe impl Send for DrmIoctlDesc {}

const _: () = assert!(size_of::<DrmIoctlDesc>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmIoctlDesc, cmd) == 0);
const _: () = assert!(core::mem::offset_of!(DrmIoctlDesc, flags) == 4);
const _: () = assert!(size_of::<DrmIoctlFlags>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmIoctlDesc, func) == 8);
const _: () = assert!(core::mem::offset_of!(DrmIoctlDesc, name) == 16);
