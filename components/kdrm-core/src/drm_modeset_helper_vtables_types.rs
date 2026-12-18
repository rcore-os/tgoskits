// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_modeset_helper_vtables.h`

use core::{ffi::c_void, mem::size_of};

use crate::{
    drm_atomic_types::DrmAtomicCommit,
    drm_connector_types::{DrmConnector, DrmConnectorState, DrmConnectorStatus},
    drm_crtc_types::{DrmCrtc, DrmCrtcState},
    drm_encoder_types::DrmEncoder,
    drm_framebuffer_types::DrmFramebuffer,
    drm_modes_types::{DrmDisplayMode, DrmModeStatus},
    drm_modeset_lock_types::DrmModesetAcquireCtx,
    drm_plane_types::{DrmPlane, DrmPlaneState},
};

#[repr(C)]
/// Optional modeset helper callbacks for a DRM CRTC.
pub struct DrmCrtcHelperFuncs {
    /// Set the legacy DPMS power state (`DRM_MODE_DPMS_*`) for the CRTC.
    pub dpms: Option<unsafe extern "C" fn(*mut DrmCrtc, i32)>,
    /// Prepare the CRTC before a legacy mode transition starts.
    pub prepare: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Complete a legacy CRTC mode transition after encoders commit.
    pub commit: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Validate a mode for the CRTC; returns `MODE_OK` or a rejection reason.
    pub mode_valid:
        Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmDisplayMode) -> DrmModeStatus>,
    /// Adjust `mode` into `adjusted_mode` for CRTC constraints; returns false if
    /// the mode cannot be supported.
    pub mode_fixup: Option<
        unsafe extern "C" fn(*mut DrmCrtc, *mut DrmDisplayMode, *mut DrmDisplayMode) -> bool,
    >,
    /// Program a legacy mode, CRTC position and framebuffer; returns zero or a
    /// negative errno.
    pub mode_set: Option<
        unsafe extern "C" fn(
            *mut DrmCrtc,
            *mut DrmDisplayMode,
            *mut DrmDisplayMode,
            i32,
            i32,
            *mut DrmFramebuffer,
        ) -> i32,
    >,
    /// Program CRTC timing when no framebuffer is attached.
    pub mode_set_nofb: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Change the scanout base and CRTC position without a full modeset; returns
    /// zero or a negative errno.
    pub mode_set_base:
        Option<unsafe extern "C" fn(*mut DrmCrtc, i32, i32, *mut DrmFramebuffer) -> i32>,
    /// Disable CRTC output in the legacy modeset path.
    pub disable: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Validate the CRTC portion of an atomic commit; returns zero or a negative errno.
    pub atomic_check: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmAtomicCommit) -> i32>,
    /// Begin a CRTC atomic update before plane updates are programmed.
    pub atomic_begin: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmAtomicCommit)>,
    /// Complete a CRTC atomic update after plane updates are programmed.
    pub atomic_flush: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmAtomicCommit)>,
    /// Enable the CRTC during an atomic commit.
    pub atomic_enable: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmAtomicCommit)>,
    /// Disable the CRTC during an atomic commit.
    pub atomic_disable: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmAtomicCommit)>,
    /// Read the current scanout position (`vpos` lines, `hpos` pixels) and start/end
    /// timestamps in nanoseconds; returns true when the position is valid.
    pub get_scanout_position: Option<
        unsafe extern "C" fn(
            *mut DrmCrtc,
            bool,
            *mut i32,
            *mut i32,
            *mut i64,
            *mut i64,
            *mut DrmDisplayMode,
        ) -> bool,
    >,
    /// Process one emulated vblank event from the vblank timer; returns true to
    /// restart the timer or false to stop it.
    pub handle_vblank_timeout: Option<unsafe extern "C" fn(*mut DrmCrtc) -> bool>,
}

