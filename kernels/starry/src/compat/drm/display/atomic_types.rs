// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal DRM state and driver callbacks based on `include/drm/drm_atomic.h`.

use alloc::vec::Vec;

use crate::compat::drm::{
    display::{
        connector_types::{DrmConnector, DrmConnectorState},
        crtc_types::{DrmCrtc, DrmCrtcState},
        modeset_lock_types::DrmModesetAcquireCtx,
        plane_types::{DrmPlane, DrmPlaneState},
        vblank_types::DrmPendingVblankEvent,
    },
    runtime::types::{Kref, ListHead},
    session::device_types::DrmDevice,
    sync::completion::Completion,
};

#[repr(C)]
pub struct DrmCrtcCommit {
    pub crtc: *mut DrmCrtc,
    pub r#ref: Kref,
    pub flip_done: Completion,
    pub hw_done: Completion,
    pub cleanup_done: Completion,
    pub commit_entry: ListHead,
    pub event: *mut DrmPendingVblankEvent,
    pub abort_completion: bool,
}

#[derive(Default)]
pub(crate) struct PlaneSlot {
    pub ptr: *mut DrmPlane,
    pub state_to_destroy: *mut DrmPlaneState,
    pub old_state: *mut DrmPlaneState,
    pub new_state: *mut DrmPlaneState,
}

#[derive(Default)]
pub(crate) struct CrtcSlot {
    pub ptr: *mut DrmCrtc,
    pub state_to_destroy: *mut DrmCrtcState,
    pub old_state: *mut DrmCrtcState,
    pub new_state: *mut DrmCrtcState,
    pub commit: *mut DrmCrtcCommit,
    pub out_fence_ptr: *mut i32,
    pub last_vblank_count: u64,
}

#[derive(Default)]
pub(crate) struct ConnectorSlot {
    pub ptr: *mut DrmConnector,
    pub state_to_destroy: *mut DrmConnectorState,
    pub old_state: *mut DrmConnectorState,
    pub new_state: *mut DrmConnectorState,
}

pub struct DrmAtomicCommit {
    pub dev: *mut DrmDevice,
    pub(crate) allow_modeset: bool,
    pub(crate) legacy_cursor_update: bool,
    pub(crate) async_update: bool,
    /// Planes detached by file cleanup, excluding explicit RMFB and modesets.
    pub(crate) released_planes: u32,
    pub(crate) requested_planes: Option<u32>,
    pub(crate) planes: Vec<PlaneSlot>,
    pub(crate) crtcs: Vec<CrtcSlot>,
    pub(crate) connectors: Vec<ConnectorSlot>,
    pub acquire_ctx: *mut DrmModesetAcquireCtx,
    pub fake_commit: *mut DrmCrtcCommit,
}

impl DrmAtomicCommit {
    pub(crate) fn new(dev: *mut DrmDevice) -> Self {
        Self {
            dev,
            allow_modeset: true,
            legacy_cursor_update: false,
            async_update: false,
            released_planes: 0,
            requested_planes: None,
            planes: Vec::new(),
            crtcs: Vec::new(),
            connectors: Vec::new(),
            acquire_ctx: core::ptr::null_mut(),
            fake_commit: core::ptr::null_mut(),
        }
    }

    /// Report the original request, excluding planes added by validation.
    /// Plane registration is limited to the 32 bits of a DRM plane mask.
    pub fn plane_requested(&self, index: u32) -> bool {
        self.requested_planes
            .is_some_and(|mask| index < u32::BITS && mask & (1 << index) != 0)
    }
}
