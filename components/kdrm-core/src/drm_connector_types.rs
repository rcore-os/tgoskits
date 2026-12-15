// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_connector.h`

use core::ffi::{c_char, c_void};

use drm_kapi::types::{Kref, ListHead, LlistNode, Mutex};

use crate::{
    drm_atomic_types::{DrmAtomicCommit, DrmCrtcCommit},
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_encoder_types::DrmEncoder,
    drm_mode_object_types::{DrmModeObject, DrmObjectProperties},
    drm_modes_types::{DrmDisplayMode, DrmModeStatus, HdmiPictureAspect},
    drm_modeset_helper_vtables_types::DrmConnectorHelperFuncs,
    drm_print_types::DrmPrinter,
    drm_property_types::{DrmProperty, DrmPropertyBlob},
    uapi_drm_mode_types::DrmModeSubconnector,
};

#[repr(C)]
pub struct DrmDisplayInfo {
    pub width_mm: u32,
    pub height_mm: u32,
    pub bpc: u32,
    pub subpixel_order: SubpixelOrder,
    pub panel_orientation: i32,
}

#[repr(C)]
pub struct DrmConnectorTvMargins {
    pub bottom: u32,
    pub left: u32,
    pub right: u32,
    pub top: u32,
}

#[repr(C)]
pub struct DrmTvConnectorState {
    pub select_subconnector: DrmModeSubconnector,
    pub subconnector: DrmModeSubconnector,
    pub margins: DrmConnectorTvMargins,
    pub legacy_mode: u32,
    pub mode: u32,
    pub brightness: u32,
    pub contrast: u32,
    pub flicker_reduction: u32,
    pub overscan: u32,
    pub saturation: u32,
    pub hue: u32,
}

#[repr(C)]
pub struct DrmConnectorState {
    pub connector: *mut DrmConnector,
    pub crtc: *mut DrmCrtc,
    pub best_encoder: *mut DrmEncoder,
    pub link_status: DrmLinkStatus,
    pub state: *mut DrmAtomicCommit,
    pub commit: *mut DrmCrtcCommit,
    pub tv: DrmTvConnectorState,
    pub self_refresh_aware: bool,
    pub picture_aspect_ratio: HdmiPictureAspect,
    pub content_type: u32,
    pub hdcp_content_type: u32,
    pub scaling_mode: u32,
    pub content_protection: u32,
    pub colorspace: DrmColorspace,
    pub writeback_job: *mut c_void,
    pub max_requested_bpc: u8,
    pub max_bpc: u8,
    pub privacy_screen_sw_state: DrmPrivacyScreenStatus,
    pub hdr_output_metadata: *mut DrmPropertyBlob,
    pub broadcast_rgb: DrmHdmiBroadcastRgb,
}

#[repr(C)]
pub struct DrmConnectorFuncs {
    pub dpms: Option<unsafe extern "C" fn(*mut DrmConnector, i32) -> i32>,
    pub reset: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    pub detect: Option<unsafe extern "C" fn(*mut DrmConnector, bool) -> DrmConnectorStatus>,
    pub force: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    pub fill_modes: Option<unsafe extern "C" fn(*mut DrmConnector, u32, u32) -> i32>,
    pub set_property: Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmProperty, u64) -> i32>,
    pub late_register: Option<unsafe extern "C" fn(*mut DrmConnector) -> i32>,
    pub early_unregister: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    pub destroy: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    pub atomic_duplicate_state:
        Option<unsafe extern "C" fn(*mut DrmConnector) -> *mut DrmConnectorState>,
    pub atomic_destroy_state:
        Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmConnectorState)>,
    pub atomic_set_property: Option<
        unsafe extern "C" fn(
            *mut DrmConnector,
            *mut DrmConnectorState,
            *mut DrmProperty,
            u64,
        ) -> i32,
    >,
    pub atomic_get_property: Option<
        unsafe extern "C" fn(
            *mut DrmConnector,
            *mut DrmConnectorState,
            *mut DrmProperty,
            *mut u64,
        ) -> i32,
    >,
    pub atomic_print_state: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut DrmConnectorState)>,
    pub debugfs_init: Option<unsafe extern "C" fn(*mut DrmConnector, *mut c_void)>,
}

#[repr(C)]
pub struct DrmCmdlineMode {
    pub name: [c_char; 32],
    pub specified: bool,
    pub refresh_specified: bool,
    pub bpp_specified: bool,
    pub pixel_clock: u32,
    pub xres: i32,
    pub yres: i32,
    pub bpp: i32,
    pub refresh: i32,
    pub rb: bool,
    pub interlace: bool,
    pub cvt: bool,
    pub margins: bool,
    pub force: DrmConnectorForce,
    pub rotation_reflection: u32,
    pub panel_orientation: DrmPanelOrientation,
    pub tv_margins: DrmConnectorTvMargins,
    pub tv_mode: DrmConnectorTvMode,
    pub tv_mode_specified: bool,
}

