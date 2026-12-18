// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_atomic.h`

use core::{
    ffi::c_void,
    mem::{align_of, size_of},
};

use drm_kapi::{
    completion::Completion,
    types::{Kref, ListHead, WorkStruct},
};

use crate::{
    drm_connector_types::{DrmConnector, DrmConnectorState},
    drm_crtc_types::{DrmCrtc, DrmCrtcState},
    drm_device_types::DrmDevice,
    drm_modeset_lock_types::{DrmModesetAcquireCtx, DrmModesetLock},
    drm_plane_types::{DrmPlane, DrmPlaneState},
    drm_print_types::DrmPrinter,
    drm_vblank_types::DrmPendingVblankEvent,
};

#[repr(C, align(8))]
/// Per-CRTC commit object tracking completion of an atomic update.
pub struct DrmCrtcCommit {
    /// CRTC to which this commit belongs.
    pub crtc: *mut DrmCrtc,
    /// Reference count controlling the commit object's lifetime.
    pub r#ref: Kref,
    /// Completed when the page flip has reached its target vblank.
    pub flip_done: Completion,
    /// Completed when hardware programming is finished and the next commit may run.
    pub hw_done: Completion,
    /// Completed after software cleanup of the superseded state has finished.
    pub cleanup_done: Completion,
    /// List node linking this commit into the CRTC's `commit_list`.
    pub commit_entry: ListHead,
    /// Pending vblank or page-flip event associated with the commit, or null.
    pub event: *mut DrmPendingVblankEvent,
    /// Whether an event completion reference must be dropped if the commit is aborted.
    pub abort_completion: bool,
}

#[repr(C)]
/// Per-colorop state slot in an atomic commit.
pub struct DrmColoropsState {
    /// Color operation object referenced by this slot.
    pub ptr: *mut c_void,
    /// Color operation state queued for destruction when the commit is cleared.
    pub state: *mut c_void,
    /// Color operation state installed before this commit.
    pub old_state: *mut c_void,
    /// Proposed color operation state for this commit.
    pub new_state: *mut c_void,
}

#[repr(C)]
/// Per-plane state slot in an atomic commit.
pub struct DrmPlanesState {
    /// Plane referenced by this commit slot.
    pub ptr: *mut DrmPlane,
    /// Plane state scheduled for destruction when the atomic state is cleared.
    pub state_to_destroy: *mut DrmPlaneState,
    /// Plane state installed before this commit.
    pub old_state: *mut DrmPlaneState,
    /// Proposed plane state for this commit.
    pub new_state: *mut DrmPlaneState,
}

#[repr(C)]
/// Per-CRTC state slot in an atomic commit.
pub struct DrmCrtcsState {
    /// CRTC referenced by this commit slot.
    pub ptr: *mut DrmCrtc,
    /// CRTC state scheduled for destruction when the atomic state is cleared.
    pub state_to_destroy: *mut DrmCrtcState,
    /// CRTC state installed before this commit.
    pub old_state: *mut DrmCrtcState,
    /// Proposed CRTC state for this commit.
    pub new_state: *mut DrmCrtcState,
    /// Commit tracking object created for this CRTC update, or null.
    pub commit: *mut DrmCrtcCommit,
    /// User pointer that receives the CRTC output fence descriptor.
    pub out_fence_ptr: *mut i32,
    /// Vblank count captured when the CRTC commit was prepared.
    pub last_vblank_count: u64,
}

#[repr(C)]
/// Per-connector state slot in an atomic commit.
pub struct DrmConnnectorsState {
    /// Connector referenced by this commit slot.
    pub ptr: *mut DrmConnector,
    /// Connector state scheduled for destruction when the atomic state is cleared.
    pub state_to_destroy: *mut DrmConnectorState,
    /// Connector state installed before this commit.
    pub old_state: *mut DrmConnectorState,
    /// Proposed connector state for this commit.
    pub new_state: *mut DrmConnectorState,
    /// User pointer that receives the connector output fence descriptor.
    pub out_fence_ptr: *mut i32,
}