#[repr(C)]
/// Optional modeset helper callbacks for a DRM encoder.
pub struct DrmEncoderHelperFuncs {
    /// Set the legacy DPMS power state for the encoder.
    pub dpms: Option<unsafe extern "C" fn(*mut DrmEncoder, i32)>,
    /// Validate a mode for the encoder; returns `MODE_OK` or a rejection reason.
    pub mode_valid:
        Option<unsafe extern "C" fn(*mut DrmEncoder, *mut DrmDisplayMode) -> DrmModeStatus>,
    /// Adjust `mode` into `adjusted_mode` for encoder constraints; returns false if
    /// the mode cannot be supported.
    pub mode_fixup: Option<
        unsafe extern "C" fn(*mut DrmEncoder, *mut DrmDisplayMode, *mut DrmDisplayMode) -> bool,
    >,
    /// Prepare the encoder before a legacy mode transition.
    pub prepare: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Complete a legacy encoder mode transition after encoder programming.
    pub commit: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Program the encoder for a nominal and adjusted display mode.
    pub mode_set:
        Option<unsafe extern "C" fn(*mut DrmEncoder, *mut DrmDisplayMode, *mut DrmDisplayMode)>,
    /// Program the encoder from atomic CRTC and connector states.
    pub atomic_mode_set:
        Option<unsafe extern "C" fn(*mut DrmEncoder, *mut DrmCrtcState, *mut DrmConnectorState)>,
    /// Probe the connector attached to this encoder and return its connection status.
    pub detect:
        Option<unsafe extern "C" fn(*mut DrmEncoder, *mut DrmConnector) -> DrmConnectorStatus>,
    /// Disable the encoder during an atomic commit.
    pub atomic_disable: Option<unsafe extern "C" fn(*mut DrmEncoder, *mut DrmAtomicCommit)>,
    /// Enable the encoder during an atomic commit.
    pub atomic_enable: Option<unsafe extern "C" fn(*mut DrmEncoder, *mut DrmAtomicCommit)>,
    /// Disable the encoder in the legacy modeset path.
    pub disable: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Enable the encoder in the legacy modeset path.
    pub enable: Option<unsafe extern "C" fn(*mut DrmEncoder)>,
    /// Validate the encoder portion of an atomic commit; returns zero or a negative errno.
    pub atomic_check: Option<
        unsafe extern "C" fn(*mut DrmEncoder, *mut DrmCrtcState, *mut DrmConnectorState) -> i32,
    >,
}

#[repr(C)]
/// Optional modeset helper callbacks for a DRM connector.
pub struct DrmConnectorHelperFuncs {
    /// Populate the connector's mode list; returns the number of modes added or a
    /// negative errno.
    pub get_modes: Option<unsafe extern "C" fn(*mut DrmConnector) -> i32>,
    /// Probe connection status while holding a modeset acquire context; returns a
    /// connector status or a negative errno.
    pub detect_ctx:
        Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmModesetAcquireCtx, bool) -> i32>,
    /// Validate a mode for the connector; returns `MODE_OK` or a rejection reason.
    pub mode_valid:
        Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmDisplayMode) -> DrmModeStatus>,
    /// Validate a mode with modeset-lock backoff; returns zero or `-EDEADLK` and writes
    /// the resulting status through the final pointer.
    pub mode_valid_ctx: Option<
        unsafe extern "C" fn(
            *mut DrmConnector,
            *mut DrmDisplayMode,
            *mut DrmModesetAcquireCtx,
            *mut DrmModeStatus,
        ) -> i32,
    >,
    /// Choose the best encoder for the connector, or return null when none is available.
    pub best_encoder: Option<unsafe extern "C" fn(*mut DrmConnector) -> *mut DrmEncoder>,
    /// Choose the best encoder for an atomic commit, or return null when none is available.
    pub atomic_best_encoder:
        Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmAtomicCommit) -> *mut DrmEncoder>,
    /// Validate the connector portion of an atomic commit; returns zero or a negative errno.
    pub atomic_check: Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmAtomicCommit) -> i32>,
    /// Perform connector-specific work after an atomic commit.
    pub atomic_commit: Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmAtomicCommit)>,
    /// Prepare a writeback job for the connector; returns zero or a negative errno.
    pub prepare_writeback_job: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    /// Release resources associated with a writeback job.
    pub cleanup_writeback_job: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    /// Enable hotplug detection for the connector.
    pub enable_hpd: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Disable hotplug detection for the connector.
    pub disable_hpd: Option<unsafe extern "C" fn(*mut DrmConnector)>,
}

