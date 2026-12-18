// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_plane.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::{DmaFence, ListHead};

use crate::{
    drm_atomic_types::{DrmAtomicCommit, DrmCrtcCommit},
    drm_color_mgmt_types::{DrmColorEncoding, DrmColorRange},
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_framebuffer_types::DrmFramebuffer,
    drm_mode_object_types::{DrmModeObject, DrmObjectProperties},
    drm_modeset_helper_vtables_types::DrmPlaneHelperFuncs,
    drm_modeset_lock_types::{DrmModesetAcquireCtx, DrmModesetLock},
    drm_print_types::DrmPrinter,
    drm_property_types::{DrmProperty, DrmPropertyBlob},
    drm_rect_types::DrmRect,
    kmsg_dump_types::KmsgDumper,
};

#[repr(C)]
/// Atomic state for a plane's assignment, rectangle, blending and color properties.
pub struct DrmPlaneState {
    /// Plane that owns this state.
    pub plane: *mut DrmPlane,
    /// CRTC currently displaying the plane, or null when the plane is disabled.
    pub crtc: *mut DrmCrtc,
    /// Framebuffer currently displayed by the plane, or null when disabled.
    pub fb: *mut DrmFramebuffer,
    /// DMA fence that must signal before scanout, or null.
    pub fence: *mut DmaFence,
    /// Destination left edge in CRTC pixels.
    pub crtc_x: i32,
    /// Destination top edge in CRTC pixels.
    pub crtc_y: i32,
    /// Destination width in CRTC pixels.
    pub crtc_w: u32,
    /// Destination height in CRTC lines.
    pub crtc_h: u32,
    /// Source left edge in 16.16 fixed-point framebuffer pixels.
    pub src_x: u32,
    /// Source top edge in 16.16 fixed-point framebuffer lines.
    pub src_y: u32,
    /// Source height in 16.16 fixed-point framebuffer lines.
    pub src_h: u32,
    /// Source width in 16.16 fixed-point framebuffer pixels.
    pub src_w: u32,
    /// Cursor hotspot X offset in source pixels.
    pub hotspot_x: i32,
    /// Cursor hotspot Y offset in source lines.
    pub hotspot_y: i32,
    /// Plane opacity from transparent (`0`) to opaque (`0xffff`).
    pub alpha: u16,
    /// Pixel blend mode (`DRM_MODE_BLEND_*`).
    pub pixel_blend_mode: u16,
    /// Rotation and reflection bitmask (`DRM_MODE_ROTATE_*`, `DRM_MODE_REFLECT_*`).
    pub rotation: u32,
    /// User-requested z-order value.
    pub zpos: u32,
    /// Normalized z-order assigned within the owning CRTC.
    pub normalized_zpos: u32,
    /// YCbCr encoding standard for the plane.
    pub color_encoding: DrmColorEncoding,
    /// YCbCr quantization range for the plane.
    pub color_range: DrmColorRange,
    /// Blob containing damage clips for this update, or null.
    pub fb_damage_clips: *mut DrmPropertyBlob,
    /// Whether damage clips should be ignored and the full plane updated.
    pub ignore_damage_clips: bool,
    /// Clipped source rectangle in 16.16 fixed-point framebuffer coordinates.
    pub src: DrmRect,
    /// Clipped destination rectangle in integer CRTC pixels.
    pub dst: DrmRect,
    /// Whether any part of the source remains visible after clipping.
    pub visible: bool,
    /// Selected scaling filter for the update.
    pub scaling_filter: DrmScalingFilter,
    /// Opaque color pipeline object selected for the plane, or null for bypass.
    pub color_pipeline: *mut c_void,
    /// CRTC commit associated with this plane state, or null before commit.
    pub commit: *mut DrmCrtcCommit,
    /// Atomic commit state that owns this plane state, or null when standalone.
    pub state: *mut DrmAtomicCommit,
    /// bit-fields color_mgmt_changed:1
    pub _bitfields_176: [u8; 1],
}