#[repr(C)]
/// Driver callbacks managing state for a private atomic object.
pub struct DrmPrivateStateFuncs {
    /// Allocate the initial state for a private object, or return null on failure.
    pub atomic_create_state:
        Option<unsafe extern "C" fn(*mut DrmPrivateObj) -> *mut DrmPrivateState>,
    /// Duplicate the private object's current state for a commit, or return null.
    pub atomic_duplicate_state:
        Option<unsafe extern "C" fn(*mut DrmPrivateObj) -> *mut DrmPrivateState>,
    /// Release a private object state allocated by create or duplicate.
    pub atomic_destroy_state:
        Option<unsafe extern "C" fn(*mut DrmPrivateObj, *mut DrmPrivateState)>,
    /// Print driver-specific private object state to a DRM printer.
    pub atomic_print_state: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut DrmPrivateState)>,
}

#[repr(C, align(8))]
/// Driver-defined private object participating in DRM atomic commits.
pub struct DrmPrivateObj {
    /// DRM device that owns this private object.
    pub dev: *mut DrmDevice,
    /// List node linking this object into `mode_config.privobj_list`.
    pub head: ListHead,
    /// Modeset lock protecting this object's state pointer.
    pub lock: DrmModesetLock,
    /// Current installed private object state, or null.
    pub state: *mut DrmPrivateState,
    /// Driver callbacks for private object state management.
    pub funcs: *mut DrmPrivateStateFuncs,
}

#[repr(C)]
/// Common state header embedded in driver-specific private atomic states.
pub struct DrmPrivateState {
    /// Atomic commit that currently owns this state, or null when installed.
    pub state: *mut DrmAtomicCommit,
    /// Private object that owns this state.
    pub obj: *mut DrmPrivateObj,
}

#[repr(C)]
/// Per-private-object state slot in an atomic commit.
pub struct DrmPrivateObjsState {
    /// Private object referenced by this slot.
    pub ptr: *mut DrmPrivateObj,
    /// Private state scheduled for destruction when the atomic state is cleared.
    pub state_to_destroy: *mut DrmPrivateState,
    /// Private state installed before this commit.
    pub old_state: *mut DrmPrivateState,
    /// Proposed private state for this commit.
    pub new_state: *mut DrmPrivateState,
}

#[repr(C, align(8))]
/// Complete proposed state for one atomic modeset commit.
pub struct DrmAtomicCommit {
    /// Reference count controlling the lifetime of this atomic state.
    pub r#ref: Kref,
    /// DRM device targeted by this commit.
    pub dev: *mut DrmDevice,
    /// bit-fields allow_modeset:1, legacy_cursor_update:1, async_update:1, duplicated:1, checked:1, plane_color_pipeline:1
    pub _bitfields_16: [u8; 1],
    /// Array of color-operation state slots, or null when unused.
    pub colorops: *mut DrmColoropsState,
    /// Array of plane state slots for all planes on the device.
    pub planes: *mut DrmPlanesState,
    /// Array of CRTC state slots for all CRTCs on the device.
    pub crtcs: *mut DrmCrtcsState,
    /// Number of entries in `connectors`.
    pub num_connector: i32,
    /// Array of connector state slots, or null when no connectors are included.
    pub connectors: *mut DrmConnnectorsState,
    /// Number of entries in `private_objs`.
    pub num_private_objs: i32,
    /// Array of private-object state slots, or null when none are included.
    pub private_objs: *mut DrmPrivateObjsState,
    /// Modeset acquire context used for locks taken by this commit, or null.
    pub acquire_ctx: *mut DrmModesetAcquireCtx,
    /// Synthetic CRTC commit used when no real CRTC commit is available, or null.
    pub fake_commit: *mut DrmCrtcCommit,
    /// Work item queued to run a nonblocking commit.
    pub commit_work: WorkStruct,
}

impl DrmAtomicCommit {
    #[inline]
    /// Returns whether this commit may change modeset configuration.
    pub fn allow_modeset(&self) -> bool {
        (self._bitfields_16[0] & 1) != 0
    }

    #[inline]
    /// Sets whether this commit may change modeset configuration.
    pub fn set_allow_modeset(&mut self, val: bool) {
        if val {
            self._bitfields_16[0] |= 1;
        } else {
            self._bitfields_16[0] &= !1;
        }
    }

