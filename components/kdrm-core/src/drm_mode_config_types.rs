// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_mode_config.h`

use core::mem::size_of;

use drm_kapi::types::{DelayedWork, ListHead, LlistHead, Mutex, Spinlock, WorkStruct};

use crate::{
    drm_atomic_types::DrmAtomicCommit,
    drm_device_types::DrmDevice,
    drm_file_types::DrmFile,
    drm_fourcc_types::DrmFormatInfo,
    drm_framebuffer_types::DrmFramebuffer,
    drm_modes_types::{DrmDisplayMode, DrmModeStatus},
    drm_modeset_helper_vtables_types::DrmModeConfigHelperFuncs,
    drm_modeset_lock_types::{DrmModesetAcquireCtx, DrmModesetLock},
    drm_property_types::DrmProperty,
    uapi_drm_mode_types::DrmModeFbCmd2,
};

#[repr(C)]
pub struct DrmModeConfigFuncs {
    pub fb_create: Option<
        unsafe extern "C" fn(
            *mut DrmDevice,
            *mut DrmFile,
            *mut DrmFormatInfo,
            *mut DrmModeFbCmd2,
        ) -> *mut DrmFramebuffer,
    >,
    pub get_format_info: Option<unsafe extern "C" fn(u32, u64) -> *mut DrmFormatInfo>,
    pub mode_valid:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmDisplayMode) -> DrmModeStatus>,
    pub atomic_check: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmAtomicCommit) -> i32>,
    pub atomic_commit:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmAtomicCommit, bool) -> i32>,
    pub atomic_state_alloc: Option<unsafe extern "C" fn(*mut DrmDevice) -> *mut DrmAtomicCommit>,
    pub atomic_state_clear: Option<unsafe extern "C" fn(*mut DrmAtomicCommit)>,
    pub atomic_state_free: Option<unsafe extern "C" fn(*mut DrmAtomicCommit)>,
}