#[repr(C, align(8))]
pub struct DrmConnector {
    pub dev: *mut DrmDevice,
    pub kdev: *mut c_void,
    pub attr: *mut c_void,
    pub head: ListHead,
    pub base: DrmModeObject,
    pub name: *mut c_char,
    pub mutex: Mutex,
    pub index: u32,
    pub connector_type: i32,
    pub connector_type_id: i32,
    pub interlace_allowed: bool,
    pub doublescan_allowed: bool,
    pub stereo_allowed: bool,
    pub registration_state: DrmConnectorRegistrationState,
    pub modes: ListHead,
    pub status: DrmConnectorStatus,
    pub probed_modes: ListHead,
    pub display_info: DrmDisplayInfo,
    pub funcs: *mut DrmConnectorFuncs,
    pub properties: DrmObjectProperties,
    pub scaling_mode_property: *mut DrmProperty,
    pub vrr_capable_property: *mut DrmProperty,
    pub colorspace_property: *mut DrmProperty,
    pub path_blob_ptr: *mut DrmPropertyBlob,
    pub max_bpc_property: *mut DrmProperty,
    pub privacy_screen: *mut c_void,
    pub privacy_screen_sw_state_property: *mut DrmProperty,
    pub privacy_screen_hw_state_property: *mut DrmProperty,
    pub broadcast_rgb_property: *mut DrmProperty,
    pub polled: u8,
    pub dpms: i32,
    pub helper_private: *mut DrmConnectorHelperFuncs,
    pub cmdline_mode: DrmCmdlineMode,
    pub force: DrmConnectorForce,
    pub epoch_counter: u64,
    pub possible_encoders: u32,
    pub encoder: *mut DrmEncoder,
    pub state: *mut DrmConnectorState,
    pub tile_blob_ptr: *mut DrmPropertyBlob,
    pub has_tile: bool,
    pub tile_group: *mut DrmTileGroup,
    pub tile_is_single_monitor: bool,
    pub num_h_tile: u8,
    pub num_v_tile: u8,
    pub tile_h_loc: u8,
    pub tile_v_loc: u8,
    pub tile_h_size: u16,
    pub tile_v_size: u16,
    pub free_node: LlistNode,
}

#[repr(C, align(8))]
pub struct DrmTileGroup {
    pub refcount: Kref,
    pub dev: *mut DrmDevice,
    pub id: i32,
    pub group_data: [u8; 9],
}

#[repr(C)]
pub struct DrmConnectorListIter {
    pub dev: *mut DrmDevice,
    pub conn: *mut DrmConnector,
}

pub type SubpixelOrder = u32;
pub const SUBPIXELUNKNOWN: SubpixelOrder = 0;
pub const SUBPIXELHORIZONTALRGB: SubpixelOrder = 1;
pub const SUBPIXELHORIZONTALBGR: SubpixelOrder = 2;
pub const SUBPIXELVERTICALRGB: SubpixelOrder = 3;
pub const SUBPIXELVERTICALBGR: SubpixelOrder = 4;
pub const SUBPIXELNONE: SubpixelOrder = 5;

pub type DrmHdmiBroadcastRgb = u32;
pub const DRM_HDMI_BROADCAST_RGB_AUTO: DrmHdmiBroadcastRgb = 0;
pub const DRM_HDMI_BROADCAST_RGB_FULL: DrmHdmiBroadcastRgb = 1;
pub const DRM_HDMI_BROADCAST_RGB_LIMITED: DrmHdmiBroadcastRgb = 2;

pub type DrmOutputColorFormat = u32;
pub const DRM_OUTPUT_COLOR_FORMAT_RGB444: DrmOutputColorFormat = 0;
pub const DRM_OUTPUT_COLOR_FORMAT_YCBCR444: DrmOutputColorFormat = 1;
pub const DRM_OUTPUT_COLOR_FORMAT_YCBCR422: DrmOutputColorFormat = 2;
pub const DRM_OUTPUT_COLOR_FORMAT_YCBCR420: DrmOutputColorFormat = 3;

pub type DrmLinkStatus = u32;
pub const DRM_LINK_STATUS_GOOD: DrmLinkStatus = 0;
pub const DRM_LINK_STATUS_BAD: DrmLinkStatus = 1;

