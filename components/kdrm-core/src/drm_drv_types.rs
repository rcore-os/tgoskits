// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal callbacks used by the DRM device and its open files.

use core::ffi::{c_char, c_void};

use drm_kapi::types::SgTable;

use crate::{
    drm_device_types::DrmDevice,
    drm_fb_helper_types::{DrmFbHelper, DrmFbHelperSurfaceSize},
    drm_file_types::{DrmFile, DrmMinor},
    drm_gem_types::DrmGemObject,
    drm_print_types::DrmPrinter,
    uapi_drm_mode_types::DrmModeCreateDumb,
};

#[repr(C)]
pub struct DrmDriver {
    pub load: Option<unsafe extern "C" fn(*mut DrmDevice, u64) -> i32>,
    pub open: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile) -> i32>,
    pub postclose: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile)>,
    pub unload: Option<unsafe extern "C" fn(*mut DrmDevice)>,
    pub release: Option<unsafe extern "C" fn(*mut DrmDevice)>,
    pub master_set: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile, bool)>,
    pub master_drop: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile)>,
    pub debugfs_init: Option<unsafe extern "C" fn(*mut DrmMinor)>,
    pub gem_create_object: Option<unsafe extern "C" fn(*mut DrmDevice, usize) -> *mut DrmGemObject>,
    pub prime_handle_to_fd:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile, u32, u32, *mut i32) -> i32>,
    pub prime_fd_to_handle:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile, i32, *mut u32) -> i32>,
    pub gem_prime_import:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut c_void) -> *mut DrmGemObject>,
    pub gem_prime_import_sg_table: Option<
        unsafe extern "C" fn(*mut DrmDevice, *mut c_void, *mut SgTable) -> *mut DrmGemObject,
    >,
    pub dumb_create:
        Option<unsafe extern "C" fn(*mut DrmFile, *mut DrmDevice, *mut DrmModeCreateDumb) -> i32>,
    pub dumb_map_offset:
        Option<unsafe extern "C" fn(*mut DrmFile, *mut DrmDevice, u32, *mut u64) -> i32>,
    pub fbdev_probe:
        Option<unsafe extern "C" fn(*mut DrmFbHelper, *mut DrmFbHelperSurfaceSize) -> i32>,
    pub show_fdinfo: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut DrmFile)>,
    pub major: i32,
    pub minor: i32,
    pub patchlevel: i32,
    pub name: *mut c_char,
    pub desc: *mut c_char,
    pub driver_features: u32,
}
