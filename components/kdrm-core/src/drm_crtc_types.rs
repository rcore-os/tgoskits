// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_crtc.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::{ListHead, Spinlock};

use crate::{
    drm_atomic_types::{DrmAtomicCommit, DrmCrtcCommit},
    drm_connector_types::DrmConnector,
    drm_debugfs_crc_types::DrmCrtcCrc,
    drm_device_types::DrmDevice,
    drm_file_types::DrmFile,
    drm_framebuffer_types::DrmFramebuffer,
    drm_mode_object_types::{DrmModeObject, DrmObjectProperties},
    drm_modes_types::DrmDisplayMode,
    drm_modeset_helper_vtables_types::DrmCrtcHelperFuncs,
    drm_modeset_lock_types::{DrmModesetAcquireCtx, DrmModesetLock},
    drm_plane_types::{DrmPlane, DrmScalingFilter},
    drm_print_types::DrmPrinter,
    drm_property_types::{DrmProperty, DrmPropertyBlob},
    drm_vblank_types::DrmPendingVblankEvent,
};

#[repr(C)]
/// Atomic state for a CRTC's mode, enabled planes and color management.
pub struct DrmCrtcState {
    /// CRTC that owns this state.
    pub crtc: *mut DrmCrtc,
    /// Whether the CRTC pipeline should be enabled for a mode.
    pub enable: bool,
    /// Whether the CRTC is actively displaying output.
    pub active: bool,
    /// bit-fields planes_changed:1, mode_changed:1, active_changed:1, connectors_changed:1, zpos_changed:1, color_mgmt_changed:1
    pub _bitfields_10: [u8; 1],
    /// Whether the CRTC lacks vblank support and helpers must send fake vblank events.
    pub no_vblank: bool,
    /// Bitmask of plane indices assigned to this CRTC.
    pub plane_mask: u32,
    /// Bitmask of connector indices attached to this CRTC.
    pub connector_mask: u32,
    /// Bitmask of encoder indices driving this CRTC.
    pub encoder_mask: u32,
    /// Display timing after CRTC and encoder fixup.
    pub adjusted_mode: DrmDisplayMode,
    /// Display timing requested by userspace.
    pub mode: DrmDisplayMode,
    /// Blob containing the serialized `mode` exposed through `MODE_ID`.
    pub mode_blob: *mut DrmPropertyBlob,
    /// Degamma lookup-table blob, or null.
    pub degamma_lut: *mut DrmPropertyBlob,
    /// Color transformation matrix blob, or null.
    pub ctm: *mut DrmPropertyBlob,
    /// Gamma lookup-table blob, or null.
    pub gamma_lut: *mut DrmPropertyBlob,
    /// 64-bit ARGB background color with 16 bits per channel.
    pub background_color: u64,
    /// Target vblank count for a page flip, or zero for the next vblank.
    pub target_vblank: u32,
    /// Whether an asynchronous page flip was requested.
    pub async_flip: bool,
    /// Whether variable refresh rate is requested for this CRTC.
    pub vrr_enabled: bool,
    /// Whether panel self-refresh is active for this CRTC.
    pub self_refresh_active: bool,
    /// Scaling filter selected for this CRTC.
    pub scaling_filter: DrmScalingFilter,
    /// Sharpness strength from zero through 255.
    pub sharpness_strength: u8,
    /// Pending vblank or page-flip event to deliver on completion, or null.
    pub event: *mut DrmPendingVblankEvent,
    /// Commit tracking object for this update, or null.
    pub commit: *mut DrmCrtcCommit,
    /// Atomic commit that owns this state, or null when installed on the CRTC.
    pub state: *mut DrmAtomicCommit,
}

impl DrmCrtcState {
    #[inline]
    /// Returns whether the set of planes assigned to the CRTC changed.
    pub fn planes_changed(&self) -> bool {
        (self._bitfields_10[0] & 1) != 0
    }

