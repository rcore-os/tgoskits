// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal GEM objects and driver callbacks.
use core::ffi::c_void;

use dma_api::{DeviceDma, DmaDirection, DmaMapping};

use crate::compat::drm::{
    buffer::dma_resv::DmaResv,
    runtime::types::Kref,
    session::{device_types::DrmDevice, file_types::DrmFile},
};

/// Map an exported GEM's owned backing for the importing device capability.
pub type MapGem = unsafe fn(*mut DrmGemObject, &DeviceDma, DmaDirection) -> Result<DmaMapping, i32>;

#[repr(C)]
pub struct DrmGemObjectFuncs {
    pub free: Option<unsafe extern "C" fn(*mut DrmGemObject)>,
    pub open: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut DrmFile) -> i32>,
    pub close: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut DrmFile)>,
    pub export: Option<unsafe extern "C" fn(*mut DrmGemObject, i32) -> *mut c_void>,
    pub map_dma: Option<MapGem>,
}

#[repr(C, align(8))]
#[derive(Default)]
pub struct DrmGemObject {
    pub refcount: Kref,
    pub handle_count: u32,
    pub dev: *mut DrmDevice,
    pub(crate) mmap_page: core::sync::atomic::AtomicU64,
    pub size: usize,
    pub name: i32,
    pub dma_buf: *mut c_void,
    pub import_attach: *mut c_void,
    pub resv: *mut DmaResv,
    pub(crate) reservation: DmaResv,
    pub funcs: *mut DrmGemObjectFuncs,
}
