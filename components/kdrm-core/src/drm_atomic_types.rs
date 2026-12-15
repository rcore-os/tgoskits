// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Internal DRM state and driver callbacks based on `include/drm/drm_atomic.h`.

use core::{
    ffi::c_void,
    mem::{align_of, size_of},
};

use drm_kapi::{
    completion::Completion,
    types::{Kref, ListHead},
    workqueue::WorkItem,
};

use crate::{
    drm_connector_types::{DrmConnector, DrmConnectorState},
    drm_crtc_types::{DrmCrtc, DrmCrtcState},
    drm_device_types::DrmDevice,
    drm_modeset_lock_types::{DrmModesetAcquireCtx, DrmModesetLock},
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

#[repr(C)]
pub struct DrmColoropsState {
    pub ptr: *mut c_void,
    pub state: *mut c_void,
    pub old_state: *mut c_void,
    pub new_state: *mut c_void,
}

#[repr(C)]
pub struct DrmPlanesState {
    pub ptr: *mut DrmPlane,
    pub state_to_destroy: *mut DrmPlaneState,
    pub old_state: *mut DrmPlaneState,
    pub new_state: *mut DrmPlaneState,
}

#[repr(C)]
pub struct DrmCrtcsState {
    pub ptr: *mut DrmCrtc,
    pub state_to_destroy: *mut DrmCrtcState,
    pub old_state: *mut DrmCrtcState,
    pub new_state: *mut DrmCrtcState,
    pub commit: *mut DrmCrtcCommit,
    pub out_fence_ptr: *mut i32,
    pub last_vblank_count: u64,
}

#[repr(C)]
pub struct DrmConnnectorsState {
    pub ptr: *mut DrmConnector,
    pub state_to_destroy: *mut DrmConnectorState,
    pub old_state: *mut DrmConnectorState,
    pub new_state: *mut DrmConnectorState,
    pub out_fence_ptr: *mut i32,
}

#[repr(C)]
pub struct DrmPrivateStateFuncs {
    pub atomic_create_state:
        Option<unsafe extern "C" fn(*mut DrmPrivateObj) -> *mut DrmPrivateState>,
    pub atomic_duplicate_state:
        Option<unsafe extern "C" fn(*mut DrmPrivateObj) -> *mut DrmPrivateState>,
    pub atomic_destroy_state:
        Option<unsafe extern "C" fn(*mut DrmPrivateObj, *mut DrmPrivateState)>,
}

#[repr(C, align(8))]
pub struct DrmPrivateObj {
    pub dev: *mut DrmDevice,
    pub head: ListHead,
    pub lock: DrmModesetLock,
    pub state: *mut DrmPrivateState,
    pub funcs: *mut DrmPrivateStateFuncs,
}

#[repr(C)]
pub struct DrmPrivateState {
    pub state: *mut DrmAtomicCommit,
    pub obj: *mut DrmPrivateObj,
}

#[repr(C)]
pub struct DrmPrivateObjsState {
    pub ptr: *mut DrmPrivateObj,
    pub state_to_destroy: *mut DrmPrivateState,
    pub old_state: *mut DrmPrivateState,
    pub new_state: *mut DrmPrivateState,
}

#[repr(C, align(8))]
pub struct DrmAtomicCommit {
    pub r#ref: Kref,
    pub dev: *mut DrmDevice,
    pub(crate) allow_modeset: bool,
    pub(crate) legacy_cursor_update: bool,
    pub(crate) async_update: bool,
    pub(crate) duplicated: bool,
    pub(crate) requested_planes: Option<u32>,
    pub colorops: *mut DrmColoropsState,
    pub planes: *mut DrmPlanesState,
    pub crtcs: *mut DrmCrtcsState,
    pub num_connector: i32,
    pub connectors: *mut DrmConnnectorsState,
    pub num_private_objs: i32,
    pub private_objs: *mut DrmPrivateObjsState,
    pub acquire_ctx: *mut DrmModesetAcquireCtx,
    pub fake_commit: *mut DrmCrtcCommit,
    pub commit_work: WorkItem,
}

impl DrmAtomicCommit {
    /// Report the original request, excluding planes added by validation.
    /// Plane registration is limited to the 32 bits of a DRM plane mask.
    pub fn plane_requested(&self, index: u32) -> bool {
        self.requested_planes
            .is_some_and(|mask| index < u32::BITS && mask & (1 << index) != 0)
    }
}

#[repr(C)]
pub struct DrmBusCfg {
    pub format: u32,
    pub flags: u32,
}

#[repr(C)]
pub struct DrmBridgeState {
    pub base: DrmPrivateState,
    pub bridge: *mut c_void,
    pub input_bus_cfg: DrmBusCfg,
    pub output_bus_cfg: DrmBusCfg,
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
const _: () = assert!(size_of::<DrmColoropsState>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmColoropsState, ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmColoropsState, state) == 8);
const _: () = assert!(core::mem::offset_of!(DrmColoropsState, old_state) == 16);
const _: () = assert!(core::mem::offset_of!(DrmColoropsState, new_state) == 24);
const _: () = assert!(size_of::<DrmPlanesState>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmPlanesState, ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPlanesState, state_to_destroy) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPlanesState, old_state) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlanesState, new_state) == 24);
const _: () = assert!(size_of::<DrmCrtcsState>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, state_to_destroy) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, old_state) == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, new_state) == 24);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, commit) == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, out_fence_ptr) == 40);
const _: () = assert!(core::mem::offset_of!(DrmCrtcsState, last_vblank_count) == 48);
const _: () = assert!(size_of::<DrmConnnectorsState>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmConnnectorsState, ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnnectorsState, state_to_destroy) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnnectorsState, old_state) == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnnectorsState, new_state) == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnnectorsState, out_fence_ptr) == 32);
const _: () = assert!(size_of::<DrmPrivateObj>() == 88);
const _: () = assert!(align_of::<DrmPrivateObj>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObj, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObj, head) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObj, lock) == 24);
const _: () = assert!(size_of::<DrmModesetLock>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObj, state) == 72);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObj, funcs) == 80);
const _: () = assert!(size_of::<DrmPrivateState>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPrivateState, state) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrivateState, obj) == 8);
const _: () = assert!(size_of::<DrmPrivateObjsState>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObjsState, ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObjsState, state_to_destroy) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObjsState, old_state) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPrivateObjsState, new_state) == 24);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(size_of::<DrmBusCfg>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmBusCfg, format) == 0);
const _: () = assert!(core::mem::offset_of!(DrmBusCfg, flags) == 4);
const _: () = assert!(size_of::<DrmBridgeState>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmBridgeState, base) == 0);
const _: () = assert!(size_of::<DrmPrivateState>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmBridgeState, bridge) == 16);
const _: () = assert!(core::mem::offset_of!(DrmBridgeState, input_bus_cfg) == 24);
const _: () = assert!(size_of::<DrmBusCfg>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmBridgeState, output_bus_cfg) == 32);
const _: () = assert!(size_of::<DrmBusCfg>() == 8);
