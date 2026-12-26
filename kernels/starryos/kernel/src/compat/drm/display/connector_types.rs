// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_connector.h`

use core::ffi::{c_char, c_void};

use crate::compat::drm::{
    display::{
        atomic_types::{DrmAtomicCommit, DrmCrtcCommit},
        crtc_types::DrmCrtc,
        encoder_types::DrmEncoder,
        mode_object_types::{DrmModeObject, DrmObjectProperties},
        modes_types::HdmiPictureAspect,
        modeset_helper_vtables_types::DrmConnectorHelperFuncs,
        property_types::{DrmProperty, DrmPropertyBlob},
    },
    runtime::types::{ListHead, Mutex},
    session::device_types::DrmDevice,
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
pub struct DrmConnectorState {
    pub connector: *mut DrmConnector,
    pub crtc: *mut DrmCrtc,
    pub best_encoder: *mut DrmEncoder,
    pub link_status: DrmLinkStatus,
    pub state: *mut DrmAtomicCommit,
    pub commit: *mut DrmCrtcCommit,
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
    pub debugfs_init: Option<unsafe extern "C" fn(*mut DrmConnector, *mut c_void)>,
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
    pub max_bpc_property: *mut DrmProperty,
    pub privacy_screen: *mut c_void,
    pub privacy_screen_sw_state_property: *mut DrmProperty,
    pub privacy_screen_hw_state_property: *mut DrmProperty,
    pub broadcast_rgb_property: *mut DrmProperty,
    pub polled: u8,
    pub dpms: i32,
    pub helper_private: *mut DrmConnectorHelperFuncs,
    pub force: DrmConnectorForce,
    pub epoch_counter: u64,
    pub possible_encoders: u32,
    pub encoder: *mut DrmEncoder,
    pub state: *mut DrmConnectorState,
    pub(crate) next_retired: *mut DrmConnector,
}

#[repr(C)]
pub struct DrmConnectorListIter {
    pub dev: *mut DrmDevice,
    pub conn: *mut DrmConnector,
}

pub type SubpixelOrder = u32;

pub type DrmHdmiBroadcastRgb = u32;

pub type DrmLinkStatus = u32;
pub const DRM_LINK_STATUS_GOOD: DrmLinkStatus = 0;

pub type DrmColorspace = u32;

pub type DrmPrivacyScreenStatus = u32;

pub type DrmConnectorStatus = u32;
pub const CONNECTOR_STATUS_CONNECTED: DrmConnectorStatus = 1;
pub const CONNECTOR_STATUS_DISCONNECTED: DrmConnectorStatus = 2;
pub const CONNECTOR_STATUS_UNKNOWN: DrmConnectorStatus = 3;

pub type DrmConnectorForce = u32;
pub const DRM_FORCE_UNSPECIFIED: DrmConnectorForce = 0;

pub const DRM_FORCE_ON: DrmConnectorForce = 2;
pub const DRM_FORCE_ON_DIGITAL: DrmConnectorForce = 3;

pub type DrmPanelOrientation = i32;
pub const DRM_MODE_PANEL_ORIENTATION_UNKNOWN: DrmPanelOrientation = -1;

pub type DrmConnectorRegistrationState = u32;
pub const DRM_CONNECTOR_INITIALIZING: DrmConnectorRegistrationState = 0;
pub const DRM_CONNECTOR_REGISTERED: DrmConnectorRegistrationState = 1;
pub const DRM_CONNECTOR_UNREGISTERED: DrmConnectorRegistrationState = 2;
