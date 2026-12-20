// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/display/drm_dp_helper.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::types::{DelayedWork, Mutex, WorkStruct};

use crate::{
    drm_connector_types::DrmConnector,
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_dp_types::{DpColorimetry, DpContentType, DpDynamicRange, DpPixelformat, OperationMode},
    kernel_placeholder_types::I2cAdapter,
};

/// DisplayPort Video Stream Compatibility Secondary Data Packet payload.
#[repr(C)]
pub struct DrmDpVscSdp {
    /// Secondary data packet type byte, normally `DP_SDP_VSC`.
    pub sdp_type: u8,
    /// Secondary data packet header revision number.
    pub revision: u8,
    /// Number of valid payload bytes following the SDP header.
    pub length: u8,
    /// Pixel encoding format advertised in the VSC payload.
    pub pixelformat: DpPixelformat,
    /// Colorimetry format advertised in the VSC payload.
    pub colorimetry: DpColorimetry,
    /// Bits per color component for the stream.
    pub bpc: i32,
    /// Dynamic-range encoding used by the stream.
    pub dynamic_range: DpDynamicRange,
    /// Content-type classification used by the sink.
    pub content_type: DpContentType,
}

/// DisplayPort Adaptive-Sync Secondary Data Packet describing variable timing.
#[repr(C)]
pub struct DrmDpAsSdp {
    /// Secondary data packet type, using `DP_SDP_ADAPTIVE_SYNC`.
    pub sdp_type: u8,
    /// Secondary data packet header revision number.
    pub revision: u8,
    /// Number of valid payload bytes following the SDP header.
    pub length: u8,
    /// Minimum vertical total, in lines.
    pub vtotal: i32,
    /// Target refresh rate, in Hz.
    pub target_rr: i32,
    /// Successive frame duration increase, in milliseconds.
    pub duration_incr_ms: i32,
    /// Successive frame duration decrease, in milliseconds.
    pub duration_decr_ms: i32,
    /// Whether the target refresh rate uses the 1.001 divider (`true`) or 1.000 (`false`).
    pub target_rr_divider: bool,
    /// Adaptive-Sync operation mode selecting AVT or fixed-AVT behavior.
    pub mode: OperationMode,
    /// Vertical total used while coasting between refresh transitions, in lines.
    pub coasting_vtotal: i32,
}

/// One DisplayPort AUX channel transaction.
#[repr(C)]
pub struct DrmDpAuxMsg {
    /// Address of the first native DPCD or I2C register to access.
    pub address: u32,
    /// Transaction type and flags encoded with `DP_AUX_*` bits.
    pub request: u8,
    /// Reply type filled in by the AUX transfer callback.
    pub reply: u8,
    /// Pointer to the transaction payload buffer.
    pub buffer: *mut c_void,
    /// Payload buffer length, in bytes.
    pub size: usize,
}

/// CEC-Tunneling-over-AUX state for a DisplayPort AUX channel.
#[repr(C, align(8))]
pub struct DrmDpAuxCec {
    /// Mutex protecting CEC adapter state and physical-address updates.
    pub lock: Mutex,
    /// Opaque CEC adapter allocated for this AUX channel, or null.
    pub adap: *mut c_void,
    /// DRM connector associated with the CEC adapter, or null.
    pub connector: *mut DrmConnector,
    /// Delayed work item that unregisters the CEC adapter.
    pub unregister_work: DelayedWork,
}