pub type DrmColorspace = u32;
pub const DRM_MODE_COLORIMETRY_DEFAULT: DrmColorspace = 0;
pub const DRM_MODE_COLORIMETRY_NO_DATA: DrmColorspace = 0;
pub const DRM_MODE_COLORIMETRY_SMPTE_170M_YCC: DrmColorspace = 1;
pub const DRM_MODE_COLORIMETRY_BT709_YCC: DrmColorspace = 2;
pub const DRM_MODE_COLORIMETRY_XVYCC_601: DrmColorspace = 3;
pub const DRM_MODE_COLORIMETRY_XVYCC_709: DrmColorspace = 4;
pub const DRM_MODE_COLORIMETRY_SYCC_601: DrmColorspace = 5;
pub const DRM_MODE_COLORIMETRY_OPYCC_601: DrmColorspace = 6;
pub const DRM_MODE_COLORIMETRY_OPRGB: DrmColorspace = 7;
pub const DRM_MODE_COLORIMETRY_BT2020_CYCC: DrmColorspace = 8;
pub const DRM_MODE_COLORIMETRY_BT2020_RGB: DrmColorspace = 9;
pub const DRM_MODE_COLORIMETRY_BT2020_YCC: DrmColorspace = 10;
pub const DRM_MODE_COLORIMETRY_DCI_P3_RGB_D65: DrmColorspace = 11;
pub const DRM_MODE_COLORIMETRY_DCI_P3_RGB_THEATER: DrmColorspace = 12;
pub const DRM_MODE_COLORIMETRY_RGB_WIDE_FIXED: DrmColorspace = 13;
pub const DRM_MODE_COLORIMETRY_RGB_WIDE_FLOAT: DrmColorspace = 14;
pub const DRM_MODE_COLORIMETRY_BT601_YCC: DrmColorspace = 15;
pub const DRM_MODE_COLORIMETRY_COUNT: DrmColorspace = 16;

pub type DrmPrivacyScreenStatus = u32;
pub const PRIVACY_SCREEN_DISABLED: DrmPrivacyScreenStatus = 0;
pub const PRIVACY_SCREEN_ENABLED: DrmPrivacyScreenStatus = 1;
pub const PRIVACY_SCREEN_DISABLED_LOCKED: DrmPrivacyScreenStatus = 2;
pub const PRIVACY_SCREEN_ENABLED_LOCKED: DrmPrivacyScreenStatus = 3;

pub type DrmConnectorStatus = u32;
pub const CONNECTOR_STATUS_CONNECTED: DrmConnectorStatus = 1;
pub const CONNECTOR_STATUS_DISCONNECTED: DrmConnectorStatus = 2;
pub const CONNECTOR_STATUS_UNKNOWN: DrmConnectorStatus = 3;

pub type DrmConnectorForce = u32;
pub const DRM_FORCE_UNSPECIFIED: DrmConnectorForce = 0;
pub const DRM_FORCE_OFF: DrmConnectorForce = 1;
pub const DRM_FORCE_ON: DrmConnectorForce = 2;
pub const DRM_FORCE_ON_DIGITAL: DrmConnectorForce = 3;

pub type DrmPanelOrientation = i32;
pub const DRM_MODE_PANEL_ORIENTATION_UNKNOWN: DrmPanelOrientation = -1;
pub const DRM_MODE_PANEL_ORIENTATION_NORMAL: DrmPanelOrientation = 0;
pub const DRM_MODE_PANEL_ORIENTATION_BOTTOM_UP: DrmPanelOrientation = 1;
pub const DRM_MODE_PANEL_ORIENTATION_LEFT_UP: DrmPanelOrientation = 2;
pub const DRM_MODE_PANEL_ORIENTATION_RIGHT_UP: DrmPanelOrientation = 3;

pub type DrmConnectorTvMode = u32;
pub const DRM_MODE_TV_MODE_NTSC: DrmConnectorTvMode = 0;
pub const DRM_MODE_TV_MODE_NTSC_443: DrmConnectorTvMode = 1;
pub const DRM_MODE_TV_MODE_NTSC_J: DrmConnectorTvMode = 2;
pub const DRM_MODE_TV_MODE_PAL: DrmConnectorTvMode = 3;
pub const DRM_MODE_TV_MODE_PAL_M: DrmConnectorTvMode = 4;
pub const DRM_MODE_TV_MODE_PAL_N: DrmConnectorTvMode = 5;
pub const DRM_MODE_TV_MODE_SECAM: DrmConnectorTvMode = 6;
pub const DRM_MODE_TV_MODE_MONOCHROME: DrmConnectorTvMode = 7;
pub const DRM_MODE_TV_MODE_MAX: DrmConnectorTvMode = 8;

pub type DrmConnectorRegistrationState = u32;
pub const DRM_CONNECTOR_INITIALIZING: DrmConnectorRegistrationState = 0;
pub const DRM_CONNECTOR_REGISTERED: DrmConnectorRegistrationState = 1;
pub const DRM_CONNECTOR_UNREGISTERED: DrmConnectorRegistrationState = 2;
