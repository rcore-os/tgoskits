// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal page-offset bookkeeping for GEM mappings.

use core::ffi::c_void;

use drm_kapi::types::{DrmMm, DrmMmNode, Rwlock};

#[repr(C)]
pub struct DrmVmaOffsetNode {
    pub vm_node: DrmMmNode,
    pub driver_private: *mut c_void,
}

#[repr(C, align(8))]
pub struct DrmVmaOffsetManager {
    pub vm_lock: Rwlock,
    pub vm_addr_space_mm: DrmMm,
}
