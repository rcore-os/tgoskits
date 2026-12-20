// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_gem_atomic_helper.h`

use core::{ffi::c_void, mem::size_of};

use crate::{
    drm_format_helper_types::DrmFormatConvState, drm_plane_types::DrmPlaneState,
    iosys_map_types::IosysMap,
};

#[repr(C)]
/// Shadow-buffer plane state used by GEM atomic helpers for CPU rendering.
pub struct DrmShadowPlaneState {
    /// Common DRM plane state embedded as the first member.
    pub base: DrmPlaneState,
    /// Scratch conversion state used while converting shadow pixels.
    pub fmtcnv_state: DrmFormatConvState,
    /// Mapping for each plane of the source format.
    pub map: [IosysMap; 4],
    /// Mapping for each plane of the shadow data buffer.
    pub data: [IosysMap; 4],
}

const _: () = assert!(size_of::<DrmShadowPlaneState>() == 336);
const _: () = assert!(core::mem::offset_of!(DrmShadowPlaneState, base) == 0);
const _: () = assert!(size_of::<DrmPlaneState>() == 184);
const _: () = assert!(core::mem::offset_of!(DrmShadowPlaneState, fmtcnv_state) == 184);
const _: () = assert!(size_of::<DrmFormatConvState>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmShadowPlaneState, map) == 208);
const _: () = assert!(size_of::<[IosysMap; 4]>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmShadowPlaneState, data) == 272);
const _: () = assert!(size_of::<[IosysMap; 4]>() == 64);

use crate::{
    drm_connector_types::DrmConnector, drm_crtc_types::DrmCrtc, drm_encoder_types::DrmEncoder,
    drm_plane_types::DrmPlane,
};

#[repr(C)]
/// Fully embedded CRTC, plane, encoder and connector state for a simple display pipe.
pub struct DrmSimpleDisplayPipe {
    /// CRTC driving the simple display pipeline.
    pub crtc: DrmCrtc,
    /// Primary plane feeding the CRTC.
    pub plane: DrmPlane,
    /// Encoder converting the CRTC output for the connector.
    pub encoder: DrmEncoder,
    /// Connector attached to the encoder, or null until initialized.
    pub connector: *mut DrmConnector,
    /// Opaque pointer to simple display pipe helper callbacks.
    pub funcs: *const c_void,
}

const _: () = assert!(size_of::<DrmSimpleDisplayPipe>() == 3168);
const _: () = assert!(core::mem::offset_of!(DrmSimpleDisplayPipe, crtc) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSimpleDisplayPipe, plane) == 1648);
const _: () = assert!(core::mem::offset_of!(DrmSimpleDisplayPipe, encoder) == 3000);
const _: () = assert!(core::mem::offset_of!(DrmSimpleDisplayPipe, connector) == 3152);
const _: () = assert!(core::mem::offset_of!(DrmSimpleDisplayPipe, funcs) == 3160);
