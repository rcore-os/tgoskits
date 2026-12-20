// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_encoder.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::{ListHead, Mutex};

use crate::{
    drm_crtc_types::DrmCrtc, drm_device_types::DrmDevice, drm_mode_object_types::DrmModeObject,
    drm_modeset_helper_vtables_types::DrmEncoderHelperFuncs,
};

#[repr(C)]
/// Driver callbacks for a DRM encoder.
pub struct DrmEncoderFuncs {
    /// Reset driver-owned encoder state during initialization.
    pub reset: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Release driver resources when the encoder is destroyed.
    pub destroy: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Register the encoder late; returns zero on success or a negative errno.
    pub late_register: Option<unsafe extern "C" fn(*mut DrmEncoder) -> i32>,
    /// Unregister the encoder before device teardown.
    pub early_unregister: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Create driver-specific debugfs entries under the supplied debugfs root.
    pub debugfs_init: Option<unsafe extern "C" fn(*mut DrmEncoder, *mut c_void)>,
}

#[repr(C, align(8))]
/// A DRM encoder that translates a CRTC signal for one or more connectors.
pub struct DrmEncoder {
    /// DRM device that owns this encoder.
    pub dev: *mut DrmDevice,
    /// List node linking this encoder into `mode_config.encoder_list`.
    pub head: ListHead,
    /// Base mode object carrying the userspace ID, properties and refcount.
    pub base: DrmModeObject,
    /// NUL-terminated encoder name used in diagnostics.
    pub name: *mut c_char,
    /// Connector/encoder type (`DRM_MODE_ENCODER_*`).
    pub encoder_type: i32,
    /// Zero-based index of this encoder on the DRM device.
    pub index: u32,
    /// Bitmask of CRTC indices that this encoder can drive.
    pub possible_crtcs: u32,
    /// Bitmask of encoder indices that can share a CRTC in clone mode.
    pub possible_clones: u32,
    /// CRTC currently bound to this encoder, or null when unbound.
    pub crtc: *mut DrmCrtc,
    /// List of bridges attached to this encoder.
    pub bridge_chain: ListHead,
    /// Mutex protecting concurrent updates to `bridge_chain`.
    pub bridge_chain_mutex: Mutex,
    /// Driver callback table for this encoder.
    pub funcs: *mut DrmEncoderFuncs,
    /// Modeset helper callback table selected by the driver.
    pub helper_private: *mut DrmEncoderHelperFuncs,
    /// Debugfs directory entry for this encoder, or null.
    pub debugfs_entry: *mut c_void,
}

const _: () = assert!(size_of::<DrmEncoderFuncs>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmEncoderFuncs, reset) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEncoderFuncs, destroy) == 8);
const _: () = assert!(core::mem::offset_of!(DrmEncoderFuncs, late_register) == 16);
const _: () = assert!(core::mem::offset_of!(DrmEncoderFuncs, early_unregister) == 24);
const _: () = assert!(core::mem::offset_of!(DrmEncoderFuncs, debugfs_init) == 32);
const _: () = assert!(size_of::<DrmEncoder>() == 152);
const _: () = assert!(align_of::<DrmEncoder>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, head) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, base) == 24);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, name) == 56);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, encoder_type) == 64);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, index) == 68);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, possible_crtcs) == 72);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, possible_clones) == 76);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, crtc) == 80);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, bridge_chain) == 88);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, bridge_chain_mutex) == 104);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, funcs) == 128);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, helper_private) == 136);
const _: () = assert!(core::mem::offset_of!(DrmEncoder, debugfs_entry) == 144);
