// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Encoder routing and driver callbacks for registered display outputs.

use core::ffi::c_char;

use drm_kapi::types::ListHead;

use crate::{
    drm_crtc_types::DrmCrtc, drm_device_types::DrmDevice, drm_mode_object_types::DrmModeObject,
    drm_modeset_helper_vtables_types::DrmEncoderHelperFuncs,
};

#[repr(C)]
pub struct DrmEncoderFuncs {
    pub reset: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    pub destroy: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    pub late_register: Option<unsafe extern "C" fn(*mut DrmEncoder) -> i32>,
    pub early_unregister: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
}

#[repr(C, align(8))]
pub struct DrmEncoder {
    pub dev: *mut DrmDevice,
    pub head: ListHead,
    pub base: DrmModeObject,
    pub name: *mut c_char,
    pub encoder_type: i32,
    pub index: u32,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
    pub crtc: *mut DrmCrtc,
    pub funcs: *mut DrmEncoderFuncs,
    pub helper_private: *mut DrmEncoderHelperFuncs,
}
