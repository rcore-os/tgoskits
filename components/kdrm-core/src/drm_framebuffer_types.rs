// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_framebuffer.h`

use core::{
    ffi::c_char,
    mem::{align_of, size_of},
};

use drm_kapi::types::ListHead;

use crate::{
    drm_device_types::DrmDevice, drm_file_types::DrmFile, drm_fourcc_types::DrmFormatInfo,
    drm_gem_types::DrmGemObject, drm_mode_object_types::DrmModeObject, uapi_drm_types::DrmClipRect,
};
/// Maximum number of memory planes supported by a DRM framebuffer.
pub const DRM_FORMAT_MAX_PLANES: usize = 4;

#[repr(C)]
/// Driver callbacks for a DRM framebuffer.
pub struct DrmFramebufferFuncs {
    /// Release driver-specific framebuffer resources when the last reference drops.
    pub destroy: Option<unsafe extern "C" fn(*mut DrmFramebuffer)>,
    /// Create a GEM handle for a framebuffer plane; writes `u32` output and returns
    /// zero or a negative errno.
    pub create_handle:
        Option<unsafe extern "C" fn(*mut DrmFramebuffer, *mut DrmFile, *mut u32) -> i32>,
    /// Handle a dirty-framebuffer notification for the supplied clips; returns zero
    /// or a negative errno.
    pub dirty: Option<
        unsafe extern "C" fn(
            *mut DrmFramebuffer,
            *mut DrmFile,
            u32,
            u32,
            *mut DrmClipRect,
            u32,
        ) -> i32,
    >,
}

#[repr(C, align(8))]
/// A DRM framebuffer describing a scanout surface and its backing GEM objects.
pub struct DrmFramebuffer {
    /// DRM device that owns this framebuffer.
    pub dev: *mut DrmDevice,
    /// List node linking this framebuffer into `mode_config.fb_list`.
    pub head: ListHead,
    /// Base mode object carrying the userspace ID, properties and refcount.
    pub base: DrmModeObject,
    /// NUL-terminated 16-byte name of the process that created the framebuffer.
    pub comm: [c_char; 16],
    /// Format metadata describing plane count and pixel layout.
    pub format: *mut DrmFormatInfo,
    /// Driver callback table, or null for a non-driver framebuffer.
    pub funcs: *mut DrmFramebufferFuncs,
    /// Row stride in bytes for each memory plane.
    pub pitches: [u32; 4],
    /// Byte offset of each memory plane within its backing GEM object.
    pub offsets: [u32; 4],
    /// Format modifier describing memory tiling or compression.
    pub modifier: u64,
    /// Visible framebuffer width in pixels.
    pub width: u32,
    /// Visible framebuffer height in lines.
    pub height: u32,
    /// Userspace `DRM_MODE_FB_*` creation flags.
    pub flags: i32,
    /// Kernel-only per-plane flags; bit `i` records a held GEM handle reference.
    pub internal_flags: u32,
    /// List node linking this framebuffer into its owning file's `fbs` list.
    pub filp_head: ListHead,
    /// Backing GEM objects for up to four planes; unused entries are null.
    pub obj: [*mut DrmGemObject; 4],
}

#[repr(C, align(8))]
/// Framebuffer state extended with Arm AFBC layout information.
pub struct DrmAfbcFramebuffer {
    /// Embedded generic framebuffer state.
    pub base: DrmFramebuffer,
    /// AFBC superblock width in pixels.
    pub block_width: u32,
    /// AFBC superblock height in lines.
    pub block_height: u32,
    /// Framebuffer width rounded up to the AFBC alignment.
    pub aligned_width: u32,
    /// Framebuffer height rounded up to the AFBC alignment.
    pub aligned_height: u32,
    /// Byte offset of the AFBC data within the backing buffer.
    pub offset: u32,
    /// Required size of the compressed AFBC payload in bytes.
    pub afbc_size: u32,
}

const _: () = assert!(size_of::<DrmFramebufferFuncs>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFramebufferFuncs, destroy) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFramebufferFuncs, create_handle) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFramebufferFuncs, dirty) == 16);
const _: () = assert!(size_of::<DrmFramebuffer>() == 192);
const _: () = assert!(align_of::<DrmFramebuffer>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, head) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, base) == 24);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, comm) == 56);
const _: () = assert!(size_of::<[c_char; 16]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, format) == 72);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, funcs) == 80);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, pitches) == 88);
const _: () = assert!(size_of::<[u32; 4]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, offsets) == 104);
const _: () = assert!(size_of::<[u32; 4]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, modifier) == 120);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, width) == 128);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, height) == 132);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, flags) == 136);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, internal_flags) == 140);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, filp_head) == 144);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmFramebuffer, obj) == 160);
const _: () = assert!(size_of::<[*mut DrmGemObject; 4]>() == 32);
const _: () = assert!(size_of::<DrmAfbcFramebuffer>() == 216);
const _: () = assert!(align_of::<DrmAfbcFramebuffer>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, base) == 0);
const _: () = assert!(size_of::<DrmFramebuffer>() == 192);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, block_width) == 192);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, block_height) == 196);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, aligned_width) == 200);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, aligned_height) == 204);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, offset) == 208);
const _: () = assert!(core::mem::offset_of!(DrmAfbcFramebuffer, afbc_size) == 212);
