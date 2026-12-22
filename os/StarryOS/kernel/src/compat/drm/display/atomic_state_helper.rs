// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_atomic_state_helper.c`.
//!
//! State reset, duplicate, and destroy helpers for CRTCs, planes, connectors,
//! and private objects. Bridge and writeback state is outside this component's
//! supported scope and is rejected by atomic validation.

use core::mem::size_of;

use linux_drm_uapi::uapi_drm_consts::DRM_MODE_ROTATE_0;

use crate::compat::drm::{
    buffer::framebuffer_types::DrmFramebuffer,
    display::{
        atomic::__drm_crtc_commit_free,
        atomic_types::DrmCrtcCommit,
        connector::{drm_connector_get, drm_connector_put},
        connector_types::{DrmConnector, DrmConnectorState},
        crtc_types::{DrmCrtc, DrmCrtcState},
        mode_object::{
            drm_mode_object_get, drm_mode_object_put, drm_object_property_get_default_value,
        },
        plane_types::{DrmPlane, DrmPlaneState},
        property::{drm_property_blob_get, drm_property_blob_put},
        vblank::{drm_crtc_vblank_reset, drm_dev_has_vblank},
    },
    runtime::{assert::warn_on, config::GFP_KERNEL},
    sync::dma_fence::dma_fence_put,
};

/// Fully opaque 16-bit plane alpha value (`0xffff`).
pub const DRM_BLEND_ALPHA_OPAQUE: u16 = 0xffff;
/// Blend-mode value selecting premultiplied-alpha compositing.
pub const DRM_MODE_BLEND_PREMULTI: u16 = 0;

/// # Safety
///
/// If non-null, `fb` must point to a live `DrmFramebuffer`.
#[inline]
unsafe fn drm_framebuffer_get(fb: *mut DrmFramebuffer) {
    if !fb.is_null() {
        // SAFETY: `fb` is non-null and points to a live `DrmFramebuffer` guaranteed by caller.
        unsafe {
            drm_mode_object_get(core::ptr::addr_of_mut!((*fb).base));
        }
    }
}

/// # Safety
///
/// If non-null, `fb` must point to a live `DrmFramebuffer`.
#[inline]
unsafe fn drm_framebuffer_put(fb: *mut DrmFramebuffer) {
    if !fb.is_null() {
        // SAFETY: `fb` is non-null and points to a live `DrmFramebuffer` guaranteed by caller.
        unsafe {
            drm_mode_object_put(core::ptr::addr_of_mut!((*fb).base));
        }
    }
}

