// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_fb_helper.h`

use core::mem::{align_of, size_of};

use drm_kapi::types::{Mutex, Spinlock, WorkStruct};

use crate::{
    drm_client_types::{DrmClientBuffer, DrmClientDev},
    drm_device_types::DrmDevice,
    drm_framebuffer_types::DrmFramebuffer,
    fb_types::{FbDeferredIo, FbInfo},
    uapi_drm_types::DrmClipRect,
};

#[repr(C)]
/// Requested DRM and fbdev surface geometry used when probing fbdev emulation.
pub struct DrmFbHelperSurfaceSize {
    /// Requested DRM framebuffer width in pixels.
    pub fb_width: u32,
    /// Requested DRM framebuffer height in lines.
    pub fb_height: u32,
    /// Requested fbdev virtual surface width in pixels.
    pub surface_width: u32,
    /// Requested fbdev virtual surface height in lines.
    pub surface_height: u32,
    /// Requested fbdev surface bits per pixel.
    pub surface_bpp: u32,
    /// Requested fbdev color depth in bits per pixel.
    pub surface_depth: u32,
}

#[repr(C)]
/// Driver callbacks used by generic fbdev emulation.
pub struct DrmFbHelperFuncs {
    /// Notify the driver that a clip rectangle was dirtied; returns zero or a
    /// negative errno.
    pub fb_dirty: Option<unsafe extern "C" fn(*mut DrmFbHelper, *mut DrmClipRect) -> i32>,
    /// Restore framebuffer contents after a modeset or resume.
    pub fb_restore: Option<unsafe extern "C" fn(*mut DrmFbHelper)>,
    /// Notify the driver that fbdev is entering or leaving system suspend.
    pub fb_set_suspend: Option<unsafe extern "C" fn(*mut DrmFbHelper, bool)>,
}

#[repr(C, align(8))]
/// State for an fbdev emulation client backed by DRM buffers.
pub struct DrmFbHelper {
    /// Embedded DRM client device that owns fbdev modesets.
    pub client: DrmClientDev,
    /// Backing client buffer, or null before allocation.
    pub buffer: *mut DrmClientBuffer,
    /// Framebuffer currently used for fbdev scanout, or null.
    pub fb: *mut DrmFramebuffer,
    /// DRM device being emulated.
    pub dev: *mut DrmDevice,
    /// Optional driver callback table for fbdev operations.
    pub funcs: *mut DrmFbHelperFuncs,
    /// Kernel `fb_info` object exposed to the framebuffer subsystem.
    pub info: *mut FbInfo,
    /// Pseudo palette used to translate indexed fbdev colors.
    pub pseudo_palette: [u32; 17],
    /// Clip rectangle accumulating deferred I/O damage.
    pub damage_clip: DrmClipRect,
    /// Spinlock protecting `damage_clip`.
    pub damage_lock: Spinlock,
    /// Work item flushing accumulated deferred I/O damage to the driver.
    pub damage_work: WorkStruct,
    /// Work item restoring fbdev contents after resume.
    pub resume_work: WorkStruct,
    /// Mutex serializing fbdev helper setup and teardown.
    pub lock: Mutex,
    /// Whether hotplug handling has been deferred.
    pub delayed_hotplug: bool,
    /// Whether fbdev setup is deferred until the first open.
    pub deferred_setup: bool,
    /// Preferred fbdev color depth in bits per pixel.
    pub preferred_bpp: i32,
    /// Deferred framebuffer I/O state for mmap writes.
    pub fbdefio: FbDeferredIo,
}

const _: () = assert!(size_of::<DrmFbHelperSurfaceSize>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperSurfaceSize, fb_width) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperSurfaceSize, fb_height) == 4);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperSurfaceSize, surface_width) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperSurfaceSize, surface_height) == 12);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperSurfaceSize, surface_bpp) == 16);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperSurfaceSize, surface_depth) == 20);
const _: () = assert!(size_of::<DrmFbHelperFuncs>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperFuncs, fb_dirty) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperFuncs, fb_restore) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFbHelperFuncs, fb_set_suspend) == 16);
const _: () = assert!(size_of::<DrmFbHelper>() == 336);
const _: () = assert!(align_of::<DrmFbHelper>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, client) == 0);
const _: () = assert!(size_of::<DrmClientDev>() == 88);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, buffer) == 88);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, fb) == 96);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, dev) == 104);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, funcs) == 112);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, info) == 120);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, pseudo_palette) == 128);
const _: () = assert!(size_of::<[u32; 17]>() == 68);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, damage_clip) == 196);
const _: () = assert!(size_of::<DrmClipRect>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, damage_lock) == 204);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, damage_work) == 208);
const _: () = assert!(size_of::<WorkStruct>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, resume_work) == 240);
const _: () = assert!(size_of::<WorkStruct>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, lock) == 272);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, delayed_hotplug) == 296);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, deferred_setup) == 297);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, preferred_bpp) == 300);
const _: () = assert!(core::mem::offset_of!(DrmFbHelper, fbdefio) == 304);
const _: () = assert!(size_of::<FbDeferredIo>() == 32);
