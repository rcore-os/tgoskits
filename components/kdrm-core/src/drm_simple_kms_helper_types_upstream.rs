// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux v7.2.3 include/drm/drm_simple_kms_helper.h. Field order and callbacks
// are transcribed from the source header rather than represented as opaque
// storage, so driver callback ABI remains inspectable and type checked.
//! Linux simple-KMS display-pipe callback and object definitions.

use core::{
    ffi::c_void,
    mem::{align_of, offset_of, size_of},
};

use crate::{
    drm_connector_types::DrmConnector,
    drm_crtc_types::{DrmCrtc, DrmCrtcState},
    drm_encoder_types::DrmEncoder,
    drm_modes_types::{DrmDisplayMode, DrmModeStatus},
    drm_plane_types::{DrmPlane, DrmPlaneState},
};

#[repr(C)]
/// Driver callback table for a simple KMS display pipe.
pub struct DrmSimpleDisplayPipeFuncs {
    /// Validates a display mode and returns its [`DrmModeStatus`].
    pub mode_valid: Option<
        unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *const DrmDisplayMode) -> DrmModeStatus,
    >,
    /// Enables the pipe and programs hardware for the current CRTC and plane state.
    pub enable: Option<
        unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmCrtcState, *mut DrmPlaneState),
    >,
    /// Disables the display pipe.
    pub disable: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe)>,
    /// Validates an atomic plane/CRTC update; returns zero or a negative errno.
    pub check: Option<
        unsafe extern "C" fn(
            *mut DrmSimpleDisplayPipe,
            *mut DrmPlaneState,
            *mut DrmCrtcState,
        ) -> i32,
    >,
    /// Commits an updated plane state after validation succeeds.
    pub update: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmPlaneState)>,
    /// Prepares a framebuffer for scanout; returns zero or a negative errno.
    pub prepare_fb:
        Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmPlaneState) -> i32>,
    /// Releases resources acquired by `prepare_fb`.
    pub cleanup_fb: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmPlaneState)>,
    /// Begins framebuffer access for a plane; returns zero or a negative errno.
    pub begin_fb_access:
        Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmPlaneState) -> i32>,
    /// Ends framebuffer access begun by `begin_fb_access`.
    pub end_fb_access: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmPlaneState)>,
    /// Enables vblank interrupts; returns zero or a negative errno.
    pub enable_vblank: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe) -> i32>,
    /// Disables vblank interrupts.
    pub disable_vblank: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe)>,
    /// Resets the pipe's CRTC state to hardware defaults.
    pub reset_crtc: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe)>,
    /// Allocates a duplicate CRTC state, or returns null on allocation failure.
    pub duplicate_crtc_state:
        Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe) -> *mut DrmCrtcState>,
    /// Destroys a CRTC state previously duplicated for the pipe.
    pub destroy_crtc_state:
        Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmCrtcState)>,
    /// Resets the pipe's plane state to hardware defaults.
    pub reset_plane: Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe)>,
    /// Allocates a duplicate plane state, or returns null on allocation failure.
    pub duplicate_plane_state:
        Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe) -> *mut DrmPlaneState>,
    /// Destroys a plane state previously duplicated for the pipe.
    pub destroy_plane_state:
        Option<unsafe extern "C" fn(*mut DrmSimpleDisplayPipe, *mut DrmPlaneState)>,
}

#[repr(C, align(8))]
/// Simple KMS display pipe bundling a CRTC, plane, encoder, connector, and callbacks.
pub struct DrmSimpleDisplayPipe {
    /// CRTC object driven by this pipe.
    pub crtc: DrmCrtc,
    /// Primary plane driven by this pipe.
    pub plane: DrmPlane,
    /// Encoder object driven by this pipe.
    pub encoder: DrmEncoder,
    /// Connector attached to this pipe.
    pub connector: *mut DrmConnector,
    /// Driver callback table for the pipe.
    pub funcs: *const DrmSimpleDisplayPipeFuncs,
}

const _: () = assert!(size_of::<DrmSimpleDisplayPipeFuncs>() == 17 * size_of::<usize>());
const _: () = assert!(align_of::<DrmSimpleDisplayPipe>() == 8);
const _: () = assert!(offset_of!(DrmSimpleDisplayPipe, crtc) == 0);
const _: () = assert!(offset_of!(DrmSimpleDisplayPipe, plane) == size_of::<DrmCrtc>());
const _: () = assert!(
    offset_of!(DrmSimpleDisplayPipe, encoder) == size_of::<DrmCrtc>() + size_of::<DrmPlane>()
);
const _: () = assert!(
    offset_of!(DrmSimpleDisplayPipe, connector)
        == size_of::<DrmCrtc>() + size_of::<DrmPlane>() + size_of::<DrmEncoder>()
);
const _: () = assert!(
    offset_of!(DrmSimpleDisplayPipe, funcs)
        == offset_of!(DrmSimpleDisplayPipe, connector) + size_of::<*mut c_void>()
);
