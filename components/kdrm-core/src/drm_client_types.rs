// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_client.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::{ListHead, Mutex};

use crate::{
    drm_crtc_types::DrmModeSet, drm_device_types::DrmDevice, drm_file_types::DrmFile,
    drm_framebuffer_types::DrmFramebuffer, drm_gem_types::DrmGemObject, iosys_map_types::IosysMap,
};

#[repr(C)]
/// Callback table for an in-kernel DRM client such as fbdev emulation.
pub struct DrmClientFuncs {
    /// Opaque owner pointer that keeps the callback provider alive.
    pub owner: *mut c_void,
    /// Release client-owned resources when the client device is destroyed.
    pub free: Option<unsafe extern "C" fn(*mut DrmClientDev)>,
    /// Quiesce the client when its DRM device is unregistered.
    pub unregister: Option<unsafe extern "C" fn(*mut DrmClientDev)>,
    /// Restore client modesets; the boolean requests a forced restore. Returns zero or
    /// a negative errno.
    pub restore: Option<unsafe extern "C" fn(*mut DrmClientDev, bool) -> i32>,
    /// Handle a connector hotplug event; returns zero or a negative errno.
    pub hotplug: Option<unsafe extern "C" fn(*mut DrmClientDev) -> i32>,
    /// Prepare the client for system suspend; returns zero or a negative errno.
    pub suspend: Option<unsafe extern "C" fn(*mut DrmClientDev) -> i32>,
    /// Restore the client after system resume; returns zero or a negative errno.
    pub resume: Option<unsafe extern "C" fn(*mut DrmClientDev) -> i32>,
}

#[repr(C, align(8))]
/// An in-kernel DRM client attached to a device for console or fbdev rendering.
pub struct DrmClientDev {
    /// DRM device serviced by this client.
    pub dev: *mut DrmDevice,
    /// NUL-terminated client name used for diagnostics.
    pub name: *mut c_char,
    /// List node linking this client into `DrmDevice::clientlist`.
    pub list: ListHead,
    /// Client callback table.
    pub funcs: *mut DrmClientFuncs,
    /// Synthetic DRM file used to issue modeset operations for this client.
    pub file: *mut DrmFile,
    /// Mutex serializing updates to the client's modesets.
    pub modeset_mutex: Mutex,
    /// Array of modeset requests for the client's connectors, or null.
    pub modesets: *mut DrmModeSet,
    /// Whether the client is currently suspended.
    pub suspended: bool,
    /// Whether a hotplug notification is waiting to be delivered.
    pub hotplug_pending: bool,
    /// Whether the most recent hotplug notification failed.
    pub hotplug_failed: bool,
}

#[repr(C)]
/// A GEM-backed buffer owned by an in-kernel DRM client.
pub struct DrmClientBuffer {
    /// Client that owns this buffer.
    pub client: *mut DrmClientDev,
    /// GEM object storing the buffer backing store.
    pub gem: *mut DrmGemObject,
    /// Kernel mapping of `gem`.
    pub map: IosysMap,
    /// Framebuffer created from `gem`, or null until created.
    pub fb: *mut DrmFramebuffer,
}

const _: () = assert!(size_of::<DrmClientFuncs>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, owner) == 0);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, free) == 8);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, unregister) == 16);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, restore) == 24);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, hotplug) == 32);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, suspend) == 40);
const _: () = assert!(core::mem::offset_of!(DrmClientFuncs, resume) == 48);
const _: () = assert!(size_of::<DrmClientDev>() == 88);
const _: () = assert!(align_of::<DrmClientDev>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, name) == 8);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, list) == 16);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, funcs) == 32);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, file) == 40);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, modeset_mutex) == 48);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, modesets) == 72);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, suspended) == 80);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, hotplug_pending) == 81);
const _: () = assert!(core::mem::offset_of!(DrmClientDev, hotplug_failed) == 82);
const _: () = assert!(size_of::<DrmClientBuffer>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmClientBuffer, client) == 0);
const _: () = assert!(core::mem::offset_of!(DrmClientBuffer, gem) == 8);
const _: () = assert!(core::mem::offset_of!(DrmClientBuffer, map) == 16);
const _: () = assert!(size_of::<IosysMap>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmClientBuffer, fb) == 32);
