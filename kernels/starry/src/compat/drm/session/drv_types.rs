// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal callbacks used by the DRM device and its open files.

use core::ffi::{c_char, c_void};

use dma_api::{DeviceDma, DmaMapping};

use crate::compat::drm::{
    buffer::{gem_types::DrmGemObject, prime::DmaBufAttachment},
    session::{
        device_types::DrmDevice,
        file_types::{DrmFile, DrmMinor},
    },
};

/// Resolves the DMA device behind a PRIME attachment for this driver.
type PrimeDmaDeviceFn = unsafe fn(*mut DrmDevice, *mut c_void) -> Result<DeviceDma, i32>;

#[repr(C)]
pub struct DrmDriver {
    pub load: Option<unsafe extern "C" fn(*mut DrmDevice, u64) -> i32>,
    pub open: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile) -> i32>,
    pub postclose: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmFile)>,
    pub unload: Option<unsafe extern "C" fn(*mut DrmDevice)>,
    pub release: Option<unsafe extern "C" fn(*mut DrmDevice)>,
    pub debugfs_init: Option<unsafe extern "C" fn(*mut DrmMinor)>,
    pub gem_prime_import:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut c_void) -> *mut DrmGemObject>,
    pub prime_dma_device: Option<PrimeDmaDeviceFn>,
    pub gem_prime_import_mapping:
        Option<unsafe fn(*mut DrmDevice, *mut DmaBufAttachment, DmaMapping) -> *mut DrmGemObject>,
    pub major: i32,
    pub minor: i32,
    pub patchlevel: i32,
    pub name: *mut c_char,
    pub desc: *mut c_char,
    pub driver_features: u32,
}