    #[inline]
    /// Sets whether the set of planes assigned to the CRTC changed.
    pub fn set_planes_changed(&mut self, val: bool) {
        if val {
            self._bitfields_10[0] |= 1;
        } else {
            self._bitfields_10[0] &= !1;
        }
    }

    #[inline]
    /// Returns whether the CRTC mode or enable state changed.
    pub fn mode_changed(&self) -> bool {
        (self._bitfields_10[0] & (1 << 1)) != 0
    }

    #[inline]
    /// Sets whether the CRTC mode or enable state changed.
    pub fn set_mode_changed(&mut self, val: bool) {
        if val {
            self._bitfields_10[0] |= 1 << 1;
        } else {
            self._bitfields_10[0] &= !(1 << 1);
        }
    }

    #[inline]
    /// Returns whether the CRTC's active state changed.
    pub fn active_changed(&self) -> bool {
        (self._bitfields_10[0] & (1 << 2)) != 0
    }

    #[inline]
    /// Sets whether the CRTC's active state changed.
    pub fn set_active_changed(&mut self, val: bool) {
        if val {
            self._bitfields_10[0] |= 1 << 2;
        } else {
            self._bitfields_10[0] &= !(1 << 2);
        }
    }

    #[inline]
    /// Returns whether the set or routing of attached connectors changed.
    pub fn connectors_changed(&self) -> bool {
        (self._bitfields_10[0] & (1 << 3)) != 0
    }

    #[inline]
    /// Sets whether the set or routing of attached connectors changed.
    pub fn set_connectors_changed(&mut self, val: bool) {
        if val {
            self._bitfields_10[0] |= 1 << 3;
        } else {
            self._bitfields_10[0] &= !(1 << 3);
        }
    }

    #[inline]
    /// Returns whether plane z-order values on the CRTC changed.
    pub fn zpos_changed(&self) -> bool {
        (self._bitfields_10[0] & (1 << 4)) != 0
    }

    #[inline]
    /// Sets whether plane z-order values on the CRTC changed.
    pub fn set_zpos_changed(&mut self, val: bool) {
        if val {
            self._bitfields_10[0] |= 1 << 4;
        } else {
            self._bitfields_10[0] &= !(1 << 4);
        }
    }

    #[inline]
    /// Returns whether CRTC color-management properties changed.
    pub fn color_mgmt_changed(&self) -> bool {
        (self._bitfields_10[0] & (1 << 5)) != 0
    }

    #[inline]
    /// Sets whether CRTC color-management properties changed.
    pub fn set_color_mgmt_changed(&mut self, val: bool) {
        if val {
            self._bitfields_10[0] |= 1 << 5;
        } else {
            self._bitfields_10[0] &= !(1 << 5);
        }
    }
}

