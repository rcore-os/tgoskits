// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Registered DRM framebuffers and their per-plane GEM references.

use core::ffi::c_char;

use linux_drm_uapi::uapi_drm_types::DrmClipRect;

use crate::compat::drm::{
    buffer::{fourcc_types::DrmFormatInfo, gem_types::DrmGemObject},
    display::mode_object_types::DrmModeObject,
    runtime::types::ListHead,
    session::{device_types::DrmDevice, file_types::DrmFile},
};
pub const DRM_FORMAT_MAX_PLANES: usize = 4;

#[repr(C)]
pub struct DrmFramebufferFuncs {
    pub destroy: Option<unsafe extern "C" fn(*mut DrmFramebuffer)>,
    pub create_handle:
        Option<unsafe extern "C" fn(*mut DrmFramebuffer, *mut DrmFile, *mut u32) -> i32>,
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
#[derive(Default)]
pub struct DrmFramebuffer {
    pub dev: *mut DrmDevice,
    pub head: ListHead,
    pub base: DrmModeObject,
    pub comm: [c_char; 16],
    pub format: *const DrmFormatInfo,
    pub funcs: *mut DrmFramebufferFuncs,
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    pub flags: i32,
    pub internal_flags: u32,
    pub filp_head: ListHead,
    pub planes: [Option<crate::compat::drm::buffer::gem_mapping::GemPin>; DRM_FORMAT_MAX_PLANES],
}

impl DrmFramebuffer {
    /// Borrow a plane for as long as the caller retains this framebuffer.
    pub fn object(&self, index: usize) -> *mut DrmGemObject {
        self.planes.get(index).and_then(Option::as_ref).map_or(
            core::ptr::null_mut(),
            crate::compat::drm::buffer::gem_mapping::GemPin::as_ptr,
        )
    }
}
