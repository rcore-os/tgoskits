// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_mode_config.h`

use core::mem::{align_of, size_of};

use drm_kapi::{
    idr::{Ida, Idr},
    types::{DelayedWork, ListHead, LlistHead, Mutex, Spinlock, WorkStruct},
};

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
/// Device-level modeset validation, framebuffer and atomic commit callbacks.
pub struct DrmModeConfigFuncs {
    /// Create a framebuffer for validated format metadata and `DrmModeFbCmd2`;
    /// returns a new framebuffer or an error pointer.
    pub fb_create: Option<
        unsafe extern "C" fn(
            *mut DrmDevice,
            *mut DrmFile,
            *mut DrmFormatInfo,
            *mut DrmModeFbCmd2,
        ) -> *mut DrmFramebuffer,
    >,
    /// Return custom format metadata for a fourcc and modifier pair, or null.
    pub get_format_info: Option<unsafe extern "C" fn(u32, u64) -> *mut DrmFormatInfo>,
    /// Validate a display mode against device-wide limits.
    pub mode_valid:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmDisplayMode) -> DrmModeStatus>,
    /// Validate an atomic commit; returns zero or a negative errno such as `-EINVAL`
    /// or `-EDEADLK`.
    pub atomic_check: Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmAtomicCommit) -> i32>,
    /// Commit an atomic update; the boolean selects nonblocking behavior and the
    /// callback returns zero or a negative errno.
    pub atomic_commit:
        Option<unsafe extern "C" fn(*mut DrmDevice, *mut DrmAtomicCommit, bool) -> i32>,
    /// Allocate a driver-subclassed atomic state, or return null on allocation failure.
    pub atomic_state_alloc: Option<unsafe extern "C" fn(*mut DrmDevice) -> *mut DrmAtomicCommit>,
    /// Clear driver-private atomic state after lock backoff or before reuse.
    pub atomic_state_clear: Option<unsafe extern "C" fn(*mut DrmAtomicCommit)>,
    /// Release an atomic state allocated by `atomic_state_alloc`.
    pub atomic_state_free: Option<unsafe extern "C" fn(*mut DrmAtomicCommit)>,
}