/// # Safety
///
/// If non-null, `commit` must point to a live `DrmCrtcCommit`.
#[inline]
pub unsafe fn drm_crtc_commit_put(commit: *mut DrmCrtcCommit) {
    if !commit.is_null() {
        // SAFETY: `commit` is non-null and points to a live `DrmCrtcCommit` guaranteed by caller.
        unsafe {
            crate::compat::drm::runtime::memory::kref_put(
                core::ptr::addr_of_mut!((*commit).r#ref),
                __drm_crtc_commit_free,
            );
        }
    }
}

/// # Safety
///
/// `state` must point to a valid `DrmCrtcState`.
#[inline]
pub unsafe fn drm_atomic_crtc_effectively_active(state: *const DrmCrtcState) -> bool {
    // SAFETY: caller guarantees `state` points to a valid, initialized `DrmCrtcState`.
    unsafe { (*state).active || (*state).self_refresh_active }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_crtc_state_reset()
/// # Safety
///
/// `crtc_state` must point to valid, allocated `DrmCrtcState` memory.
pub unsafe extern "C" fn __drm_atomic_helper_crtc_state_reset(
    crtc_state: *mut DrmCrtcState,
    crtc: *mut DrmCrtc,
) {
    // SAFETY: caller guarantees `crtc_state` points to valid, allocated `DrmCrtcState` memory.
    unsafe {
        (*crtc_state).crtc = crtc;
        (*crtc_state).background_color = 0xffff_0000_0000_0000; // DRM_ARGB64_PREP(0xffff, 0, 0, 0)
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_crtc_reset()
/// # Safety
///
/// `crtc` must point to a valid `DrmCrtc`, and `crtc_state` must be null or point to a valid `DrmCrtcState`.
pub unsafe extern "C" fn __drm_atomic_helper_crtc_reset(
    crtc: *mut DrmCrtc,
    crtc_state: *mut DrmCrtcState,
) {
    // SAFETY: caller guarantees `crtc` points to a live `DrmCrtc`, and `crtc_state` if non-null is valid.
    unsafe {
        if !crtc_state.is_null() {
            __drm_atomic_helper_crtc_state_reset(crtc_state, crtc);
        }
        if drm_dev_has_vblank((*crtc).dev) {
            drm_crtc_vblank_reset(crtc);
        }
        (*crtc).state = crtc_state;
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_crtc_reset()
/// # Safety
///
/// `crtc` must point to a valid `DrmCrtc` with initialized `funcs`.
pub unsafe extern "C" fn drm_atomic_helper_crtc_reset(crtc: *mut DrmCrtc) {
    // SAFETY: caller guarantees `crtc` points to a valid `DrmCrtc`; old state is destroyed before assigning fresh state.
    unsafe {
        let crtc_state =
            crate::compat::drm::runtime::memory::kzalloc(size_of::<DrmCrtcState>(), GFP_KERNEL)
                as *mut DrmCrtcState;
        if !(*crtc).state.is_null()
            && let Some(destroy) = (*(*crtc).funcs).atomic_destroy_state
        {
            destroy(crtc, (*crtc).state);
        }
        __drm_atomic_helper_crtc_reset(crtc, crtc_state);
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_crtc_duplicate_state()
/// # Safety
///
/// `crtc` must point to a valid `DrmCrtc` with non-null `state`, and `state` must point to valid `DrmCrtcState` storage.
pub unsafe extern "C" fn __drm_atomic_helper_crtc_duplicate_state(
    crtc: *mut DrmCrtc,
    state: *mut DrmCrtcState,
) {
    // SAFETY: caller guarantees `(*crtc).state` and `state` are valid, non-overlapping `DrmCrtcState` pointers.
    unsafe {
        core::ptr::copy_nonoverlapping((*crtc).state, state, 1);

        if !(*state).mode_blob.is_null() {
            drm_property_blob_get((*state).mode_blob);
        }
        if !(*state).degamma_lut.is_null() {
            drm_property_blob_get((*state).degamma_lut);
        }
        if !(*state).ctm.is_null() {
            drm_property_blob_get((*state).ctm);
        }
        if !(*state).gamma_lut.is_null() {
            drm_property_blob_get((*state).gamma_lut);
        }
        (*state).set_mode_changed(false);
        (*state).set_active_changed(false);
        (*state).set_planes_changed(false);
        (*state).set_connectors_changed(false);
        (*state).set_color_mgmt_changed(false);
        (*state).set_zpos_changed(false);
        (*state).commit = core::ptr::null_mut();
        (*state).event = core::ptr::null_mut();
        (*state).async_flip = false;

        // Self refresh should be canceled when a new update is available
        (*state).active = drm_atomic_crtc_effectively_active(state);
        (*state).self_refresh_active = false;
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_crtc_duplicate_state()
/// # Safety
///
/// `crtc` must point to a valid `DrmCrtc` with non-null `state`.
pub unsafe extern "C" fn drm_atomic_helper_crtc_duplicate_state(
    crtc: *mut DrmCrtc,
) -> *mut DrmCrtcState {
    // SAFETY: caller guarantees `crtc` points to a valid `DrmCrtc`; its state is copied to newly allocated memory.
    unsafe {
        if warn_on((*crtc).state.is_null()) {
            return core::ptr::null_mut();
        }
        let state =
            crate::compat::drm::runtime::memory::kmalloc(size_of::<DrmCrtcState>(), GFP_KERNEL)
                as *mut DrmCrtcState;
        if !state.is_null() {
            __drm_atomic_helper_crtc_duplicate_state(crtc, state);
        }
        state
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_crtc_destroy_state()
/// # Safety
///
/// `state` must point to a valid `DrmCrtcState`.
pub unsafe extern "C" fn __drm_atomic_helper_crtc_destroy_state(state: *mut DrmCrtcState) {
    // SAFETY: caller guarantees `state` points to a valid `DrmCrtcState` whose resources are released.
    unsafe {
        if !(*state).commit.is_null() {
            if !(*state).event.is_null() && (*(*state).commit).abort_completion {
                drm_crtc_commit_put((*state).commit);
            }

            crate::compat::drm::session::event_cleanup::free((*(*state).commit).event.cast());
            (*(*state).commit).event = core::ptr::null_mut();

            drm_crtc_commit_put((*state).commit);
        }

        drm_property_blob_put((*state).mode_blob);
        drm_property_blob_put((*state).degamma_lut);
        drm_property_blob_put((*state).ctm);
        drm_property_blob_put((*state).gamma_lut);
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_crtc_destroy_state()
/// # Safety
///
/// `state` must point to a valid `DrmCrtcState` previously allocated with kmalloc/kzalloc.
pub unsafe extern "C" fn drm_atomic_helper_crtc_destroy_state(
    _crtc: *mut DrmCrtc,
    state: *mut DrmCrtcState,
) {
    // SAFETY: `state` is cleaned up via `__drm_atomic_helper_crtc_destroy_state` and then freed.
    unsafe {
        __drm_atomic_helper_crtc_destroy_state(state);
        crate::compat::drm::runtime::memory::kfree(state);
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_plane_state_reset()
/// # Safety
///
/// `plane_state` must point to valid `DrmPlaneState` storage, and `plane` must point to a valid `DrmPlane`.
pub unsafe extern "C" fn __drm_atomic_helper_plane_state_reset(
    plane_state: *mut DrmPlaneState,
    plane: *mut DrmPlane,
) {
    // SAFETY: caller guarantees `plane_state` and `plane` point to valid DRM structures.
    unsafe {
        let mut val: u64 = 0;

        (*plane_state).plane = plane;
        (*plane_state).rotation = DRM_MODE_ROTATE_0;

        (*plane_state).alpha = DRM_BLEND_ALPHA_OPAQUE;
        (*plane_state).pixel_blend_mode = DRM_MODE_BLEND_PREMULTI;

        if !(*plane).color_encoding_property.is_null()
            && drm_object_property_get_default_value(
                core::ptr::addr_of_mut!((*plane).base),
                (*plane).color_encoding_property,
                &mut val,
            ) == 0
        {
            (*plane_state).color_encoding = val as u32;
        }

        if !(*plane).color_range_property.is_null()
            && drm_object_property_get_default_value(
                core::ptr::addr_of_mut!((*plane).base),
                (*plane).color_range_property,
                &mut val,
            ) == 0
        {
            (*plane_state).color_range = val as u32;
        }

        if !(*plane).color_pipeline_property.is_null() {
            // default is always NULL, i.e., bypass
            (*plane_state).color_pipeline = core::ptr::null_mut();
        }

        if !(*plane).zpos_property.is_null()
            && drm_object_property_get_default_value(
                core::ptr::addr_of_mut!((*plane).base),
                (*plane).zpos_property,
                &mut val,
            ) == 0
        {
            (*plane_state).zpos = val as u32;
            (*plane_state).normalized_zpos = val as u32;
        }

        if !(*plane).hotspot_x_property.is_null()
            && drm_object_property_get_default_value(
                core::ptr::addr_of_mut!((*plane).base),
                (*plane).hotspot_x_property,
                &mut val,
            ) == 0
        {
            (*plane_state).hotspot_x = val as i32;
        }

        if !(*plane).hotspot_y_property.is_null()
            && drm_object_property_get_default_value(
                core::ptr::addr_of_mut!((*plane).base),
                (*plane).hotspot_y_property,
                &mut val,
            ) == 0
        {
            (*plane_state).hotspot_y = val as i32;
        }
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_plane_reset()
/// # Safety
///
/// `plane` must point to a valid `DrmPlane`, and `plane_state` must be null or point to valid `DrmPlaneState` storage.
pub unsafe extern "C" fn __drm_atomic_helper_plane_reset(
    plane: *mut DrmPlane,
    plane_state: *mut DrmPlaneState,
) {
    // SAFETY: caller guarantees `plane` is valid; `plane_state` if non-null is initialized.
    unsafe {
        if !plane_state.is_null() {
            __drm_atomic_helper_plane_state_reset(plane_state, plane);
        }
        (*plane).state = plane_state;
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_plane_reset()
/// # Safety
///
/// `plane` must point to a valid `DrmPlane`.
pub unsafe extern "C" fn drm_atomic_helper_plane_reset(plane: *mut DrmPlane) {
    // SAFETY: caller guarantees `plane` is a valid pointer; prior state is destroyed before allocating fresh state.
    unsafe {
        if !(*plane).state.is_null() {
            __drm_atomic_helper_plane_destroy_state((*plane).state);
        }

        crate::compat::drm::runtime::memory::kfree((*plane).state);
        let plane_state =
            crate::compat::drm::runtime::memory::kzalloc(size_of::<DrmPlaneState>(), GFP_KERNEL)
                as *mut DrmPlaneState;
        (*plane).state = plane_state;
        if !plane_state.is_null() {
            __drm_atomic_helper_plane_reset(plane, plane_state);
        }
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_plane_duplicate_state()
/// # Safety
///
/// `plane` must point to a valid `DrmPlane` with non-null `state`, and `state` must point to valid `DrmPlaneState` storage.
pub unsafe extern "C" fn __drm_atomic_helper_plane_duplicate_state(
    plane: *mut DrmPlane,
    state: *mut DrmPlaneState,
) {
    // SAFETY: caller guarantees `(*plane).state` and `state` are valid, non-overlapping `DrmPlaneState` pointers.
    unsafe {
        core::ptr::copy_nonoverlapping((*plane).state, state, 1);

        if !(*state).fb.is_null() {
            drm_framebuffer_get((*state).fb);
        }

        (*state).fence = core::ptr::null_mut();
        (*state).commit = core::ptr::null_mut();
        (*state).fb_damage_clips = core::ptr::null_mut();
        (*state).set_color_mgmt_changed(false);
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_plane_duplicate_state()
/// # Safety
///
/// `plane` must point to a valid `DrmPlane` with non-null `state`.
pub unsafe extern "C" fn drm_atomic_helper_plane_duplicate_state(
    plane: *mut DrmPlane,
) -> *mut DrmPlaneState {
    // SAFETY: caller guarantees `plane` points to a valid `DrmPlane`; its state is copied to newly allocated memory.
    unsafe {
        if warn_on((*plane).state.is_null()) {
            return core::ptr::null_mut();
        }

        let state =
            crate::compat::drm::runtime::memory::kmalloc(size_of::<DrmPlaneState>(), GFP_KERNEL)
                as *mut DrmPlaneState;
        if !state.is_null() {
            __drm_atomic_helper_plane_duplicate_state(plane, state);
        }
        state
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_plane_destroy_state()
/// # Safety
///
/// `state` must point to a valid `DrmPlaneState`.
pub unsafe extern "C" fn __drm_atomic_helper_plane_destroy_state(state: *mut DrmPlaneState) {
    // SAFETY: caller guarantees `state` points to a valid `DrmPlaneState` whose resources are released.
    unsafe {
        if !(*state).fb.is_null() {
            drm_framebuffer_put((*state).fb);
        }

        if !(*state).fence.is_null() {
            dma_fence_put((*state).fence);
        }

        if !(*state).commit.is_null() {
            drm_crtc_commit_put((*state).commit);
        }

        drm_property_blob_put((*state).fb_damage_clips);
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_plane_destroy_state()
/// # Safety
///
/// `state` must point to a valid `DrmPlaneState` previously allocated with kmalloc/kzalloc.
pub unsafe extern "C" fn drm_atomic_helper_plane_destroy_state(
    _plane: *mut DrmPlane,
    state: *mut DrmPlaneState,
) {
    // SAFETY: `state` is cleaned up via `__drm_atomic_helper_plane_destroy_state` and then freed.
    unsafe {
        __drm_atomic_helper_plane_destroy_state(state);
        crate::compat::drm::runtime::memory::kfree(state);
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_connector_state_reset()
/// # Safety
///
/// `conn_state` must point to valid `DrmConnectorState` storage, and `connector` must point to a valid `DrmConnector`.
pub unsafe extern "C" fn __drm_atomic_helper_connector_state_reset(
    conn_state: *mut DrmConnectorState,
    connector: *mut DrmConnector,
) {
    // SAFETY: caller guarantees `conn_state` and `connector` point to valid DRM structures.
    unsafe {
        (*conn_state).connector = connector;
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_connector_reset()
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`, and `conn_state` must be null or point to valid `DrmConnectorState` storage.
pub unsafe extern "C" fn __drm_atomic_helper_connector_reset(
    connector: *mut DrmConnector,
    conn_state: *mut DrmConnectorState,
) {
    // SAFETY: caller guarantees `connector` is valid; `conn_state` if non-null is initialized.
    unsafe {
        if !conn_state.is_null() {
            __drm_atomic_helper_connector_state_reset(conn_state, connector);
        }
        (*connector).state = conn_state;
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_connector_reset()
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
pub unsafe extern "C" fn drm_atomic_helper_connector_reset(connector: *mut DrmConnector) {
    // SAFETY: caller guarantees `connector` is a valid pointer; prior state is destroyed before allocating fresh state.
    unsafe {
        let conn_state = crate::compat::drm::runtime::memory::kzalloc(
            size_of::<DrmConnectorState>(),
            GFP_KERNEL,
        ) as *mut DrmConnectorState;

        if !(*connector).state.is_null() {
            __drm_atomic_helper_connector_destroy_state((*connector).state);
        }

        crate::compat::drm::runtime::memory::kfree((*connector).state);
        __drm_atomic_helper_connector_reset(connector, conn_state);
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_connector_duplicate_state()
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` with non-null `state`, and `state` must point to valid allocated `DrmConnectorState` storage.
pub unsafe extern "C" fn __drm_atomic_helper_connector_duplicate_state(
    connector: *mut DrmConnector,
    state: *mut DrmConnectorState,
) {
    // SAFETY: caller guarantees `(*connector).state` and `state` are valid, non-overlapping pointers.
    unsafe {
        core::ptr::copy_nonoverlapping((*connector).state, state, 1);
        if !(*state).crtc.is_null() {
            drm_connector_get(connector);
        }
        (*state).commit = core::ptr::null_mut();

        if !(*state).hdr_output_metadata.is_null() {
            drm_property_blob_get((*state).hdr_output_metadata);
        }

        // Don't copy over a writeback job, they are used only once
        (*state).writeback_job = core::ptr::null_mut();
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_connector_duplicate_state()
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` with non-null `state`.
pub unsafe extern "C" fn drm_atomic_helper_connector_duplicate_state(
    connector: *mut DrmConnector,
) -> *mut DrmConnectorState {
    // SAFETY: caller guarantees `connector` is a valid pointer; its state is copied to newly allocated memory.
    unsafe {
        if warn_on((*connector).state.is_null()) {
            return core::ptr::null_mut();
        }

        let state = crate::compat::drm::runtime::memory::kmalloc(
            size_of::<DrmConnectorState>(),
            GFP_KERNEL,
        ) as *mut DrmConnectorState;
        if !state.is_null() {
            __drm_atomic_helper_connector_duplicate_state(connector, state);
        }

        state
    }
}

// upstream: drm_atomic_state_helper.c __drm_atomic_helper_connector_destroy_state()
/// # Safety
///
/// `state` must point to a valid `DrmConnectorState`.
pub unsafe extern "C" fn __drm_atomic_helper_connector_destroy_state(
    state: *mut DrmConnectorState,
) {
    // SAFETY: caller guarantees `state` points to a valid `DrmConnectorState` whose resources are released.
    unsafe {
        if !(*state).crtc.is_null() {
            drm_connector_put((*state).connector);
        }

        if !(*state).commit.is_null() {
            drm_crtc_commit_put((*state).commit);
        }

        assert!(
            (*state).writeback_job.is_null(),
            "unsupported writeback job reached connector-state destruction"
        );

        drm_property_blob_put((*state).hdr_output_metadata);
    }
}

// upstream: drm_atomic_state_helper.c drm_atomic_helper_connector_destroy_state()
/// # Safety
///
/// `state` must point to a valid `DrmConnectorState` previously allocated via kmalloc/kzalloc.
pub unsafe extern "C" fn drm_atomic_helper_connector_destroy_state(
    _connector: *mut DrmConnector,
    state: *mut DrmConnectorState,
) {
    // SAFETY: `state` is cleaned up via `__drm_atomic_helper_connector_destroy_state` and then freed.
    unsafe {
        __drm_atomic_helper_connector_destroy_state(state);
        crate::compat::drm::runtime::memory::kfree(state);
    }
}