#[repr(C, align(8))]
pub struct DrmModeConfig {
    pub mutex: Mutex,
    pub connection_mutex: DrmModesetLock,
    pub acquire_ctx: *mut DrmModesetAcquireCtx,
    pub registry_mutex: Mutex,
    pub(crate) objects: crate::registry::Registry<crate::drm_mode_object_types::DrmModeObject>,
    pub(crate) tile_groups: crate::registry::Registry<crate::drm_connector_types::DrmTileGroup>,
    pub fb_lock: Mutex,
    pub num_fb: i32,
    pub fb_list: ListHead,
    pub connector_list_lock: Spinlock,
    pub num_connector: i32,
    pub(crate) connector_indices: core::sync::atomic::AtomicU32,
    pub connector_list: ListHead,
    pub connector_free_list: LlistHead,
    pub connector_free_work: WorkStruct,
    pub num_encoder: i32,
    pub encoder_list: ListHead,
    pub num_total_plane: i32,
    pub plane_list: ListHead,
    pub panic_lock: Spinlock,
    pub num_colorop: i32,
    pub colorop_list: ListHead,
    pub num_crtc: i32,
    pub crtc_list: ListHead,
    pub property_list: ListHead,
    pub privobj_list: ListHead,
    pub min_width: u32,
    pub min_height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub funcs: *mut DrmModeConfigFuncs,
    pub poll_enabled: bool,
    pub poll_running: bool,
    pub delayed_event: bool,
    pub output_poll_work: DelayedWork,
    pub blob_lock: Mutex,
    pub property_blob_list: ListHead,
    pub edid_property: *mut DrmProperty,
    pub dpms_property: *mut DrmProperty,
    pub path_property: *mut DrmProperty,
    pub tile_property: *mut DrmProperty,
    pub panel_type_property: *mut DrmProperty,
    pub link_status_property: *mut DrmProperty,
    pub plane_type_property: *mut DrmProperty,
    pub prop_src_x: *mut DrmProperty,
    pub prop_src_y: *mut DrmProperty,
    pub prop_src_w: *mut DrmProperty,
    pub prop_src_h: *mut DrmProperty,
    pub prop_crtc_x: *mut DrmProperty,
    pub prop_crtc_y: *mut DrmProperty,
    pub prop_crtc_w: *mut DrmProperty,
    pub prop_crtc_h: *mut DrmProperty,
    pub prop_fb_id: *mut DrmProperty,
    pub prop_in_fence_fd: *mut DrmProperty,
    pub prop_out_fence_ptr: *mut DrmProperty,
    pub prop_crtc_id: *mut DrmProperty,
    pub prop_fb_damage_clips: *mut DrmProperty,
    pub prop_active: *mut DrmProperty,
    pub prop_mode_id: *mut DrmProperty,
    pub prop_vrr_enabled: *mut DrmProperty,
    pub dvi_i_subconnector_property: *mut DrmProperty,
    pub dvi_i_select_subconnector_property: *mut DrmProperty,
    pub dp_subconnector_property: *mut DrmProperty,
    pub tv_subconnector_property: *mut DrmProperty,
    pub tv_select_subconnector_property: *mut DrmProperty,
    pub legacy_tv_mode_property: *mut DrmProperty,
    pub tv_mode_property: *mut DrmProperty,
    pub tv_left_margin_property: *mut DrmProperty,
    pub tv_right_margin_property: *mut DrmProperty,
    pub tv_top_margin_property: *mut DrmProperty,
    pub tv_bottom_margin_property: *mut DrmProperty,
    pub tv_brightness_property: *mut DrmProperty,
    pub tv_contrast_property: *mut DrmProperty,
    pub tv_flicker_reduction_property: *mut DrmProperty,
    pub tv_overscan_property: *mut DrmProperty,
    pub tv_saturation_property: *mut DrmProperty,
    pub tv_hue_property: *mut DrmProperty,
    pub scaling_mode_property: *mut DrmProperty,
    pub aspect_ratio_property: *mut DrmProperty,
    pub content_type_property: *mut DrmProperty,
    pub degamma_lut_property: *mut DrmProperty,
    pub degamma_lut_size_property: *mut DrmProperty,
    pub ctm_property: *mut DrmProperty,
    pub gamma_lut_property: *mut DrmProperty,
    pub gamma_lut_size_property: *mut DrmProperty,
    pub background_color_property: *mut DrmProperty,
    pub suggested_x_property: *mut DrmProperty,
    pub suggested_y_property: *mut DrmProperty,
    pub non_desktop_property: *mut DrmProperty,
    pub panel_orientation_property: *mut DrmProperty,
    pub writeback_fb_id_property: *mut DrmProperty,
    pub writeback_pixel_formats_property: *mut DrmProperty,
    pub writeback_out_fence_ptr_property: *mut DrmProperty,
    pub hdr_output_metadata_property: *mut DrmProperty,
    pub content_protection_property: *mut DrmProperty,
    pub hdcp_content_type_property: *mut DrmProperty,
    pub preferred_depth: u32,
    pub prefer_shadow: u32,
    pub quirk_addfb_prefer_xbgr_30bpp: bool,
    pub quirk_addfb_prefer_host_byte_order: bool,
    pub async_page_flip: bool,
    pub fb_modifiers_not_supported: bool,
    pub normalize_zpos: bool,
    pub modifiers_property: *mut DrmProperty,
    pub async_modifiers_property: *mut DrmProperty,
    pub size_hints_property: *mut DrmProperty,
    pub cursor_width: u32,
    pub cursor_height: u32,
    pub suspend_state: *mut DrmAtomicCommit,
    pub helper_private: *mut DrmModeConfigHelperFuncs,
}

const _: () = assert!(size_of::<DrmModeConfigFuncs>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, fb_create) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, get_format_info) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, mode_valid) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, atomic_check) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, atomic_commit) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, atomic_state_alloc) == 40);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, atomic_state_clear) == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeConfigFuncs, atomic_state_free) == 56);

const _: () = assert!(size_of::<Mutex>() == 24);

const _: () = assert!(size_of::<DrmModesetLock>() == 48);

const _: () = assert!(size_of::<Mutex>() == 24);

const _: () = assert!(size_of::<Mutex>() == 24);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<Spinlock>() == 4);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<LlistHead>() == 8);

const _: () = assert!(size_of::<WorkStruct>() == 32);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<Spinlock>() == 4);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<ListHead>() == 16);

const _: () = assert!(size_of::<DelayedWork>() == 88);

const _: () = assert!(size_of::<Mutex>() == 24);

const _: () = assert!(size_of::<ListHead>() == 16);
