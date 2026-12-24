// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal DRM master state.

use crate::compat::drm::{
    runtime::types::{Kref, ListHead},
    session::device_types::DrmDevice,
};

#[repr(C, align(8))]
pub struct DrmMaster {
    pub refcount: Kref,
    pub dev: *mut DrmDevice,
    pub(crate) magic_map: crate::compat::drm::session::registry::Registry<
        crate::compat::drm::session::file_types::DrmFile,
    >,
    pub lessor: *mut DrmMaster,
    pub lessee_id: i32,
    pub lessee_list: ListHead,
    pub lessees: ListHead,
    pub(crate) leases: Option<alloc::boxed::Box<[u32]>>,
    pub(crate) lessee_ids: crate::compat::drm::session::registry::Registry<
        crate::compat::drm::session::auth_types::DrmMaster,
    >,
}

const _: () = assert!(core::mem::offset_of!(DrmMaster, refcount) == 0);
const _: () = assert!(size_of::<Kref>() == 4);
