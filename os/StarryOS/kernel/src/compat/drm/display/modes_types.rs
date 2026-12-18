// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_modes.h`

use core::{ffi::c_char, mem::size_of};

use crate::compat::drm::runtime::types::ListHead;

pub type HdmiPictureAspect = u32;
pub const HDMI_PICTURE_ASPECT_NONE: HdmiPictureAspect = 0;
pub const HDMI_PICTURE_ASPECT_4_3: HdmiPictureAspect = 1;
pub const HDMI_PICTURE_ASPECT_16_9: HdmiPictureAspect = 2;
pub const HDMI_PICTURE_ASPECT_64_27: HdmiPictureAspect = 3;
pub const HDMI_PICTURE_ASPECT_256_135: HdmiPictureAspect = 4;

#[repr(C)]
/// Timing and metadata for one DRM display mode.
pub struct DrmDisplayMode {
    /// Pixel clock in kHz for the nominal mode timing.
    pub clock: i32,
    /// Visible horizontal pixels in the nominal timing.
    pub hdisplay: u16,
    /// Horizontal sync start in pixel clocks from the active region start.
    pub hsync_start: u16,
    /// Horizontal sync end in pixel clocks from the active region start.
    pub hsync_end: u16,
    /// Total horizontal pixels per line including blanking.
    pub htotal: u16,
    /// Horizontal skew in pixel clocks; zero for standard timings.
    pub hskew: u16,
    /// Visible vertical lines in the nominal timing.
    pub vdisplay: u16,
    /// Vertical sync start in lines from the active region start.
    pub vsync_start: u16,
    /// Vertical sync end in lines from the active region start.
    pub vsync_end: u16,
    /// Total vertical lines per frame including blanking.
    pub vtotal: u16,
    /// Vertical scan factor; one for normal scanning.
    pub vscan: u16,
    /// Bitmask of `DRM_MODE_FLAG_*` timing and capability flags.
    pub flags: u32,
    /// Adjusted pixel clock in kHz programmed into the CRTC.
    pub crtc_clock: i32,
    /// Adjusted visible horizontal pixels for CRTC programming.
    pub crtc_hdisplay: u16,
    /// Adjusted start pixel of horizontal blanking for the CRTC.
    pub crtc_hblank_start: u16,
    /// Adjusted end pixel of horizontal blanking for the CRTC.
    pub crtc_hblank_end: u16,
    /// Adjusted horizontal sync start in pixels for the CRTC.
    pub crtc_hsync_start: u16,
    /// Adjusted horizontal sync end in pixels for the CRTC.
    pub crtc_hsync_end: u16,
    /// Adjusted total horizontal pixels per CRTC line.
    pub crtc_htotal: u16,
    /// Adjusted horizontal skew in pixels for the CRTC.
    pub crtc_hskew: u16,
    /// Adjusted visible vertical lines for the CRTC.
    pub crtc_vdisplay: u16,
    /// Adjusted start line of vertical blanking for the CRTC.
    pub crtc_vblank_start: u16,
    /// Adjusted end line of vertical blanking for the CRTC.
    pub crtc_vblank_end: u16,
    /// Adjusted vertical sync start line for the CRTC.
    pub crtc_vsync_start: u16,
    /// Adjusted vertical sync end line for the CRTC.
    pub crtc_vsync_end: u16,
    /// Adjusted total vertical lines per CRTC frame.
    pub crtc_vtotal: u16,
    /// Physical display width in millimeters, or zero when unknown.
    pub width_mm: u16,
    /// Physical display height in millimeters, or zero when unknown.
    pub height_mm: u16,
    /// Bitmask of `DRM_MODE_TYPE_*` mode classification flags.
    pub r#type: u8,
    /// Whether this mode may be exposed in the connector's userspace mode list.
    pub expose_to_userspace: bool,
    /// List node linking this mode into connector or helper mode lists.
    pub head: ListHead,
    /// NUL-terminated 32-byte human-readable mode name.
    pub name: [c_char; 32],
    /// Validation result for this mode (`MODE_OK` when valid).
    pub status: DrmModeStatus,
    /// HDMI picture aspect ratio decoded from mode flags.
    pub picture_aspect_ratio: HdmiPictureAspect,
}

