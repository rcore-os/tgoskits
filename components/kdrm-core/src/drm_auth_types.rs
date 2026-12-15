// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal DRM master state.
use core::ffi::{c_char, c_void};

use drm_kapi::types::{Kref, ListHead};

use crate::drm_device_types::DrmDevice;

#[repr(C, align(8))]
pub struct DrmMaster {
    pub refcount: Kref,
    pub dev: *mut DrmDevice,
    pub unique: *mut c_char,
    pub unique_len: i32,
    pub(crate) magic_map: crate::registry::Registry<crate::drm_file_types::DrmFile>,
    pub driver_priv: *mut c_void,
    pub lessor: *mut DrmMaster,
    pub lessee_id: i32,
    pub lessee_list: ListHead,
    pub lessees: ListHead,
    pub(crate) leases: Option<alloc::boxed::Box<[u32]>>,
    pub(crate) lessee_ids: crate::registry::Registry<crate::drm_auth_types::DrmMaster>,
}

const _: () = assert!(core::mem::offset_of!(DrmMaster, refcount) == 0);
const _: () = assert!(size_of::<Kref>() == 4);