#[repr(C)]
/// Driver callbacks for a DRM CRTC.
pub struct DrmCrtcFuncs {
    /// Reset CRTC hardware and software state during device reset.
    pub reset: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Legacy cursor update using a raw buffer handle, width and height; returns
    /// zero or a negative errno.
    pub cursor_set: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmFile, u32, u32, u32) -> i32>,
    /// Legacy cursor update that also accepts hotspot coordinates; returns zero or
    /// a negative errno.
    pub cursor_set2:
        Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmFile, u32, u32, u32, i32, i32) -> i32>,
    /// Move the legacy cursor to the given CRTC coordinates; returns zero or a
    /// negative errno.
    pub cursor_move: Option<unsafe extern "C" fn(*mut DrmCrtc, i32, i32) -> i32>,
    /// Program a legacy red, green and blue gamma ramp; returns zero or a negative
    /// errno.
    pub gamma_set: Option<
        unsafe extern "C" fn(
            *mut DrmCrtc,
            *mut u16,
            *mut u16,
            *mut u16,
            u32,
            *mut DrmModesetAcquireCtx,
        ) -> i32,
    >,
    /// Release driver resources when the CRTC is destroyed.
    pub destroy: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Apply a legacy modeset request under a modeset acquire context; returns zero
    /// or a negative errno.
    pub set_config: Option<unsafe extern "C" fn(*mut DrmModeSet, *mut DrmModesetAcquireCtx) -> i32>,
    /// Schedule a legacy page flip for the next vblank; returns zero or a negative
    /// errno such as `-EBUSY` when a flip is pending.
    pub page_flip: Option<
        unsafe extern "C" fn(
            *mut DrmCrtc,
            *mut DrmFramebuffer,
            *mut DrmPendingVblankEvent,
            u32,
            *mut DrmModesetAcquireCtx,
        ) -> i32,
    >,
    /// Schedule a legacy page flip targeting an absolute vblank sequence count;
    /// returns zero or a negative errno.
    pub page_flip_target: Option<
        unsafe extern "C" fn(
            *mut DrmCrtc,
            *mut DrmFramebuffer,
            *mut DrmPendingVblankEvent,
            u32,
            u32,
            *mut DrmModesetAcquireCtx,
        ) -> i32,
    >,
    /// Apply a legacy CRTC property value; returns zero or a negative errno.
    pub set_property: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmProperty, u64) -> i32>,
    /// Duplicate the current CRTC state for an atomic commit; returns the new state
    /// or null on allocation failure.
    pub atomic_duplicate_state: Option<unsafe extern "C" fn(*mut DrmCrtc) -> *mut DrmCrtcState>,
    /// Destroy a CRTC state allocated by `atomic_duplicate_state`.
    pub atomic_destroy_state: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmCrtcState)>,
    /// Decode a driver-private atomic property into CRTC state; returns zero or
    /// `-EINVAL` when unsupported.
    pub atomic_set_property:
        Option<unsafe extern "C" fn(*mut DrmCrtc, *mut DrmCrtcState, *mut DrmProperty, u64) -> i32>,
    /// Read a driver-private atomic property from CRTC state; writes the value and
    /// returns zero or `-EINVAL` when unsupported.
    pub atomic_get_property: Option<
        unsafe extern "C" fn(*mut DrmCrtc, *mut DrmCrtcState, *mut DrmProperty, *mut u64) -> i32,
    >,
    /// Register late userspace interfaces such as debugfs entries; returns zero or
    /// a negative errno.
    pub late_register: Option<unsafe extern "C" fn(*mut DrmCrtc) -> i32>,
    /// Unregister interfaces created by `late_register` before teardown.
    pub early_unregister: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Select a CRC generation source, or disable capture when null; returns zero or
    /// a negative errno.
    pub set_crc_source: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut c_char) -> i32>,
    /// Validate a CRC source and return the number of CRC values it produces;
    /// returns zero or a negative errno.
    pub verify_crc_source:
        Option<unsafe extern "C" fn(*mut DrmCrtc, *mut c_char, *mut usize) -> i32>,
    /// Return the available CRC source names and write their count, or return null
    /// on failure.
    pub get_crc_sources: Option<unsafe extern "C" fn(*mut DrmCrtc, *mut usize) -> *mut c_char>,
    /// Print driver-specific CRTC state to the supplied printer.
    pub atomic_print_state: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut DrmCrtcState)>,
    /// Read the raw hardware vblank counter for the CRTC.
    pub get_vblank_counter: Option<unsafe extern "C" fn(*mut DrmCrtc) -> u32>,
    /// Enable vblank interrupts for the CRTC; returns zero or a negative errno.
    pub enable_vblank: Option<unsafe extern "C" fn(*mut DrmCrtc) -> i32>,
    /// Disable vblank interrupts for the CRTC.
    pub disable_vblank: Option<unsafe extern "C" fn(*mut DrmCrtc)>,
    /// Query a precise vblank timestamp in nanoseconds; writes maximum error in
    /// nanoseconds and returns true when the timestamp is valid.
    pub get_vblank_timestamp:
        Option<unsafe extern "C" fn(*mut DrmCrtc, *mut i32, *mut i64, bool) -> bool>,
}

