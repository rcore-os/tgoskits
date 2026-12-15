// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Typed handler registrations. These records never cross the user ABI.
use core::ffi::c_void;

use crate::{drm_device_types::DrmDevice, drm_file_types::DrmFile};

pub type DrmIoctlFn = unsafe extern "C" fn(*mut DrmDevice, *mut c_void, *mut DrmFile) -> i32;

pub struct DrmIoctlDesc {
    pub cmd: u32,
    pub flags: DrmIoctlFlags,
    pub func: DrmIoctlFn,
}

pub type DrmIoctlFlags = u32;
pub const DRM_AUTH: DrmIoctlFlags = 1;
pub const DRM_MASTER: DrmIoctlFlags = 2;
pub const DRM_ROOT_ONLY: DrmIoctlFlags = 4;
pub const DRM_RENDER_ALLOW: DrmIoctlFlags = 32;