/// Result of validating a display mode.
pub type DrmModeStatus = i32;
/// Mode is valid.
pub const MODE_OK: DrmModeStatus = 0;
/// Horizontal sync timing is outside supported limits.
pub const MODE_HSYNC: DrmModeStatus = 1;
/// Vertical sync timing is outside supported limits.
pub const MODE_VSYNC: DrmModeStatus = 2;
/// Horizontal timing fields are internally inconsistent or illegal.
pub const MODE_H_ILLEGAL: DrmModeStatus = 3;
/// Vertical timing fields are internally inconsistent or illegal.
pub const MODE_V_ILLEGAL: DrmModeStatus = 4;
/// Mode has an unsupported width.
pub const MODE_BAD_WIDTH: DrmModeStatus = 5;
/// No matching mode was found.
pub const MODE_NOMODE: DrmModeStatus = 6;
/// Interlaced modes are not supported.
pub const MODE_NO_INTERLACE: DrmModeStatus = 7;
/// Double-scan modes are not supported.
pub const MODE_NO_DBLESCAN: DrmModeStatus = 8;
/// The requested vertical scan factor is not supported.
pub const MODE_NO_VSCAN: DrmModeStatus = 9;
/// Memory allocation failed while validating or constructing the mode.
pub const MODE_MEM: DrmModeStatus = 10;
/// Mode exceeds the allowed virtual horizontal size.
pub const MODE_VIRTUAL_X: DrmModeStatus = 11;
/// Mode exceeds the allowed virtual vertical size.
pub const MODE_VIRTUAL_Y: DrmModeStatus = 12;
/// Insufficient memory for the virtual framebuffer size.
pub const MODE_MEM_VIRT: DrmModeStatus = 13;
/// The mode has no usable pixel clock.
pub const MODE_NOCLOCK: DrmModeStatus = 14;
/// Pixel clock is above the supported maximum.
pub const MODE_CLOCK_HIGH: DrmModeStatus = 15;
/// Pixel clock is below the supported minimum.
pub const MODE_CLOCK_LOW: DrmModeStatus = 16;
/// Pixel clock falls outside the supported continuous range.
pub const MODE_CLOCK_RANGE: DrmModeStatus = 17;
/// Horizontal active or blanking value is invalid.
pub const MODE_BAD_HVALUE: DrmModeStatus = 18;
/// Vertical active or blanking value is invalid.
pub const MODE_BAD_VVALUE: DrmModeStatus = 19;
/// Vertical scan value is invalid.
pub const MODE_BAD_VSCAN: DrmModeStatus = 20;
/// Horizontal sync pulse is narrower than hardware allows.
pub const MODE_HSYNC_NARROW: DrmModeStatus = 21;
/// Horizontal sync pulse is wider than hardware allows.
pub const MODE_HSYNC_WIDE: DrmModeStatus = 22;
/// Horizontal blanking interval is narrower than hardware allows.
pub const MODE_HBLANK_NARROW: DrmModeStatus = 23;
/// Horizontal blanking interval is wider than hardware allows.
pub const MODE_HBLANK_WIDE: DrmModeStatus = 24;
/// Vertical sync pulse is narrower than hardware allows.
pub const MODE_VSYNC_NARROW: DrmModeStatus = 25;
/// Vertical sync pulse is wider than hardware allows.
pub const MODE_VSYNC_WIDE: DrmModeStatus = 26;
/// Vertical blanking interval is narrower than hardware allows.
pub const MODE_VBLANK_NARROW: DrmModeStatus = 27;
/// Vertical blanking interval is wider than hardware allows.
pub const MODE_VBLANK_WIDE: DrmModeStatus = 28;
/// Panel constraints reject the mode.
pub const MODE_PANEL: DrmModeStatus = 29;
/// Interlaced mode requires an even display width.
pub const MODE_INTERLACE_WIDTH: DrmModeStatus = 30;
/// Fixed-mode display accepts only the configured width.
pub const MODE_ONE_WIDTH: DrmModeStatus = 31;
/// Fixed-mode display accepts only the configured height.
pub const MODE_ONE_HEIGHT: DrmModeStatus = 32;
/// Fixed-mode display accepts only the configured resolution.
pub const MODE_ONE_SIZE: DrmModeStatus = 33;
/// Reduced-blanking modes are not supported.
pub const MODE_NO_REDUCED: DrmModeStatus = 34;
/// Stereo modes are not supported.
pub const MODE_NO_STEREO: DrmModeStatus = 35;
/// YCbCr 4:2:0-only modes are not supported by the connector.
pub const MODE_NO_420: DrmModeStatus = 36;
/// The mode is stale because it was not reported by the latest probe.
pub const MODE_STALE: DrmModeStatus = -3;
/// The mode is invalid or a required argument was null.
pub const MODE_BAD: DrmModeStatus = -2;
/// Generic mode validation failed with an unspecified error.
pub const MODE_ERROR: DrmModeStatus = -1;

const _: () = assert!(size_of::<DrmDisplayMode>() == 120);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, clock) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, hdisplay) == 4);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, hsync_start) == 6);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, hsync_end) == 8);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, htotal) == 10);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, hskew) == 12);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, vdisplay) == 14);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, vsync_start) == 16);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, vsync_end) == 18);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, vtotal) == 20);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, vscan) == 22);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, flags) == 24);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_clock) == 28);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_hdisplay) == 32);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_hblank_start) == 34);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_hblank_end) == 36);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_hsync_start) == 38);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_hsync_end) == 40);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_htotal) == 42);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_hskew) == 44);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_vdisplay) == 46);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_vblank_start) == 48);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_vblank_end) == 50);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_vsync_start) == 52);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_vsync_end) == 54);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, crtc_vtotal) == 56);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, width_mm) == 58);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, height_mm) == 60);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, r#type) == 62);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, expose_to_userspace) == 63);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, head) == 64);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, name) == 80);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, status) == 112);
const _: () = assert!(size_of::<DrmModeStatus>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDisplayMode, picture_aspect_ratio) == 116);
const _: () = assert!(size_of::<HdmiPictureAspect>() == 4);