#[repr(C)]
/// Optional modeset helper callbacks for a DRM plane.
pub struct DrmPlaneHelperFuncs {
    /// Prepare the plane's framebuffer for scanout; returns zero or a negative errno.
    pub prepare_fb: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState) -> i32>,
    /// Release resources acquired by `prepare_fb`.
    pub cleanup_fb: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState)>,
    /// Acquire framebuffer access for the pending update; returns zero or a negative errno.
    pub begin_fb_access: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState) -> i32>,
    /// Release framebuffer access acquired by `begin_fb_access`.
    pub end_fb_access: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState)>,
    /// Validate the plane portion of an atomic commit; returns zero or a negative errno.
    pub atomic_check: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmAtomicCommit) -> i32>,
    /// Program the plane's hardware state for an atomic commit.
    pub atomic_update: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmAtomicCommit)>,
    /// Enable the plane during an atomic commit.
    pub atomic_enable: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmAtomicCommit)>,
    /// Disable the plane during an atomic commit.
    pub atomic_disable: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmAtomicCommit)>,
    /// Check whether the plane update may use the asynchronous path; the boolean
    /// indicates whether this check is for commit. Returns zero if allowed or a
    /// negative errno.
    pub atomic_async_check:
        Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmAtomicCommit, bool) -> i32>,
    /// Apply a single-plane asynchronous update without a full modeset stall.
    pub atomic_async_update: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmAtomicCommit)>,
    /// Populate panic-time scanout buffer metadata for the plane; returns zero or a
    /// negative errno.
    pub get_scanout_buffer: Option<unsafe extern "C" fn(*mut DrmPlane, *mut c_void) -> i32>,
    /// Flush pending plane state to hardware on the panic path.
    pub panic_flush: Option<unsafe extern "C" fn(*mut DrmPlane)>,
}

#[repr(C)]
/// Optional device-level callbacks for the atomic commit helper sequence.
pub struct DrmModeConfigHelperFuncs {
    /// Execute the hardware commit tail of an atomic update; when null the default
    /// commit tail is used.
    pub atomic_commit_tail: Option<unsafe extern "C" fn(*mut DrmAtomicCommit)>,
    /// TGOS deviation from Linux's `atomic_commit_setup` callback: this slot is
    /// run after plane preparation and input-fence completion, immediately
    /// before state swap for blocking commits. NONBLOCK commits skip this
    /// fallible hook and publish software state before the worker waits for
    /// input fences. Returning nonzero aborts without changing current state.
    pub atomic_commit_pre_swap: Option<unsafe extern "C" fn(*mut DrmAtomicCommit) -> i32>,
}

const _: () = assert!(size_of::<DrmCrtcHelperFuncs>() == 128);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, dpms) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, prepare) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, commit) == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, mode_valid) == 24);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, mode_fixup) == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, mode_set) == 40);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, mode_set_nofb) == 48);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, mode_set_base) == 56);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, disable) == 64);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, atomic_check) == 72);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, atomic_begin) == 80);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, atomic_flush) == 88);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, atomic_enable) == 96);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, atomic_disable) == 104);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, get_scanout_position) == 112);
const _: () = assert!(core::mem::offset_of!(DrmCrtcHelperFuncs, handle_vblank_timeout) == 120);
const _: () = assert!(size_of::<DrmEncoderHelperFuncs>() == 104);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, dpms) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, mode_valid) == 8);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, mode_fixup) == 16);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, prepare) == 24);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, commit) == 32);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, mode_set) == 40);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, atomic_mode_set) == 48);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, detect) == 56);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, atomic_disable) == 64);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, atomic_enable) == 72);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, disable) == 80);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, enable) == 88);
const _: () = assert!(core::mem::offset_of!(DrmEncoderHelperFuncs, atomic_check) == 96);
const _: () = assert!(size_of::<DrmConnectorHelperFuncs>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, get_modes) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, detect_ctx) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, mode_valid) == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, mode_valid_ctx) == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, best_encoder) == 32);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, atomic_best_encoder) == 40);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, atomic_check) == 48);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, atomic_commit) == 56);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, prepare_writeback_job) == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, cleanup_writeback_job) == 72);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, enable_hpd) == 80);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHelperFuncs, disable_hpd) == 88);
const _: () = assert!(size_of::<DrmPlaneHelperFuncs>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, prepare_fb) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, cleanup_fb) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, begin_fb_access) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, end_fb_access) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, atomic_check) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, atomic_update) == 40);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, atomic_enable) == 48);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, atomic_disable) == 56);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, atomic_async_check) == 64);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, atomic_async_update) == 72);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, get_scanout_buffer) == 80);
const _: () = assert!(core::mem::offset_of!(DrmPlaneHelperFuncs, panic_flush) == 88);
const _: () = assert!(size_of::<DrmModeConfigHelperFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigHelperFuncs, atomic_commit_tail) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigHelperFuncs, atomic_commit_pre_swap) == 8);