    #[inline]
    /// Returns whether this commit is a legacy cursor update eligible for relaxed
    /// flip synchronization.
    pub fn legacy_cursor_update(&self) -> bool {
        (self._bitfields_16[0] & (1 << 1)) != 0
    }

    #[inline]
    /// Sets whether this commit is a legacy cursor update.
    pub fn set_legacy_cursor_update(&mut self, val: bool) {
        if val {
            self._bitfields_16[0] |= 1 << 1;
        } else {
            self._bitfields_16[0] &= !(1 << 1);
        }
    }

    #[inline]
    /// Returns whether this commit uses the asynchronous single-plane update path.
    pub fn async_update(&self) -> bool {
        (self._bitfields_16[0] & (1 << 2)) != 0
    }

    #[inline]
    /// Sets whether this commit uses the asynchronous single-plane update path.
    pub fn set_async_update(&mut self, val: bool) {
        if val {
            self._bitfields_16[0] |= 1 << 2;
        } else {
            self._bitfields_16[0] &= !(1 << 2);
        }
    }

    #[inline]
    /// Returns whether this state is a duplicated snapshot of current device state.
    pub fn duplicated(&self) -> bool {
        (self._bitfields_16[0] & (1 << 3)) != 0
    }

    #[inline]
    /// Sets whether this state is a duplicated snapshot of current device state.
    pub fn set_duplicated(&mut self, val: bool) {
        if val {
            self._bitfields_16[0] |= 1 << 3;
        } else {
            self._bitfields_16[0] &= !(1 << 3);
        }
    }

    #[inline]
    /// Returns whether atomic validation completed successfully for this state.
    pub fn checked(&self) -> bool {
        (self._bitfields_16[0] & (1 << 4)) != 0
    }

    #[inline]
    /// Sets whether atomic validation completed successfully for this state.
    pub fn set_checked(&mut self, val: bool) {
        if val {
            self._bitfields_16[0] |= 1 << 4;
        } else {
            self._bitfields_16[0] &= !(1 << 4);
        }
    }

    #[inline]
    /// Returns whether plane color pipeline support is enabled for this commit.
    pub fn plane_color_pipeline(&self) -> bool {
        (self._bitfields_16[0] & (1 << 5)) != 0
    }

    #[inline]
    /// Sets whether plane color pipeline support is enabled for this commit.
    pub fn set_plane_color_pipeline(&mut self, val: bool) {
        if val {
            self._bitfields_16[0] |= 1 << 5;
        } else {
            self._bitfields_16[0] &= !(1 << 5);
        }
    }
}

#[repr(C)]
/// Media-bus format and timing flags at one side of a DRM bridge.
pub struct DrmBusCfg {
    /// Media-bus pixel format code.
    pub format: u32,
    /// Bitmask of bus timing and polarity flags (`DRM_BUS_FLAG_*`).
    pub flags: u32,
}

#[repr(C)]
/// Atomic state for a DRM bridge, including its input and output bus formats.
pub struct DrmBridgeState {
    /// Embedded private atomic object state header.
    pub base: DrmPrivateState,
    /// Bridge object that owns this state.
    pub bridge: *mut c_void,
    /// Bus format and flags on the bridge input side.
    pub input_bus_cfg: DrmBusCfg,
    /// Bus format and flags on the bridge output side.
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
const _: () = assert!(size_of::<DrmPrivateStateFuncs>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmPrivateStateFuncs, atomic_create_state) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrivateStateFuncs, atomic_duplicate_state) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPrivateStateFuncs, atomic_destroy_state) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPrivateStateFuncs, atomic_print_state) == 24);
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
const _: () = assert!(size_of::<DrmAtomicCommit>() == 128);
const _: () = assert!(align_of::<DrmAtomicCommit>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, r#ref) == 0);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, dev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, _bitfields_16) == 16);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, colorops) == 24);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, planes) == 32);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, crtcs) == 40);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, num_connector) == 48);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, connectors) == 56);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, num_private_objs) == 64);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, private_objs) == 72);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, acquire_ctx) == 80);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, fake_commit) == 88);
const _: () = assert!(core::mem::offset_of!(DrmAtomicCommit, commit_work) == 96);
const _: () = assert!(size_of::<WorkStruct>() == 32);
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