#[repr(C, align(8))]
/// A DRM CRTC representing a display scanout pipeline that feeds encoders.
pub struct DrmCrtc {
    /// DRM device that owns this CRTC.
    pub dev: *mut DrmDevice,
    /// Opaque device-tree port node used for possible-CRTC lookup, or null.
    pub port: *mut c_void,
    /// List node linking this CRTC into `mode_config.crtc_list`.
    pub head: ListHead,
    /// NUL-terminated human-readable CRTC name.
    pub name: *mut c_char,
    /// Modeset lock protecting the CRTC state and `state` pointer.
    pub mutex: DrmModesetLock,
    /// Base mode object carrying the userspace ID, properties and refcount.
    pub base: DrmModeObject,
    /// Primary plane used by legacy modeset ioctls, or null.
    pub primary: *mut DrmPlane,
    /// Cursor plane used by legacy cursor ioctls, or null.
    pub cursor: *mut DrmPlane,
    /// Zero-based CRTC index used as an array index and bitmask position.
    pub index: u32,
    /// Legacy cursor X position in CRTC pixels.
    pub cursor_x: i32,
    /// Legacy cursor Y position in CRTC pixels.
    pub cursor_y: i32,
    /// Whether the CRTC is enabled in the legacy modeset state.
    pub enabled: bool,
    /// Current mode in the legacy modeset state.
    pub mode: DrmDisplayMode,
    /// Programmed hardware mode after encoder and CRTC adjustments.
    pub hwmode: DrmDisplayMode,
    /// Legacy horizontal offset of the primary plane in pixels.
    pub x: i32,
    /// Legacy vertical offset of the primary plane in pixels.
    pub y: i32,
    /// Driver callback table for this CRTC.
    pub funcs: *mut DrmCrtcFuncs,
    /// Number of entries in the legacy gamma ramp.
    pub gamma_size: u32,
    /// Legacy gamma ramp storage containing red, green and blue `u16` arrays.
    pub gamma_store: *mut u16,
    /// Modeset helper callback table for this CRTC.
    pub helper_private: *mut DrmCrtcHelperFuncs,
    /// Attached property descriptors and current values.
    pub properties: DrmObjectProperties,
    /// SCALING_FILTER enum property, or null when unsupported.
    pub scaling_filter_property: *mut DrmProperty,
    /// SHARPNESS_STRENGTH range property (0 through 255), or null.
    pub sharpness_strength_property: *mut DrmProperty,
    /// Current atomic CRTC state protected by `mutex`.
    pub state: *mut DrmCrtcState,
    /// List of pending `DrmCrtcCommit` objects protected by `commit_lock`.
    pub commit_list: ListHead,
    /// Spinlock protecting `commit_list`.
    pub commit_lock: Spinlock,
    /// Debugfs directory entry for this CRTC, or null.
    pub debugfs_entry: *mut c_void,
    /// CRC capture configuration and queued records for this CRTC.
    pub crc: DrmCrtcCrc,
    /// DMA fence timeline context allocated for this CRTC.
    pub fence_context: u32,
    /// Spinlock protecting fence sequence allocation for this CRTC.
    pub fence_lock: Spinlock,
    /// Monotonic sequence number used for fences on this CRTC timeline.
    pub fence_seqno: u64,
    /// NUL-terminated 32-byte name of this CRTC's fence timeline.
    pub timeline_name: [c_char; 32],
    /// Opaque self-refresh helper state, or null when unused.
    pub self_refresh_data: *mut c_void,
}