impl DrmPlaneState {
    #[inline]
    /// Returns whether color-management properties changed in this plane state.
    pub fn color_mgmt_changed(&self) -> bool {
        (self._bitfields_176[0] & 1) != 0
    }

    #[inline]
    /// Sets whether color-management properties changed in this plane state.
    pub fn set_color_mgmt_changed(&mut self, val: bool) {
        if val {
            self._bitfields_176[0] |= 1;
        } else {
            self._bitfields_176[0] &= !1;
        }
    }
}

/// Legacy plane-update callback; coordinates follow the DRM UAPI units.
pub type DrmPlaneUpdate = unsafe extern "C" fn(
    *mut DrmPlane,
    *mut DrmCrtc,
    *mut DrmFramebuffer,
    i32,
    i32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut DrmModesetAcquireCtx,
) -> i32;

#[repr(C)]
/// Driver callbacks for a DRM plane.
pub struct DrmPlaneFuncs {
    /// Legacy plane update callback using DRM UAPI coordinates; returns zero or
    /// a negative errno.
    pub update_plane: Option<DrmPlaneUpdate>,
    /// Legacy plane disable callback; returns zero or a negative errno.
    pub disable_plane:
        Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmModesetAcquireCtx) -> i32>,
    /// Release driver resources when the plane is destroyed.
    pub destroy: Option<unsafe extern "C" fn(*mut DrmPlane)>,
    /// Reset driver-owned plane state during initialization.
    pub reset: Option<unsafe extern "C" fn(*mut DrmPlane)>,
    /// Apply a legacy plane property; returns zero or a negative errno.
    pub set_property: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmProperty, u64) -> i32>,
    /// Duplicate the current plane state for atomic commit; returns allocated state
    /// or null on failure.
    pub atomic_duplicate_state: Option<unsafe extern "C" fn(*mut DrmPlane) -> *mut DrmPlaneState>,
    /// Destroy a plane state previously returned by `atomic_duplicate_state`.
    pub atomic_destroy_state: Option<unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState)>,
    /// Apply a driver-specific atomic property; returns zero or a negative errno.
    pub atomic_set_property: Option<
        unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState, *mut DrmProperty, u64) -> i32,
    >,
    /// Read a driver-specific atomic property; writes the value and returns zero or
    /// a negative errno.
    pub atomic_get_property: Option<
        unsafe extern "C" fn(*mut DrmPlane, *mut DrmPlaneState, *mut DrmProperty, *mut u64) -> i32,
    >,
    /// Register the plane late after device registration; returns zero or a negative errno.
    pub late_register: Option<unsafe extern "C" fn(*mut DrmPlane) -> i32>,
    /// Unregister the plane before device teardown.
    pub early_unregister: Option<unsafe extern "C" fn(*mut DrmPlane)>,
    /// Print driver-specific plane state to the supplied printer.
    pub atomic_print_state: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut DrmPlaneState)>,
    /// Return whether the plane supports a format and modifier pair.
    pub format_mod_supported: Option<unsafe extern "C" fn(*mut DrmPlane, u32, u64) -> bool>,
    /// Return whether asynchronous updates support a format and modifier pair.
    pub format_mod_supported_async: Option<unsafe extern "C" fn(*mut DrmPlane, u32, u64) -> bool>,
}

