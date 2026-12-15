// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal DRM state and driver callbacks based on `include/drm/drm_atomic.h`.

use alloc::vec::Vec;
use core::mem::{align_of, size_of};

use drm_kapi::{
    completion::Completion,
    types::{AtomicT, Kref, ListHead, RefcountT},
    workqueue::WorkItem,
};

use crate::{
    drm_connector_types::{DrmConnector, DrmConnectorState},
    drm_crtc_types::{DrmCrtc, DrmCrtcState},
    drm_device_types::DrmDevice,
    drm_modeset_lock_types::DrmModesetAcquireCtx,
    drm_plane_types::{DrmPlane, DrmPlaneState},
    drm_vblank_types::DrmPendingVblankEvent,
};

#[repr(C, align(8))]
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
    pub r#ref: Kref,
    pub dev: *mut DrmDevice,
    pub(crate) allow_modeset: bool,
    pub(crate) legacy_cursor_update: bool,
    pub(crate) async_update: bool,
    pub(crate) duplicated: bool,
    pub(crate) requested_planes: Option<u32>,
    pub(crate) planes: Vec<PlaneSlot>,
    pub(crate) crtcs: Vec<CrtcSlot>,
    pub(crate) connectors: Vec<ConnectorSlot>,
    pub acquire_ctx: *mut DrmModesetAcquireCtx,
    pub fake_commit: *mut DrmCrtcCommit,
    pub commit_work: WorkItem,
}

impl DrmAtomicCommit {
    pub(crate) fn new(dev: *mut DrmDevice) -> Self {
        Self {
            r#ref: Kref {
                refcount: RefcountT {
                    refs: AtomicT { counter: 1.into() },
                },
            },
            dev,
            allow_modeset: true,
            legacy_cursor_update: false,
            async_update: false,
            duplicated: false,
            requested_planes: None,
            planes: Vec::new(),
            crtcs: Vec::new(),
            connectors: Vec::new(),
            acquire_ctx: core::ptr::null_mut(),
            fake_commit: core::ptr::null_mut(),
            commit_work: WorkItem::new(crate::drm_atomic_helper_upstream::commit_work),
        }
    }

    /// Report the original request, excluding planes added by validation.
    /// Plane registration is limited to the 32 bits of a DRM plane mask.
    pub fn plane_requested(&self, index: u32) -> bool {
        self.requested_planes
            .is_some_and(|mask| index < u32::BITS && mask & (1 << index) != 0)
    }
}

const _: () = assert!(size_of::<DrmCrtcCommit>() == 144);
const _: () = assert!(align_of::<DrmCrtcCommit>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, crtc) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, r#ref) == 8);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, flip_done) == 16);
const _: () = assert!(size_of::<Completion>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, hw_done) == 48);
const _: () = assert!(size_of::<Completion>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, cleanup_done) == 80);
const _: () = assert!(size_of::<Completion>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, commit_entry) == 112);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, event) == 128);
const _: () = assert!(core::mem::offset_of!(DrmCrtcCommit, abort_completion) == 136);