/// DisplayPort AUX channel state and transport callbacks.
#[repr(C, align(8))]
pub struct DrmDpAux {
    /// User-visible AUX and I2C-over-AUX adapter name, or null to use the device name.
    pub name: *mut c_char,
    /// Embedded I2C adapter used for I2C-over-AUX transfers.
    pub ddc: I2cAdapter,
    /// Opaque parent device for the AUX channel.
    pub dev: *mut c_void,
    /// DRM device owning the AUX channel, or null before registration.
    pub drm_dev: *mut DrmDevice,
    /// CRTC currently using the AUX channel, or null.
    pub crtc: *mut DrmCrtc,
    /// Mutex serializing hardware AUX transfers.
    pub hw_mutex: Mutex,
    /// Work item used to capture frame CRCs.
    pub crc_work: WorkStruct,
    /// Number of captured frame CRCs.
    pub crc_count: u8,
    /// Driver callback executing one AUX message.
    /// Returns transferred bytes or a negative error code and updates only `msg.reply`.
    pub transfer: Option<unsafe extern "C" fn(*mut DrmDpAux, *mut DrmDpAuxMsg) -> isize>,
    /// Optional callback waiting for HPD assertion; `timeout_us == 0` waits forever.
    /// Returns 0 when asserted or `-ETIMEDOUT` when the timeout expires.
    pub wait_hpd_asserted: Option<unsafe extern "C" fn(*mut DrmDpAux, u64) -> i32>,
    /// Count of I2C NACK replies observed, used for DisplayPort validation.
    pub i2c_nack_count: u32,
    /// Count of I2C DEFER replies observed, used for DisplayPort validation.
    pub i2c_defer_count: u32,
    /// CEC-Tunneling-over-AUX integration state.
    pub cec: DrmDpAuxCec,
    /// Whether AUX uses sideband messaging for a remote sink; native DPCD access is rejected.
    pub is_remote: bool,
    /// Whether the sink AUX channel is powered down; accesses fail with `-EBUSY`.
    pub powered_down: bool,
    /// Whether zero-length I2C-over-AUX stop transactions must be omitted for this sink.
    pub no_zero_sized: bool,
    /// Whether DPCD access probing before transactions is disabled.
    pub dpcd_probe_disabled: bool,
}

/// DisplayPort DPCD receiver or branch identification fields from offset 0x400 or 0x500.
#[repr(C)]
pub struct DrmDpDpcdIdent {
    /// Three-byte IEEE OUI of the DisplayPort device manufacturer.
    pub oui: [u8; 3],
    /// Six-byte device identification value.
    pub device_id: [u8; 6],
    /// Hardware revision byte.
    pub hw_rev: u8,
    /// Firmware major revision byte.
    pub sw_major_rev: u8,
    /// Firmware minor revision byte.
    pub sw_minor_rev: u8,
}

/// DisplayPort sink or branch descriptor combining DPCD identity and matched quirks.
#[repr(C)]
pub struct DrmDpDesc {
    /// Device identification read from DPCD.
    pub ident: DrmDpDpcdIdent,
    /// Bitmask of DP device quirks queried with `drm_dp_has_quirk`.
    pub quirks: u32,
}

/// Probed eDP backlight capabilities and selected PWM configuration.
#[repr(C)]
pub struct DrmEdpBacklightInfo {
    /// Number of bits used by the panel PWM generator.
    pub pwmgen_bit_count: u8,
    /// PWM frequency pre-divider selected for the driver backlight frequency, or zero when unused.
    pub pwm_freq_pre_divider: u8,
    /// Maximum backlight brightness level that may be set.
    pub max: u32,
    /// Packed capability bits: bit 0 writes the brightness LSB register,
    /// bit 1 supports AUX enable, bit 2 supports AUX brightness setting,
    /// and bit 3 supports setting brightness via AUX luminance values.
    pub _bitfields_8: [u8; 1],
}

/// DisplayPort PHY compliance test pattern parameters.
#[repr(C)]
pub struct DrmDpPhyTestParams {
    /// Link rate decoded from DPCD 0x219, in kHz.
    pub link_rate: i32,
    /// Lane count from DPCD 0x220, masked to the valid lane bits.
    pub num_lanes: u8,
    /// PHY test pattern selector from DPCD 0x248.
    pub phy_pattern: u8,
    /// Two-byte HBR2 scrambler reset seed from DPCD 0x24A-0x24B.
    pub hbr2_reset: [u8; 2],
    /// Ten-byte custom 80-bit test pattern from DPCD 0x250-0x259.
    pub custom80: [u8; 10],
    /// Whether the link advertises enhanced framing support.
    pub enhanced_frame_cap: bool,
}