#[repr(C, align(8))]
/// A hardware scanout plane that can be composed onto a CRTC.
pub struct DrmPlane {
    /// DRM device that owns this plane.
    pub dev: *mut DrmDevice,
    /// List node linking this plane into `mode_config.plane_list`.
    pub head: ListHead,
    /// NUL-terminated human-readable plane name.
    pub name: *mut c_char,
    /// Modeset lock serializing plane state changes.
    pub mutex: DrmModesetLock,
    /// Base mode object carrying the userspace ID, properties and refcount.
    pub base: DrmModeObject,
    /// Bitmask of CRTC indices that this plane can drive.
    pub possible_crtcs: u32,
    /// Array of supported fourcc format codes.
    pub format_types: *mut u32,
    /// Number of entries in `format_types`.
    pub format_count: u32,
    /// Whether `format_types` is the core fallback list rather than driver data.
    pub format_default: bool,
    /// Array of supported DRM format modifiers.
    pub modifiers: *mut u64,
    /// Number of entries in `modifiers`.
    pub modifier_count: u32,
    /// CRTC currently using this plane, or null.
    pub crtc: *mut DrmCrtc,
    /// Framebuffer currently bound to this plane, or null.
    pub fb: *mut DrmFramebuffer,
    /// Previous framebuffer retained during a legacy update, or null.
    pub old_fb: *mut DrmFramebuffer,
    /// Driver callback table for this plane.
    pub funcs: *mut DrmPlaneFuncs,
    /// Attached property descriptors and current values.
    pub properties: DrmObjectProperties,
    /// Plane classification (`DrmPlaneType`).
    pub r#type: DrmPlaneType,
    /// Zero-based index of this plane within the DRM device.
    pub index: u32,
    /// Modeset helper callback table for this plane.
    pub helper_private: *mut DrmPlaneHelperFuncs,
    /// Current atomic state for this plane.
    pub state: *mut DrmPlaneState,
    /// ALPHA range property, or null when unsupported.
    pub alpha_property: *mut DrmProperty,
    /// ZPOS range property, or null when unsupported.
    pub zpos_property: *mut DrmProperty,
    /// ROTATION bitmask property, or null when unsupported.
    pub rotation_property: *mut DrmProperty,
    /// Pixel blend mode enum property, or null when unsupported.
    pub blend_mode_property: *mut DrmProperty,
    /// COLOR_ENCODING enum property, or null when unsupported.
    pub color_encoding_property: *mut DrmProperty,
    /// COLOR_RANGE enum property, or null when unsupported.
    pub color_range_property: *mut DrmProperty,
    /// COLOR_PIPELINE enum property, or null when unsupported.
    pub color_pipeline_property: *mut DrmProperty,
    /// SCALING_FILTER enum property, or null when unsupported.
    pub scaling_filter_property: *mut DrmProperty,
    /// HOTSPOT_X signed range property for cursor planes, or null.
    pub hotspot_x_property: *mut DrmProperty,
    /// HOTSPOT_Y signed range property for cursor planes, or null.
    pub hotspot_y_property: *mut DrmProperty,
    /// Panic-time kernel-log dumper that emits this plane's state.
    pub kmsg_panic: KmsgDumper,
}

/// Scaling algorithm selector stored in plane and CRTC state.
pub type DrmScalingFilter = u32;
/// Use the hardware or driver default scaling filter.
pub const DRM_SCALING_FILTER_DEFAULT: DrmScalingFilter = 0;
/// Use nearest-neighbor (point) scaling.
pub const DRM_SCALING_FILTER_NEAREST_NEIGHBOR: DrmScalingFilter = 1;

/// Classifies a DRM plane's role in the display pipeline.
pub type DrmPlaneType = u32;
/// Overlay plane composited above another plane.
pub const DRM_PLANE_TYPE_OVERLAY: DrmPlaneType = 0;
/// Primary plane providing the CRTC's main scanout surface.
pub const DRM_PLANE_TYPE_PRIMARY: DrmPlaneType = 1;
/// Hardware cursor plane with hotspot support.
pub const DRM_PLANE_TYPE_CURSOR: DrmPlaneType = 2;

