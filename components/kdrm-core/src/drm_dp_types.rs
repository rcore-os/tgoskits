// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/display/drm_dp.h`

use core::mem::size_of;

/// Four-byte DisplayPort Secondary Data Packet header.
#[repr(C)]
pub struct DpSdpHeader {
    /// Secondary Data Packet identifier (header byte 0).
    pub hb0: u8,
    /// Secondary Data Packet type (header byte 1).
    pub hb1: u8,
    /// Packet-specific header byte 2, such as the InfoFrame type.
    pub hb2: u8,
    /// Packet-specific header byte 3, such as the InfoFrame version.
    pub hb3: u8,
}

/// DisplayPort Secondary Data Packet with a 32-byte payload.
#[repr(C)]
pub struct DpSdp {
    /// Four-byte Secondary Data Packet header.
    pub sdp_header: DpSdpHeader,
    /// 32-byte data-block payload for PSR, audio, or InfoFrame data.
    pub db: [u8; 32],
}

/// DisplayPort VSC SDP pixel encoding format.
pub type DpPixelformat = u32;
/// RGB pixel encoding.
pub const DP_PIXELFORMAT_RGB: DpPixelformat = 0;
/// YCbCr 4:4:4 pixel encoding.
pub const DP_PIXELFORMAT_YUV444: DpPixelformat = 1;
/// YCbCr 4:2:2 pixel encoding.
pub const DP_PIXELFORMAT_YUV422: DpPixelformat = 2;
/// YCbCr 4:2:0 pixel encoding.
pub const DP_PIXELFORMAT_YUV420: DpPixelformat = 3;
/// Luminance-only (Y-only) pixel encoding.
pub const DP_PIXELFORMAT_Y_ONLY: DpPixelformat = 4;
/// RAW pixel encoding.
pub const DP_PIXELFORMAT_RAW: DpPixelformat = 5;
/// Reserved pixel encoding value.
pub const DP_PIXELFORMAT_RESERVED: DpPixelformat = 6;

/// DisplayPort VSC SDP colorimetry format; interpretation depends on pixel format.
pub type DpColorimetry = u32;
/// Default sRGB or ITU-R BT.601 colorimetry.
pub const DP_COLORIMETRY_DEFAULT: DpColorimetry = 0;
/// RGB wide-gamut fixed-point colorimetry.
pub const DP_COLORIMETRY_RGB_WIDE_FIXED: DpColorimetry = 1;
/// ITU-R BT.709 YCbCr colorimetry (aliases `RGB_WIDE_FIXED`).
pub const DP_COLORIMETRY_BT709_YCC: DpColorimetry = 1;
/// RGB wide-gamut floating-point (scRGB) colorimetry.
pub const DP_COLORIMETRY_RGB_WIDE_FLOAT: DpColorimetry = 2;
/// xvYCC 601 colorimetry (aliases `RGB_WIDE_FLOAT`).
pub const DP_COLORIMETRY_XVYCC_601: DpColorimetry = 2;
/// opRGB colorimetry.
pub const DP_COLORIMETRY_OPRGB: DpColorimetry = 3;
/// xvYCC 709 colorimetry (aliases `OPRGB`).
pub const DP_COLORIMETRY_XVYCC_709: DpColorimetry = 3;
/// DCI-P3 RGB colorimetry.
pub const DP_COLORIMETRY_DCI_P3_RGB: DpColorimetry = 4;
/// sYCC 601 colorimetry (aliases `DCI_P3_RGB`).
pub const DP_COLORIMETRY_SYCC_601: DpColorimetry = 4;
/// RGB custom color-profile colorimetry.
pub const DP_COLORIMETRY_RGB_CUSTOM: DpColorimetry = 5;
/// opYCC 601 colorimetry (aliases `RGB_CUSTOM`).
pub const DP_COLORIMETRY_OPYCC_601: DpColorimetry = 5;
/// ITU-R BT.2020 RGB colorimetry.
pub const DP_COLORIMETRY_BT2020_RGB: DpColorimetry = 6;
/// ITU-R BT.2020 YcCbcCrc colorimetry (aliases `BT2020_RGB`).
pub const DP_COLORIMETRY_BT2020_CYCC: DpColorimetry = 6;
/// ITU-R BT.2020 YCbCr colorimetry.
pub const DP_COLORIMETRY_BT2020_YCC: DpColorimetry = 7;

/// DisplayPort VSC SDP dynamic-range encoding.
pub type DpDynamicRange = u32;
/// VESA dynamic-range encoding.
pub const DP_DYNAMIC_RANGE_VESA: DpDynamicRange = 0;
/// CTA dynamic-range encoding.
pub const DP_DYNAMIC_RANGE_CTA: DpDynamicRange = 1;

/// DisplayPort VSC SDP content type from CTA-861-G.
pub type DpContentType = u32;
/// No content type is defined.
pub const DP_CONTENT_TYPE_NOT_DEFINED: DpContentType = 0;
/// Graphics content.
pub const DP_CONTENT_TYPE_GRAPHICS: DpContentType = 1;
/// Photo content.
pub const DP_CONTENT_TYPE_PHOTO: DpContentType = 2;
/// Video content.
pub const DP_CONTENT_TYPE_VIDEO: DpContentType = 3;
/// Game content.
pub const DP_CONTENT_TYPE_GAME: DpContentType = 4;

/// Adaptive-Sync operation mode encoded in `DrmDpAsSdp`.
pub type OperationMode = u32;
/// AVT operation using a dynamic vertical total.
pub const DP_AS_SDP_AVT_DYNAMIC_VTOTAL: OperationMode = 0;
/// AVT operation using a fixed vertical total.
pub const DP_AS_SDP_AVT_FIXED_VTOTAL: OperationMode = 1;
/// FAVT operation before the target refresh rate is reached.
pub const DP_AS_SDP_FAVT_TRR_NOT_REACHED: OperationMode = 2;
/// FAVT operation after the target refresh rate is reached.
pub const DP_AS_SDP_FAVT_TRR_REACHED: OperationMode = 3;

const _: () = assert!(size_of::<DpSdpHeader>() == 4);
const _: () = assert!(core::mem::offset_of!(DpSdpHeader, hb0) == 0);
const _: () = assert!(core::mem::offset_of!(DpSdpHeader, hb1) == 1);
const _: () = assert!(core::mem::offset_of!(DpSdpHeader, hb2) == 2);
const _: () = assert!(core::mem::offset_of!(DpSdpHeader, hb3) == 3);
const _: () = assert!(size_of::<DpSdp>() == 36);
const _: () = assert!(core::mem::offset_of!(DpSdp, sdp_header) == 0);
const _: () = assert!(size_of::<DpSdpHeader>() == 4);
const _: () = assert!(core::mem::offset_of!(DpSdp, db) == 4);
const _: () = assert!(size_of::<[u8; 32]>() == 32);
