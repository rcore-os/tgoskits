// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.

//! DRM object identities for one native display output. Legacy and atomic
//! requests share the same primary plane and the same commit implementation.

use core::ptr;

use kdrm_core::{
    drm_atomic_state_helper_upstream::{
        drm_atomic_helper_crtc_destroy_state, drm_atomic_helper_crtc_duplicate_state,
        drm_atomic_helper_crtc_reset, drm_atomic_helper_plane_destroy_state,
        drm_atomic_helper_plane_duplicate_state, drm_atomic_helper_plane_reset,
    },
    drm_atomic_types::DrmAtomicCommit,
    drm_connector_types::DrmConnector,
    drm_crtc_types::{DrmCrtc, DrmCrtcFuncs},
    drm_device_types::DrmDevice,
    drm_encoder_types::{DrmEncoder, DrmEncoderFuncs},
    drm_modeset_helper_vtables_types::{DrmCrtcHelperFuncs, DrmPlaneHelperFuncs},
    drm_plane_types::{DRM_PLANE_TYPE_PRIMARY, DrmPlane, DrmPlaneFuncs},
    drm_vblank_helper_upstream::{
        drm_crtc_vblank_helper_disable_vblank_timer, drm_crtc_vblank_helper_enable_vblank_timer,
    },
};
use linux_drm_uapi::uapi_drm_consts::{DRM_FORMAT_MOD_LINEAR, DRM_MODE_ENCODER_NONE};

use super::kms;

pub(crate) struct OutputObjects {
    pub(crate) crtc: DrmCrtc,
    pub(crate) plane: DrmPlane,
    pub(crate) encoder: DrmEncoder,
}

impl OutputObjects {
    pub(crate) fn new() -> Self {
        // SAFETY: All three DRM records support zero initialization before
        // registration. No Rust-owned callback or reference is stored here.
        unsafe { core::mem::zeroed() }
    }

    /// # Safety
    /// The device and connector must be initialized. The caller owns the
    /// unpublished output and keeps its address stable through device release.
    pub(crate) unsafe fn register(
        &mut self,
        dev: *mut DrmDevice,
        connector: *mut DrmConnector,
        formats: &[u32],
    ) -> i32 {
        let Ok(count) = u32::try_from(formats.len()) else {
            return -drm_kapi::config::EINVAL;
        };
        self.plane.helper_private = ptr::addr_of!(PRIMARY_HELPERS).cast_mut();
        self.crtc.helper_private = ptr::addr_of!(CRTC_HELPER_FUNCS).cast_mut();
        // SAFETY: The device owns each successfully registered object from
        // this point. Its normal cleanup unwinds partially registered outputs.
        unsafe {
            let status = kdrm_core::drm_plane_upstream::drm_universal_plane_init(
                dev,
                &raw mut self.plane,
                0,
                &PRIMARY_FUNCTIONS,
                formats.as_ptr(),
                count,
                ptr::null(),
                DRM_PLANE_TYPE_PRIMARY,
                ptr::null(),
            );
            if status != 0 {
                return status;
            }
            let status = kdrm_core::drm_crtc_upstream::drm_crtc_init_with_planes(
                dev,
                &raw mut self.crtc,
                &raw mut self.plane,
                ptr::null_mut(),
                &CRTC_FUNCS,
                ptr::null(),
            );
            if status != 0 {
                return status;
            }
            self.encoder.possible_crtcs = 1 << self.crtc.index;
            let status = kdrm_core::drm_encoder_upstream::drm_encoder_init(
                dev,
                &raw mut self.encoder,
                &ENCODER_FUNCS,
                DRM_MODE_ENCODER_NONE as i32,
                ptr::null(),
            );
            if status != 0 {
                return status;
            }
            kdrm_core::drm_connector_upstream::drm_connector_attach_encoder(
                connector,
                &raw mut self.encoder,
            )
        }
    }
}

unsafe extern "C" fn crtc_atomic_enable(crtc: *mut DrmCrtc, _: *mut DrmAtomicCommit) {
    // SAFETY: The modeset commit retains the registered CRTC until completion.
    unsafe { kdrm_core::drm_vblank_upstream::drm_crtc_vblank_on(crtc) };
}

unsafe extern "C" fn crtc_atomic_disable(crtc: *mut DrmCrtc, _: *mut DrmAtomicCommit) {
    // SAFETY: The modeset commit retains the registered CRTC until completion.
    unsafe { kdrm_core::drm_vblank_upstream::drm_crtc_vblank_off(crtc) };
}