const _: () = assert!(size_of::<DrmPlaneState>() == 184);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, plane) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, crtc) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, fb) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, fence) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, crtc_x) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, crtc_y) == 36);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, crtc_w) == 40);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, crtc_h) == 44);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, src_x) == 48);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, src_y) == 52);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, src_h) == 56);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, src_w) == 60);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, hotspot_x) == 64);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, hotspot_y) == 68);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, alpha) == 72);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, pixel_blend_mode) == 74);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, rotation) == 76);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, zpos) == 80);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, normalized_zpos) == 84);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, color_encoding) == 88);
const _: () = assert!(size_of::<DrmColorEncoding>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, color_range) == 92);
const _: () = assert!(size_of::<DrmColorRange>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, fb_damage_clips) == 96);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, ignore_damage_clips) == 104);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, src) == 108);
const _: () = assert!(size_of::<DrmRect>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, dst) == 124);
const _: () = assert!(size_of::<DrmRect>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, visible) == 140);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, scaling_filter) == 144);
const _: () = assert!(size_of::<DrmScalingFilter>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, color_pipeline) == 152);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, commit) == 160);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, state) == 168);
const _: () = assert!(core::mem::offset_of!(DrmPlaneState, _bitfields_176) == 176);
const _: () = assert!(size_of::<DrmPlaneFuncs>() == 112);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, update_plane) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, disable_plane) == 8);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, destroy) == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, reset) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, set_property) == 32);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, atomic_duplicate_state) == 40);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, atomic_destroy_state) == 48);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, atomic_set_property) == 56);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, atomic_get_property) == 64);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, late_register) == 72);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, early_unregister) == 80);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, atomic_print_state) == 88);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, format_mod_supported) == 96);
const _: () = assert!(core::mem::offset_of!(DrmPlaneFuncs, format_mod_supported_async) == 104);
const _: () = assert!(size_of::<DrmPlane>() == 1352);
const _: () = assert!(align_of::<DrmPlane>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmPlane, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPlane, head) == 8);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmPlane, name) == 24);
const _: () = assert!(core::mem::offset_of!(DrmPlane, mutex) == 32);
const _: () = assert!(size_of::<DrmModesetLock>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmPlane, base) == 80);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmPlane, possible_crtcs) == 112);
const _: () = assert!(core::mem::offset_of!(DrmPlane, format_types) == 120);
const _: () = assert!(core::mem::offset_of!(DrmPlane, format_count) == 128);
const _: () = assert!(core::mem::offset_of!(DrmPlane, format_default) == 132);
const _: () = assert!(core::mem::offset_of!(DrmPlane, modifiers) == 136);
const _: () = assert!(core::mem::offset_of!(DrmPlane, modifier_count) == 144);
const _: () = assert!(core::mem::offset_of!(DrmPlane, crtc) == 152);
const _: () = assert!(core::mem::offset_of!(DrmPlane, fb) == 160);
const _: () = assert!(core::mem::offset_of!(DrmPlane, old_fb) == 168);
const _: () = assert!(core::mem::offset_of!(DrmPlane, funcs) == 176);
const _: () = assert!(core::mem::offset_of!(DrmPlane, properties) == 184);
const _: () = assert!(size_of::<DrmObjectProperties>() == 1032);
const _: () = assert!(core::mem::offset_of!(DrmPlane, r#type) == 1216);
const _: () = assert!(size_of::<DrmPlaneType>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmPlane, index) == 1220);
const _: () = assert!(core::mem::offset_of!(DrmPlane, helper_private) == 1224);
const _: () = assert!(core::mem::offset_of!(DrmPlane, state) == 1232);
const _: () = assert!(core::mem::offset_of!(DrmPlane, alpha_property) == 1240);
const _: () = assert!(core::mem::offset_of!(DrmPlane, zpos_property) == 1248);
const _: () = assert!(core::mem::offset_of!(DrmPlane, rotation_property) == 1256);
const _: () = assert!(core::mem::offset_of!(DrmPlane, blend_mode_property) == 1264);
const _: () = assert!(core::mem::offset_of!(DrmPlane, color_encoding_property) == 1272);
const _: () = assert!(core::mem::offset_of!(DrmPlane, color_range_property) == 1280);
const _: () = assert!(core::mem::offset_of!(DrmPlane, color_pipeline_property) == 1288);
const _: () = assert!(core::mem::offset_of!(DrmPlane, scaling_filter_property) == 1296);
const _: () = assert!(core::mem::offset_of!(DrmPlane, hotspot_x_property) == 1304);
const _: () = assert!(core::mem::offset_of!(DrmPlane, hotspot_y_property) == 1312);
const _: () = assert!(core::mem::offset_of!(DrmPlane, kmsg_panic) == 1320);
const _: () = assert!(size_of::<KmsgDumper>() == 32);