#[repr(C)]
/// Legacy modeset request describing a framebuffer, mode and connector set.
pub struct DrmModeSet {
    /// New framebuffer to scan out, or null to disable the CRTC.
    pub fb: *mut DrmFramebuffer,
    /// CRTC being configured.
    pub crtc: *mut DrmCrtc,
    /// Requested display mode, or null to disable the CRTC.
    pub mode: *mut DrmDisplayMode,
    /// Horizontal framebuffer offset in CRTC pixels.
    pub x: u32,
    /// Vertical framebuffer offset in CRTC lines.
    pub y: u32,
    /// Array of connectors routed to `crtc`.
    pub connectors: *mut *mut DrmConnector,
    /// Number of entries in `connectors`.
    pub num_connectors: usize,
}

const _: () = assert!(size_of::<DrmCrtcState>() == 344);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, crtc) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, enable) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, active) == 9);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, _bitfields_10) == 10);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, no_vblank) == 11);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, plane_mask) == 12);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, connector_mask) == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, encoder_mask) == 20);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, adjusted_mode) == 24);
const _: () = assert!(size_of::<DrmDisplayMode>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, mode) == 144);
const _: () = assert!(size_of::<DrmDisplayMode>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, mode_blob) == 264);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, degamma_lut) == 272);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, ctm) == 280);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, gamma_lut) == 288);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, background_color) == 296);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, target_vblank) == 304);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, async_flip) == 308);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, vrr_enabled) == 309);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, self_refresh_active) == 310);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, scaling_filter) == 312);
const _: () = assert!(size_of::<DrmScalingFilter>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, sharpness_strength) == 316);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, event) == 320);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, commit) == 328);
const _: () = assert!(core::mem::offset_of!(DrmCrtcState, state) == 336);
const _: () = assert!(size_of::<DrmCrtcFuncs>() == 192);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, reset) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, cursor_set) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, cursor_set2) == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, cursor_move) == 24);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, gamma_set) == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, destroy) == 40);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, set_config) == 48);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, page_flip) == 56);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, page_flip_target) == 64);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, set_property) == 72);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, atomic_duplicate_state) == 80);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, atomic_destroy_state) == 88);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, atomic_set_property) == 96);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, atomic_get_property) == 104);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, late_register) == 112);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, early_unregister) == 120);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, set_crc_source) == 128);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, verify_crc_source) == 136);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, get_crc_sources) == 144);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, atomic_print_state) == 152);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, get_vblank_counter) == 160);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, enable_vblank) == 168);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, disable_vblank) == 176);
const _: () = assert!(core::mem::offset_of!(DrmCrtcFuncs, get_vblank_timestamp) == 184);
const _: () = assert!(size_of::<DrmCrtc>() == 1648);
const _: () = assert!(align_of::<DrmCrtc>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, port) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, head) == 16);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, name) == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, mutex) == 40);
const _: () = assert!(size_of::<DrmModesetLock>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, base) == 88);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, primary) == 120);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, cursor) == 128);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, index) == 136);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, cursor_x) == 140);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, cursor_y) == 144);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, enabled) == 148);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, mode) == 152);
const _: () = assert!(size_of::<DrmDisplayMode>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, hwmode) == 272);
const _: () = assert!(size_of::<DrmDisplayMode>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, x) == 392);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, y) == 396);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, funcs) == 400);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, gamma_size) == 408);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, gamma_store) == 416);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, helper_private) == 424);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, properties) == 432);
const _: () = assert!(size_of::<DrmObjectProperties>() == 1032);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, scaling_filter_property) == 1464);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, sharpness_strength_property) == 1472);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, state) == 1480);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, commit_list) == 1488);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, commit_lock) == 1504);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, debugfs_entry) == 1512);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, crc) == 1520);
const _: () = assert!(size_of::<DrmCrtcCrc>() == 72);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, fence_context) == 1592);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, fence_lock) == 1596);
const _: () = assert!(size_of::<Spinlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, fence_seqno) == 1600);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, timeline_name) == 1608);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmCrtc, self_refresh_data) == 1640);
const _: () = assert!(size_of::<DrmModeSet>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, fb) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, crtc) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, mode) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, x) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, y) == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, connectors) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeSet, num_connectors) == 40);
