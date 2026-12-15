// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal GEM objects and driver callbacks.
use core::{
    ffi::c_void,
    mem::{align_of, size_of},
};

use drm_kapi::types::{File, Kref, ListHead, Mutex};

use crate::{
    dma_resv_types::DmaResv, drm_device_types::DrmDevice, drm_file_types::DrmFile,
    drm_print_types::DrmPrinter, iosys_map_types::IosysMap,
};

/// Translate an exported GEM backing into the importing device's domain.
pub type MapGem = unsafe fn(
    *mut DrmGemObject,
    *mut c_void,
) -> Result<crate::drm_prime_upstream::MappedSegments, i32>;

#[repr(C)]
pub struct DrmGemObjectFuncs {
    pub free: Option<unsafe extern "C" fn(*mut DrmGemObject)>,
    pub open: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut DrmFile) -> i32>,
    pub close: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut DrmFile)>,
    pub print_info: Option<unsafe extern "C" fn(*mut DrmPrinter, u32, *mut DrmGemObject)>,
    pub export: Option<unsafe extern "C" fn(*mut DrmGemObject, i32) -> *mut c_void>,
    pub map_dma: Option<MapGem>,
    pub vmap: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut IosysMap) -> i32>,
    pub vunmap: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut IosysMap)>,
    pub mmap: Option<unsafe extern "C" fn(*mut DrmGemObject, *mut c_void) -> i32>,
    pub evict: Option<unsafe extern "C" fn(*mut DrmGemObject) -> i32>,
    pub status: Option<unsafe extern "C" fn(*mut DrmGemObject) -> DrmGemObjectStatus>,
    pub rss: Option<unsafe extern "C" fn(*mut DrmGemObject) -> usize>,
    pub vm_ops: *mut c_void,
}

#[repr(C)]
pub struct DrmGemLru {
    pub count: i64,
    pub list: ListHead,
}

#[repr(C, align(8))]
pub struct DrmGemObjectGpuva {
    pub list: ListHead,
    pub lock: Mutex,
}

#[repr(C, align(8))]
pub struct DrmGemObject {
    pub refcount: Kref,
    pub handle_count: u32,
    pub dev: *mut DrmDevice,
    pub filp: *mut File,
    pub(crate) mmap_page: core::sync::atomic::AtomicU64,
    pub size: usize,
    pub name: i32,
    pub dma_buf: *mut c_void,
    pub import_attach: *mut c_void,
    pub resv: *mut DmaResv,
    pub _resv: DmaResv,
    pub gpuva: DrmGemObjectGpuva,
    pub funcs: *mut DrmGemObjectFuncs,
    pub lru_node: ListHead,
    pub lru: *mut DrmGemLru,
}

pub type DrmGemObjectStatus = u32;
pub const DRM_GEM_OBJECT_RESIDENT: DrmGemObjectStatus = 1;
pub const DRM_GEM_OBJECT_PURGEABLE: DrmGemObjectStatus = 2;
pub const DRM_GEM_OBJECT_ACTIVE: DrmGemObjectStatus = 4;

const _: () = assert!(size_of::<DrmGemLru>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmGemLru, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemLru, list) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(size_of::<DrmGemObjectGpuva>() == 40);
const _: () = assert!(align_of::<DrmGemObjectGpuva>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectGpuva, list) == 0);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmGemObjectGpuva, lock) == 16);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(align_of::<DrmGemObject>() == 8);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(size_of::<DmaResv>() == 40);
const _: () = assert!(size_of::<ListHead>() == 16);
