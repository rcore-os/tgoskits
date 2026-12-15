// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! GEM-backed framebuffers.

use core::ptr::null_mut;

use drm_kapi::{assert::warn_on, memory::kfree};

use crate::{
    drm_device_types::DrmDevice,
    drm_file_types::DrmFile,
    drm_fourcc_types::DrmFormatInfo,
    drm_framebuffer_types::{DRM_FORMAT_MAX_PLANES, DrmFramebuffer},
    drm_framebuffer_upstream::drm_framebuffer_cleanup,
    drm_gem_types::DrmGemObject,
    drm_gem_upstream::{drm_gem_handle_create, drm_gem_object_put},
    uapi_drm_mode_types::DrmModeFbCmd2,
};

/// Number of planes in the framebuffer's format, capped at the framebuffer
/// array size. Returns 0 when the format is not set.
///
/// # Safety
/// `fb` must point at a valid framebuffer.
unsafe fn fb_plane_count(fb: *const DrmFramebuffer) -> usize {
    // SAFETY: `fb` is valid per the caller contract.
    let format = unsafe { (*fb).format };
    if format.is_null() {
        return 0;
    }
    // SAFETY: a non-null format pointer refers to a live format description.
    let planes = unsafe { usize::from((*format).num_planes) };
    planes.min(DRM_FORMAT_MAX_PLANES)
}

/// Returns the GEM object backing `plane` of `fb`, or null (with a warning) if
/// the plane index is out of range or no object is attached.
///
/// # Safety
/// `fb` must be null or point at a valid framebuffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_gem_fb_get_obj(
    fb: *mut DrmFramebuffer,
    plane: u32,
) -> *mut DrmGemObject {
    if fb.is_null() {
        return null_mut();
    }
    // SAFETY: `fb` is non-null and valid per the caller contract.
    let framebuffer = unsafe { &*fb };
    if warn_on(framebuffer.dev.is_null() || plane as usize >= framebuffer.obj.len()) {
        return null_mut();
    }
    let obj = framebuffer.obj[plane as usize];
    if warn_on(obj.is_null()) {
        return null_mut();
    }
    obj
}

/// Destroys a GEM-backed framebuffer: drops the plane references, runs the core
/// cleanup, and frees the framebuffer. Null is ignored.
///
/// # Safety
/// `fb` must be a framebuffer created by this module that has no remaining
/// users and is not freed elsewhere.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_gem_fb_destroy(fb: *mut DrmFramebuffer) {
    if fb.is_null() {
        return;
    }
    // SAFETY: `fb` is valid and unused per the caller contract; each plane reference is dropped exactly once before the framebuffer is freed.
    unsafe {
        let planes = fb_plane_count(fb);
        for &obj in (*fb).obj.iter().take(planes) {
            drm_gem_object_put(obj);
        }
        drm_framebuffer_cleanup(fb);
        kfree(fb);
    }
}

/// Exposes the first plane's GEM object as a handle on `file`.
///
/// # Safety
/// `fb` must be a valid framebuffer, `file` a live DRM file, and `handle`
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_gem_fb_create_handle(
    fb: *mut DrmFramebuffer,
    file: *mut DrmFile,
    handle: *mut u32,
) -> i32 {
    // SAFETY: the caller contract above covers `fb`, `file`, and `handle`.
    unsafe { drm_gem_handle_create(file, (*fb).obj[0], handle) }
}

/// # Safety
/// - `fb` must be non-null, properly aligned, and point to writable memory with capacity for `DrmFramebuffer`.
///   The memory must be already initialized or zeroed to satisfy Rust reference validity rules for `&mut DrmFramebuffer`.
/// - `mode_cmd` must be non-null, properly aligned, point to an initialized `DrmModeFbCmd2`, and not be mutated concurrently.
/// - `dev` and `info` are stored directly into `fb`; if non-null, they must remain valid for the lifetime of `fb`.
/// - No concurrent access to `fb` may occur during this call.
pub unsafe fn drm_helper_mode_fill_fb_struct(
    dev: *mut DrmDevice,
    fb: *mut DrmFramebuffer,
    info: *const DrmFormatInfo,
    mode_cmd: *const DrmModeFbCmd2,
) {
    // SAFETY: `fb` is non-null, properly aligned, and points to unaliased writable memory for `DrmFramebuffer`
    // with no concurrent access for the duration of the mutable borrow.
    let fb = unsafe { &mut *fb };
    // SAFETY: `mode_cmd` is non-null, properly aligned, points to an initialized `DrmModeFbCmd2`, and is not
    // concurrently modified.
    let mode_cmd = unsafe { &*mode_cmd };

    fb.dev = dev;
    fb.format = info as *mut DrmFormatInfo;
    fb.width = mode_cmd.width;
    fb.height = mode_cmd.height;
    fb.pitches = mode_cmd.pitches;
    fb.offsets = mode_cmd.offsets;
    fb.modifier = mode_cmd.modifier[0];
    fb.flags = mode_cmd.flags as i32;
}