const _: () = assert!(size_of::<DrmDpVscSdp>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, sdp_type) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, revision) == 1);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, length) == 2);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, pixelformat) == 4);
const _: () = assert!(size_of::<DpPixelformat>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, colorimetry) == 8);
const _: () = assert!(size_of::<DpColorimetry>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, bpc) == 12);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, dynamic_range) == 16);
const _: () = assert!(size_of::<DpDynamicRange>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpVscSdp, content_type) == 20);
const _: () = assert!(size_of::<DpContentType>() == 4);
const _: () = assert!(size_of::<DrmDpAsSdp>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, sdp_type) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, revision) == 1);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, length) == 2);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, vtotal) == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, target_rr) == 8);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, duration_incr_ms) == 12);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, duration_decr_ms) == 16);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, target_rr_divider) == 20);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, mode) == 24);
const _: () = assert!(size_of::<OperationMode>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpAsSdp, coasting_vtotal) == 28);
const _: () = assert!(size_of::<DrmDpAuxMsg>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxMsg, address) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxMsg, request) == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxMsg, reply) == 5);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxMsg, buffer) == 8);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxMsg, size) == 16);
const _: () = assert!(size_of::<DrmDpAuxCec>() == 128);
const _: () = assert!(align_of::<DrmDpAuxCec>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxCec, lock) == 0);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxCec, adap) == 24);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxCec, connector) == 32);
const _: () = assert!(core::mem::offset_of!(DrmDpAuxCec, unregister_work) == 40);
const _: () = assert!(size_of::<DelayedWork>() == 88);
const _: () = assert!(size_of::<DrmDpAux>() == 1320);
const _: () = assert!(align_of::<DrmDpAux>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, name) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, ddc) == 8);
const _: () = assert!(size_of::<I2cAdapter>() == 1064);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, dev) == 1072);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, drm_dev) == 1080);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, crtc) == 1088);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, hw_mutex) == 1096);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, crc_work) == 1120);
const _: () = assert!(size_of::<WorkStruct>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, crc_count) == 1152);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, transfer) == 1160);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, wait_hpd_asserted) == 1168);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, i2c_nack_count) == 1176);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, i2c_defer_count) == 1180);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, cec) == 1184);
const _: () = assert!(size_of::<DrmDpAuxCec>() == 128);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, is_remote) == 1312);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, powered_down) == 1313);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, no_zero_sized) == 1314);
const _: () = assert!(core::mem::offset_of!(DrmDpAux, dpcd_probe_disabled) == 1315);
const _: () = assert!(size_of::<DrmDpDpcdIdent>() == 12);
const _: () = assert!(core::mem::offset_of!(DrmDpDpcdIdent, oui) == 0);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () = assert!(core::mem::offset_of!(DrmDpDpcdIdent, device_id) == 3);
const _: () = assert!(size_of::<[u8; 6]>() == 6);
const _: () = assert!(core::mem::offset_of!(DrmDpDpcdIdent, hw_rev) == 9);
const _: () = assert!(core::mem::offset_of!(DrmDpDpcdIdent, sw_major_rev) == 10);
const _: () = assert!(core::mem::offset_of!(DrmDpDpcdIdent, sw_minor_rev) == 11);
const _: () = assert!(size_of::<DrmDpDesc>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDpDesc, ident) == 0);
const _: () = assert!(size_of::<DrmDpDpcdIdent>() == 12);
const _: () = assert!(core::mem::offset_of!(DrmDpDesc, quirks) == 12);
const _: () = assert!(size_of::<DrmEdpBacklightInfo>() == 12);
const _: () = assert!(core::mem::offset_of!(DrmEdpBacklightInfo, pwmgen_bit_count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEdpBacklightInfo, pwm_freq_pre_divider) == 1);
const _: () = assert!(core::mem::offset_of!(DrmEdpBacklightInfo, max) == 4);
const _: () = assert!(core::mem::offset_of!(DrmEdpBacklightInfo, _bitfields_8) == 8);
const _: () = assert!(size_of::<DrmDpPhyTestParams>() == 20);
const _: () = assert!(core::mem::offset_of!(DrmDpPhyTestParams, link_rate) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDpPhyTestParams, num_lanes) == 4);
const _: () = assert!(core::mem::offset_of!(DrmDpPhyTestParams, phy_pattern) == 5);
const _: () = assert!(core::mem::offset_of!(DrmDpPhyTestParams, hbr2_reset) == 6);
const _: () = assert!(size_of::<[u8; 2]>() == 2);
const _: () = assert!(core::mem::offset_of!(DrmDpPhyTestParams, custom80) == 8);
const _: () = assert!(size_of::<[u8; 10]>() == 10);
const _: () = assert!(core::mem::offset_of!(DrmDpPhyTestParams, enhanced_frame_cap) == 18);