#[repr(C, align(8))]
/// Global modeset topology, object registry and standard property state for a device.
pub struct DrmModeConfig {
    /// Global modeset mutex protecting `acquire_ctx` and coarse-grained modeset state.
    pub mutex: Mutex,
    /// Modeset lock protecting connector state and connector routing.
    pub connection_mutex: DrmModesetLock,
    /// Implicit acquire context used by legacy ioctls while `mutex` is held, or null.
    pub acquire_ctx: *mut DrmModesetAcquireCtx,
    /// Mutex protecting ID allocation in `object_idr` and `tile_idr`.
    pub idr_mutex: Mutex,
    /// IDR mapping all KMS object IDs to their mode objects.
    pub object_idr: Idr,
    /// IDR mapping tiled-display IDs to tile group objects.
    pub tile_idr: Idr,
    /// Mutex protecting `fb_list` and `num_fb`.
    pub fb_lock: Mutex,
    /// Number of framebuffers currently in `fb_list`.
    pub num_fb: i32,
    /// List of all framebuffers registered on the device.
    pub fb_list: ListHead,
    /// Spinlock protecting `num_connector`, `connector_list` and `connector_free_list`.
    pub connector_list_lock: Spinlock,
    /// Number of connectors registered on the device.
    pub num_connector: i32,
    /// ID allocator assigning connector indices.
    pub connector_ida: Ida,
    /// List of registered connectors linked through `DrmConnector::head`.
    pub connector_list: ListHead,
    /// Lockless list of connectors awaiting deferred release.
    pub connector_free_list: LlistHead,
    /// Work item draining `connector_free_list`.
    pub connector_free_work: WorkStruct,
    /// Number of encoders registered on the device.
    pub num_encoder: i32,
    /// List of encoders linked through `DrmEncoder::head`.
    pub encoder_list: ListHead,
    /// Total number of planes registered on the device.
    pub num_total_plane: i32,
    /// List of planes linked through `DrmPlane::head`.
    pub plane_list: ListHead,
    /// Spinlock serializing panic-time access to display state.
    pub panic_lock: Spinlock,
    /// Number of color-operation objects registered on the device.
    pub num_colorop: i32,
    /// List of color-operation objects attached to the device.
    pub colorop_list: ListHead,
    /// Number of CRTCs registered on the device.
    pub num_crtc: i32,
    /// List of CRTCs linked through `DrmCrtc::head`.
    pub crtc_list: ListHead,
    /// List of all DRM properties owned by the device.
    pub property_list: ListHead,
    /// List of private atomic objects owned by the device.
    pub privobj_list: ListHead,
    /// Minimum supported framebuffer width in pixels.
    pub min_width: u32,
    /// Minimum supported framebuffer height in lines.
    pub min_height: u32,
    /// Maximum supported framebuffer width in pixels.
    pub max_width: u32,
    /// Maximum supported framebuffer height in lines.
    pub max_height: u32,
    /// Device-level modeset and atomic callback table.
    pub funcs: *mut DrmModeConfigFuncs,
    /// Whether connector output polling is initialized and enabled.
    pub poll_enabled: bool,
    /// Whether output polling work is currently scheduled or running.
    pub poll_running: bool,
    /// Whether connector hotplug events are delayed until polling runs.
    pub delayed_event: bool,
    /// Delayed work item that polls connector connection status.
    pub output_poll_work: DelayedWork,
    /// Mutex protecting property blobs and file blob lists.
    pub blob_lock: Mutex,
    /// List of all property blobs registered on the device.
    pub property_blob_list: ListHead,
    /// `EDID` blob property exposing the connected sink's EDID.
    pub edid_property: *mut DrmProperty,
    /// `DPMS` enum property controlling legacy connector power state.
    pub dpms_property: *mut DrmProperty,
    /// Immutable `PATH` blob property holding an MST path.
    pub path_property: *mut DrmProperty,
    /// Immutable `TILE` blob property describing tiled display geometry.
    pub tile_property: *mut DrmProperty,
    /// Immutable `panel_type` enum property (`unknown` or `OLED`).
    pub panel_type_property: *mut DrmProperty,
    /// `link-status` enum property (`Good` or `Bad`).
    pub link_status_property: *mut DrmProperty,
    /// `type` enum property identifying overlay, primary or cursor planes.
    pub plane_type_property: *mut DrmProperty,
    /// Atomic plane `SRC_X` source offset in 16.16 fixed-point pixels.
    pub prop_src_x: *mut DrmProperty,
    /// Atomic plane `SRC_Y` source offset in 16.16 fixed-point lines.
    pub prop_src_y: *mut DrmProperty,
    /// Atomic plane `SRC_W` source width in 16.16 fixed-point pixels.
    pub prop_src_w: *mut DrmProperty,
    /// Atomic plane `SRC_H` source height in 16.16 fixed-point lines.
    pub prop_src_h: *mut DrmProperty,
    /// Atomic plane `CRTC_X` destination left edge in signed pixels.
    pub prop_crtc_x: *mut DrmProperty,
    /// Atomic plane `CRTC_Y` destination top edge in signed pixels.
    pub prop_crtc_y: *mut DrmProperty,
    /// Atomic plane `CRTC_W` destination width in pixels.
    pub prop_crtc_w: *mut DrmProperty,
    /// Atomic plane `CRTC_H` destination height in lines.
    pub prop_crtc_h: *mut DrmProperty,
    /// Atomic plane `FB_ID` object property selecting the framebuffer.
    pub prop_fb_id: *mut DrmProperty,
    /// Atomic plane `IN_FENCE_FD` sync-file descriptor, with `-1` meaning none.
    pub prop_in_fence_fd: *mut DrmProperty,
    /// Atomic CRTC `OUT_FENCE_PTR` user pointer receiving an output fence descriptor.
    pub prop_out_fence_ptr: *mut DrmProperty,
    /// Atomic plane `CRTC_ID` object property selecting the target CRTC.
    pub prop_crtc_id: *mut DrmProperty,
    /// Atomic plane `FB_DAMAGE_CLIPS` blob containing `DrmClipRect` entries.
    pub prop_fb_damage_clips: *mut DrmProperty,
    /// Atomic CRTC `ACTIVE` boolean property implementing DPMS on/off.
    pub prop_active: *mut DrmProperty,
    /// Atomic CRTC `MODE_ID` blob property; zero disables the CRTC.
    pub prop_mode_id: *mut DrmProperty,
    /// Atomic CRTC `VRR_ENABLED` boolean property requesting variable refresh.
    pub prop_vrr_enabled: *mut DrmProperty,
    /// Immutable DVI-I subconnector type enum property.
    pub dvi_i_subconnector_property: *mut DrmProperty,
    /// Writable DVI-I subconnector selection enum property.
    pub dvi_i_select_subconnector_property: *mut DrmProperty,
    /// DisplayPort downstream subconnector type enum property.
    pub dp_subconnector_property: *mut DrmProperty,
    /// Immutable TV connector type enum property.
    pub tv_subconnector_property: *mut DrmProperty,
    /// Writable TV connector type selection enum property.
    pub tv_select_subconnector_property: *mut DrmProperty,
    /// Legacy `mode` enum property for connector-specific TV modes.
    pub legacy_tv_mode_property: *mut DrmProperty,
    /// `TV mode` enum property selecting NTSC, PAL, SECAM and related standards.
    pub tv_mode_property: *mut DrmProperty,
    /// TV left overscan margin in pixels.
    pub tv_left_margin_property: *mut DrmProperty,
    /// TV right overscan margin in pixels.
    pub tv_right_margin_property: *mut DrmProperty,
    /// TV top overscan margin in pixels.
    pub tv_top_margin_property: *mut DrmProperty,
    /// TV bottom overscan margin in pixels.
    pub tv_bottom_margin_property: *mut DrmProperty,
    /// TV brightness control property.
    pub tv_brightness_property: *mut DrmProperty,
    /// TV contrast control property.
    pub tv_contrast_property: *mut DrmProperty,
    /// TV flicker-reduction control property.
    pub tv_flicker_reduction_property: *mut DrmProperty,
    /// TV overscan control property.
    pub tv_overscan_property: *mut DrmProperty,
    /// TV saturation control property.
    pub tv_saturation_property: *mut DrmProperty,
    /// TV hue control property.
    pub tv_hue_property: *mut DrmProperty,
    /// Connector upscaling-mode enum property.
    pub scaling_mode_property: *mut DrmProperty,
    /// HDMI infoframe aspect-ratio enum property.
    pub aspect_ratio_property: *mut DrmProperty,
    /// HDMI infoframe content-type enum property.
    pub content_type_property: *mut DrmProperty,
    /// `DEGAMMA_LUT` blob property converting input colors to linear space.
    pub degamma_lut_property: *mut DrmProperty,
    /// Immutable `DEGAMMA_LUT_SIZE` property reporting supported LUT entries.
    pub degamma_lut_size_property: *mut DrmProperty,
    /// `CTM` blob property holding a 3x3 color transformation matrix.
    pub ctm_property: *mut DrmProperty,
    /// `GAMMA_LUT` blob property converting colors to display gamma space.
    pub gamma_lut_property: *mut DrmProperty,
    /// Immutable `GAMMA_LUT_SIZE` property reporting supported LUT entries.
    pub gamma_lut_size_property: *mut DrmProperty,
    /// CRTC background color range property using 64-bit ARGB with 16-bit channels.
    pub background_color_property: *mut DrmProperty,
    /// Immutable `suggested X` hint in pixels for connector placement.
    pub suggested_x_property: *mut DrmProperty,
    /// Immutable `suggested Y` hint in pixels for connector placement.
    pub suggested_y_property: *mut DrmProperty,
    /// Immutable `non-desktop` boolean hint that console output should avoid this connector.
    pub non_desktop_property: *mut DrmProperty,
    /// Immutable enum property describing physical panel orientation.
    pub panel_orientation_property: *mut DrmProperty,
    /// Writeback connector `FB_ID` object property selecting the output framebuffer.
    pub writeback_fb_id_property: *mut DrmProperty,
    /// Immutable writeback blob listing supported pixel formats.
    pub writeback_pixel_formats_property: *mut DrmProperty,
    /// Writeback user pointer receiving an output fence descriptor.
    pub writeback_out_fence_ptr_property: *mut DrmProperty,
    /// Connector blob property carrying HDR output metadata from userspace.
    pub hdr_output_metadata_property: *mut DrmProperty,
    /// Connector enum property selecting content protection (for example HDCP).
    pub content_protection_property: *mut DrmProperty,
    /// Connector enum property selecting the HDCP content type.
    pub hdcp_content_type_property: *mut DrmProperty,
    /// Preferred RGB color depth for fbdev and dumb-buffer helpers.
    pub preferred_depth: u32,
    /// Hint to userspace whether shadow-framebuffer rendering is preferred.
    pub prefer_shadow: u32,
    /// Map legacy 30-bit XRGB2101010 requests to XBGR2101010.
    pub quirk_addfb_prefer_xbgr_30bpp: bool,
    /// Map legacy ADDFB formats to host-byte-order variants.
    pub quirk_addfb_prefer_host_byte_order: bool,
    /// Whether the primary plane supports asynchronous page flips.
    pub async_page_flip: bool,
    /// Whether framebuffer modifiers are unsupported and must be rejected.
    pub fb_modifiers_not_supported: bool,
    /// Whether atomic checks normalize plane z-order values per CRTC.
    pub normalize_zpos: bool,
    /// `IN_FORMATS` blob property listing supported format and modifier pairs.
    pub modifiers_property: *mut DrmProperty,
    /// `IN_FORMATS_ASYNC` blob property listing async-supported format/modifier pairs.
    pub async_modifiers_property: *mut DrmProperty,
    /// Immutable `SIZE_HINTS` blob property for cursor plane size hints.
    pub size_hints_property: *mut DrmProperty,
    /// Hint to userspace for maximum cursor width in pixels.
    pub cursor_width: u32,
    /// Hint to userspace for maximum cursor height in pixels.
    pub cursor_height: u32,
    /// Atomic state saved across system suspend and restored on resume, or null.
    pub suspend_state: *mut DrmAtomicCommit,
    /// Device-level modeset helper callback table.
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
const _: () = assert!(size_of::<DrmModeConfig>() == 1104);
const _: () = assert!(align_of::<DrmModeConfig>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, mutex) == 0);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, connection_mutex) == 24);
const _: () = assert!(size_of::<DrmModesetLock>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, acquire_ctx) == 72);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, idr_mutex) == 80);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, object_idr) == 104);
const _: () = assert!(size_of::<Idr>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tile_idr) == 128);
const _: () = assert!(size_of::<Idr>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, fb_lock) == 152);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, num_fb) == 176);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, fb_list) == 184);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, connector_list_lock) == 200);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, num_connector) == 204);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, connector_ida) == 208);
const _: () = assert!(size_of::<Ida>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, connector_list) == 224);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, connector_free_list) == 240);
const _: () = assert!(size_of::<LlistHead>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, connector_free_work) == 248);
const _: () = assert!(size_of::<WorkStruct>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, num_encoder) == 280);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, encoder_list) == 288);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, num_total_plane) == 304);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, plane_list) == 312);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, panic_lock) == 328);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, num_colorop) == 332);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, colorop_list) == 336);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, num_crtc) == 352);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, crtc_list) == 360);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, property_list) == 376);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, privobj_list) == 392);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, min_width) == 408);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, min_height) == 412);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, max_width) == 416);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, max_height) == 420);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, funcs) == 424);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, poll_enabled) == 432);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, poll_running) == 433);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, delayed_event) == 434);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, output_poll_work) == 440);
const _: () = assert!(size_of::<DelayedWork>() == 88);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, blob_lock) == 528);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, property_blob_list) == 552);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, edid_property) == 568);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, dpms_property) == 576);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, path_property) == 584);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tile_property) == 592);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, panel_type_property) == 600);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, link_status_property) == 608);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, plane_type_property) == 616);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_src_x) == 624);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_src_y) == 632);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_src_w) == 640);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_src_h) == 648);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_crtc_x) == 656);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_crtc_y) == 664);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_crtc_w) == 672);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_crtc_h) == 680);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_fb_id) == 688);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_in_fence_fd) == 696);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_out_fence_ptr) == 704);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_crtc_id) == 712);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_fb_damage_clips) == 720);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_active) == 728);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_mode_id) == 736);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prop_vrr_enabled) == 744);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, dvi_i_subconnector_property) == 752);
const _: () =
    assert!(core::mem::offset_of!(DrmModeConfig, dvi_i_select_subconnector_property) == 760);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, dp_subconnector_property) == 768);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_subconnector_property) == 776);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_select_subconnector_property) == 784);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, legacy_tv_mode_property) == 792);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_mode_property) == 800);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_left_margin_property) == 808);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_right_margin_property) == 816);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_top_margin_property) == 824);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_bottom_margin_property) == 832);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_brightness_property) == 840);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_contrast_property) == 848);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_flicker_reduction_property) == 856);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_overscan_property) == 864);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_saturation_property) == 872);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, tv_hue_property) == 880);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, scaling_mode_property) == 888);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, aspect_ratio_property) == 896);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, content_type_property) == 904);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, degamma_lut_property) == 912);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, degamma_lut_size_property) == 920);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, ctm_property) == 928);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, gamma_lut_property) == 936);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, gamma_lut_size_property) == 944);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, background_color_property) == 952);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, suggested_x_property) == 960);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, suggested_y_property) == 968);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, non_desktop_property) == 976);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, panel_orientation_property) == 984);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, writeback_fb_id_property) == 992);
const _: () =
    assert!(core::mem::offset_of!(DrmModeConfig, writeback_pixel_formats_property) == 1000);
const _: () =
    assert!(core::mem::offset_of!(DrmModeConfig, writeback_out_fence_ptr_property) == 1008);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, hdr_output_metadata_property) == 1016);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, content_protection_property) == 1024);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, hdcp_content_type_property) == 1032);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, preferred_depth) == 1040);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, prefer_shadow) == 1044);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, quirk_addfb_prefer_xbgr_30bpp) == 1048);
const _: () =
    assert!(core::mem::offset_of!(DrmModeConfig, quirk_addfb_prefer_host_byte_order) == 1049);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, async_page_flip) == 1050);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, fb_modifiers_not_supported) == 1051);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, normalize_zpos) == 1052);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, modifiers_property) == 1056);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, async_modifiers_property) == 1064);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, size_hints_property) == 1072);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, cursor_width) == 1080);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, cursor_height) == 1084);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, suspend_state) == 1088);
const _: () = assert!(core::mem::offset_of!(DrmModeConfig, helper_private) == 1096);