unsafe extern "C" fn plane_atomic_check(plane: *mut DrmPlane, state: *mut DrmAtomicCommit) -> i32 {
    const NO_SCALING: i32 = 1 << 16;
    // SAFETY: The core checks a plane only while its new state is locked.
    // Detached planes have no target CRTC and are marked invisible by the helper.
    unsafe {
        let next = kdrm_core::drm_atomic_upstream::drm_atomic_get_new_plane_state(state, plane);
        if next.is_null() {
            return -drm_kapi::config::EINVAL;
        }
        let crtc = if (*next).crtc.is_null() {
            ptr::null_mut()
        } else {
            kdrm_core::drm_atomic_upstream::drm_atomic_get_new_crtc_state(state, (*next).crtc)
        };
        kdrm_core::drm_atomic_helper_upstream::drm_atomic_helper_check_plane_state(
            next, crtc, NO_SCALING, NO_SCALING, false, false,
        )
    }
}

unsafe extern "C" fn plane_format_mod_supported(_: *mut DrmPlane, _: u32, modifier: u64) -> bool {
    modifier == DRM_FORMAT_MOD_LINEAR
}

static ENCODER_FUNCS: DrmEncoderFuncs = DrmEncoderFuncs {
    reset: None,
    destroy: Some(kdrm_core::drm_encoder_upstream::drm_encoder_cleanup),
    late_register: None,
    early_unregister: None,
    debugfs_init: None,
};

static CRTC_HELPER_FUNCS: DrmCrtcHelperFuncs = DrmCrtcHelperFuncs {
    dpms: None,
    prepare: None,
    commit: None,
    mode_valid: Some(kms::crtc_mode_valid),
    mode_fixup: None,
    mode_set: None,
    mode_set_nofb: None,
    mode_set_base: None,
    disable: None,
    atomic_check: Some(kms::crtc_atomic_check),
    atomic_begin: None,
    atomic_flush: Some(kdrm_core::drm_vblank_helper_upstream::drm_crtc_vblank_atomic_flush),
    atomic_enable: Some(crtc_atomic_enable),
    atomic_disable: Some(crtc_atomic_disable),
    get_scanout_position: None,
    handle_vblank_timeout: None,
};

static CRTC_FUNCS: DrmCrtcFuncs = DrmCrtcFuncs {
    reset: Some(drm_atomic_helper_crtc_reset),
    cursor_set: None,
    cursor_set2: None,
    cursor_move: None,
    gamma_set: None,
    destroy: Some(kdrm_core::drm_crtc_upstream::drm_crtc_cleanup),
    set_config: Some(kdrm_core::drm_atomic_helper_upstream::drm_atomic_helper_set_config),
    page_flip: Some(kdrm_core::drm_atomic_helper_upstream::drm_atomic_helper_page_flip),
    page_flip_target: None,
    set_property: None,
    atomic_duplicate_state: Some(drm_atomic_helper_crtc_duplicate_state),
    atomic_destroy_state: Some(drm_atomic_helper_crtc_destroy_state),
    atomic_set_property: None,
    atomic_get_property: None,
    late_register: None,
    early_unregister: None,
    set_crc_source: None,
    verify_crc_source: None,
    get_crc_sources: None,
    atomic_print_state: None,
    get_vblank_counter: None,
    enable_vblank: Some(drm_crtc_vblank_helper_enable_vblank_timer),
    disable_vblank: Some(drm_crtc_vblank_helper_disable_vblank_timer),
    get_vblank_timestamp: Some(
        kdrm_core::drm_vblank_helper_upstream::drm_crtc_vblank_helper_get_vblank_timestamp_from_timer,
    ),
};

static PRIMARY_HELPERS: DrmPlaneHelperFuncs = PLANE_HELPER_FUNCS;
static PRIMARY_FUNCTIONS: DrmPlaneFuncs = PLANE_FUNCS;

pub(super) const PLANE_HELPER_FUNCS: DrmPlaneHelperFuncs = DrmPlaneHelperFuncs {
    // The core prepares implicit fences for GEM devices when this hook is absent.
    prepare_fb: None,
    cleanup_fb: None,
    begin_fb_access: None,
    end_fb_access: None,
    atomic_check: Some(plane_atomic_check),
    atomic_update: None,
    atomic_enable: None,
    atomic_disable: None,
    atomic_async_check: None,
    atomic_async_update: None,
    get_scanout_buffer: None,
    panic_flush: None,
};

pub(super) const PLANE_FUNCS: DrmPlaneFuncs = DrmPlaneFuncs {
    update_plane: Some(kdrm_core::drm_atomic_helper_upstream::drm_atomic_helper_update_plane),
    disable_plane: Some(kdrm_core::drm_atomic_helper_upstream::drm_atomic_helper_disable_plane),
    destroy: Some(kdrm_core::drm_plane_upstream::drm_plane_cleanup),
    reset: Some(drm_atomic_helper_plane_reset),
    set_property: None,
    atomic_duplicate_state: Some(drm_atomic_helper_plane_duplicate_state),
    atomic_destroy_state: Some(drm_atomic_helper_plane_destroy_state),
    atomic_set_property: None,
    atomic_get_property: None,
    late_register: None,
    early_unregister: None,
    atomic_print_state: None,
    format_mod_supported: Some(plane_format_mod_supported),
    format_mod_supported_async: None,
};
