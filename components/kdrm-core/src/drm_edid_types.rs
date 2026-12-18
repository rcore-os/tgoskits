// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_edid.h`

use core::{
    ffi::c_char,
    mem::{ManuallyDrop, size_of},
};

/// Three-byte established-timings bitmap from base EDID bytes 35-37.
#[repr(C)]
pub struct EstTimings {
    /// First established-timing bitmap byte (timings 1-8).
    pub t1: u8,
    /// Second established-timing bitmap byte (timings 9-16).
    pub t2: u8,
    /// Third timing byte: bit 7 selects 1152x870@75; bits 6:0 are manufacturer-reserved.
    pub mfg_rsvd: u8,
}

/// One two-byte EDID standard timing identifier.
#[repr(C)]
pub struct StdTiming {
    /// Horizontal active pixels encoded as `value * 8 + 248`.
    /// Unused entries use 0x00, 0x01, or 0x20 pairs.
    pub hsize: u8,
    /// Bits 7:6 encode aspect ratio and bits 5:0 encode refresh minus 60 Hz.
    /// Aspect values are 16:10, 4:3, 5:4, and 16:9.
    pub vfreq_aspect: u8,
}

/// Sixteen-byte EDID detailed timing payload for pixel-clock modes.
#[repr(C)]
pub struct DetailedPixelTiming {
    /// Low eight bits of horizontal active pixels.
    pub hactive_lo: u8,
    /// Low eight bits of horizontal blanking pixels.
    pub hblank_lo: u8,
    /// Upper four bits of horizontal active in bits 7:4 and horizontal blanking in bits 3:0.
    pub hactive_hblank_hi: u8,
    /// Low eight bits of vertical active lines.
    pub vactive_lo: u8,
    /// Low eight bits of vertical blanking lines.
    pub vblank_lo: u8,
    /// Upper four bits of vertical active in bits 7:4 and vertical blanking in bits 3:0.
    pub vactive_vblank_hi: u8,
    /// Low eight bits of horizontal sync offset.
    pub hsync_offset_lo: u8,
    /// Low eight bits of horizontal sync pulse width.
    pub hsync_pulse_width_lo: u8,
    /// High nibble holds the low four bits of vertical sync offset; low nibble holds sync width.
    pub vsync_offset_pulse_width_lo: u8,
    /// High bits: 7:6 H offset, 5:4 H width, 3:2 V offset, 1:0 V width.
    pub hsync_vsync_offset_pulse_width_hi: u8,
    /// Low eight bits of horizontal image size, in millimeters.
    pub width_mm_lo: u8,
    /// Low eight bits of vertical image size, in millimeters.
    pub height_mm_lo: u8,
    /// Upper four bits of horizontal size (bits 7:4) and vertical size (bits 3:0), in mm.
    pub width_height_mm_hi: u8,
    /// Horizontal border pixels on each side.
    pub hborder: u8,
    /// Vertical border lines on each side.
    pub vborder: u8,
    /// Flags: bit 1 H-sync positive, bit 2 V-sync positive, bits 4:3 sync mode,
    /// bit 5 stereo, and bit 7 interlaced.
    pub misc: u8,
}

/// Thirteen-byte ASCII payload for a monitor name or serial descriptor.
#[repr(C)]
pub struct DetailedDataString {
    /// Raw 13-byte character data; unused tail bytes are typically newline and padding.
    pub str: [u8; 13],
}

/// Packed GTF secondary-curve parameters from a monitor range descriptor.
#[repr(C, packed)]
pub struct DetailedDataMonitorRangeFormulaGtf2 {
    /// Reserved byte; ignored during parsing.
    pub reserved: u8,
    /// Horizontal break frequency in 2 kHz units; multiply by two for kHz.
    pub hfreq_start_khz: u8,
    /// Encoded GTF 2C parameter; divide by two to obtain C.
    pub c: u8,
    /// GTF M parameter, stored little-endian.
    pub m: u16,
    /// GTF K parameter.
    pub k: u8,
    /// Encoded GTF 2J parameter; divide by two to obtain J.
    pub j: u8,
}

/// Seven-byte CVT timing support parameters within a monitor range descriptor.
#[repr(C)]
pub struct DetailedDataMonitorRangeFormulaCvt {
    /// CVT version byte; 0x11 denotes CVT 1.1.
    pub version: u8,
    /// Bits 7:2 add pixel-clock precision; bits 1:0 are the high bits of maximum active pixels.
    pub data1: u8,
    /// Low eight bits of maximum horizontal active pixels in units of eight pixels.
    pub data2: u8,
    /// Bitmask of supported CVT aspect ratios.
    pub supported_aspects: u8,
    /// Flags for preferred aspect ratio and reduced-blanking support.
    pub flags: u8,
    /// Bitmask of supported CVT display scaling modes.
    pub supported_scalings: u8,
    /// Preferred vertical refresh rate, in Hz.
    pub preferred_refresh: u8,
}

/// Union selecting GTF secondary-curve or CVT parameters for a monitor range descriptor.
#[repr(C)]
pub union DetailedDataMonitorRangeFormula {
    /// GTF secondary-curve parameters; valid when the descriptor selects GTF2.
    pub gtf2: ManuallyDrop<DetailedDataMonitorRangeFormulaGtf2>,
    /// CVT timing support parameters; valid when the descriptor selects CVT.
    pub cvt: ManuallyDrop<DetailedDataMonitorRangeFormulaCvt>,
}

/// Packed monitor range limits descriptor payload.
#[repr(C, packed)]
pub struct DetailedDataMonitorRange {
    /// Minimum vertical refresh rate, in Hz; EDID 1.4 offset flags may add 255.
    pub min_vfreq: u8,
    /// Maximum vertical refresh rate, in Hz; EDID 1.4 offset flags may add 255.
    pub max_vfreq: u8,
    /// Minimum horizontal scan frequency, in kHz.
    pub min_hfreq_khz: u8,
    /// Maximum horizontal scan frequency, in kHz.
    pub max_hfreq_khz: u8,
    /// Maximum pixel clock in 10 MHz units; multiply by ten for MHz.
    pub pixel_clock_mhz: u8,
    /// Descriptor timing-support selector: range only, GTF, secondary GTF, or CVT.
    pub flags: u8,
    /// Formula-specific parameters selected by `flags`.
    pub formula: DetailedDataMonitorRangeFormula,
}

/// Four-byte whitepoint index and gamma descriptor payload.
#[repr(C)]
pub struct DetailedDataWpindex {
    /// Low two bits of the white-point X and Y chromaticity coordinates.
    pub white_yx_lo: u8,
    /// High eight bits of the white-point X coordinate.
    pub white_x_hi: u8,
    /// High eight bits of the white-point Y coordinate.
    pub white_y_hi: u8,
    /// Gamma byte; decode as `value / 100 + 1`.
    pub gamma: u8,
}

/// Color-point descriptor payload containing two chromaticity entries.
#[repr(C)]
pub struct DetailedDataColorPoint {
    /// Index of the first color point.
    pub windex1: u8,
    /// Raw three-byte chromaticity encoding for the first color point.
    pub wpindex1: [u8; 3],
    /// Index of the second color point.
    pub windex2: u8,
    /// Raw three-byte chromaticity encoding for the second color point.
    pub wpindex2: [u8; 3],
}

/// Three-byte CVT timing code from an extra CVT timing descriptor.
#[repr(C)]
pub struct CvtTiming {
    /// Three-byte CVT code; an all-zero entry marks an unused slot.
    pub code: [u8; 3],
}

/// Union of non-pixel descriptor payload variants selected by `DetailedNonPixel::type`.
#[repr(C)]
pub union DetailedNonPixelData {
    /// String payload for monitor name or serial descriptors.
    pub str: ManuallyDrop<DetailedDataString>,
    /// Monitor range limits and formula parameters.
    pub range: ManuallyDrop<DetailedDataMonitorRange>,
    /// White-point index and gamma data.
    pub color: ManuallyDrop<DetailedDataWpindex>,
    /// Six standard timing descriptors.
    pub timings: [ManuallyDrop<StdTiming>; 6],
    /// Four CVT three-byte timing descriptors.
    pub cvt: [ManuallyDrop<CvtTiming>; 4],
}

/// Packed non-pixel EDID detailed descriptor header and payload.
#[repr(C, packed)]
pub struct DetailedNonPixel {
    /// Zero padding byte identifying a non-pixel descriptor.
    pub pad1: u8,
    /// Descriptor tag such as monitor name (0xfc) or monitor range limits (0xfd).
    pub r#type: u8,
    /// Padding byte; range descriptors use bits 0 and 1 to add 255 Hz
    /// to the minimum and maximum vertical rates.
    pub pad2: u8,
    /// Descriptor payload interpreted according to `type`.
    pub data: DetailedNonPixelData,
}

/// Union containing either pixel timing fields or a non-pixel descriptor payload.
#[repr(C)]
pub union DetailedTimingData {
    /// Pixel timing layout, valid when `pixel_clock` is nonzero.
    pub pixel_data: ManuallyDrop<DetailedPixelTiming>,
    /// Non-pixel descriptor layout, valid when `pixel_clock` is zero.
    pub other_data: ManuallyDrop<DetailedNonPixel>,
}

/// Packed 18-byte EDID detailed timing or display descriptor.
#[repr(C)]
pub struct DetailedTiming {
    /// Little-endian pixel clock in 10 kHz units; zero marks a non-pixel descriptor.
    pub pixel_clock: u16,
    /// Pixel timing or non-pixel descriptor payload.
    pub data: DetailedTimingData,
}

/// Packed 10-byte EDID product identification block from bytes 8-17.
#[repr(C, packed)]
pub struct DrmEdidProductId {
    /// Big-endian packed 16-bit manufacturer ID using the EDID five-bit-per-letter encoding.
    pub manufacturer_name: u16,
    /// Little-endian manufacturer product code.
    pub product_code: u16,
    /// Little-endian 32-bit unit serial number.
    pub serial_number: u32,
    /// Week of manufacture (1-54), 0 for unspecified, or 0xff for model-year encoding.
    pub week_of_manufacture: u8,
    /// Year of manufacture minus 1990.
    pub year_of_manufacture: u8,
}

/// Raw packed view of the 10-byte EDID vendor and product identifier fields.
#[repr(C, packed)]
pub struct EdidAnon8Anon8 {
    /// Raw two-byte manufacturer identifier.
    pub mfg_id: [u8; 2],
    /// Raw two-byte product code.
    pub prod_code: [u8; 2],
    /// Raw 32-bit serial number field in EDID byte order.
    pub serial: u32,
    /// Raw week-of-manufacture byte.
    pub mfg_week: u8,
    /// Raw year-minus-1990 byte.
    pub mfg_year: u8,
}

/// Union mapping EDID vendor and product bytes to decoded or raw layouts.
#[repr(C)]
pub union EdidAnon8 {
    /// Decoded multi-byte field layout for bytes 8-17.
    pub product_id: ManuallyDrop<DrmEdidProductId>,
    /// Raw packed byte layout matching the product identifier.
    pub _anon_8: ManuallyDrop<EdidAnon8Anon8>,
}

/// Base 128-byte EDID 1.x block describing a display and its timings.
#[repr(C)]
pub struct Edid {
    /// Eight-byte fixed EDID header, normally `00 ff ff ff ff ff ff 00`.
    pub header: [u8; 8],
    /// Packed vendor and product identification bytes at offsets 8-17.
    pub _anon_8: EdidAnon8,
    /// EDID version number, normally 1.
    pub version: u8,
    /// EDID revision within the version, such as 4 for EDID 1.4.
    pub revision: u8,
    /// Input signal definition byte for analog or digital interfaces.
    pub input: u8,
    /// Maximum horizontal image size in centimeters, or 0 when unset.
    pub width_cm: u8,
    /// Maximum vertical image size in centimeters, or 0 when unset.
    pub height_cm: u8,
    /// Display gamma byte; decode as `value / 100 + 1`.
    pub gamma: u8,
    /// Feature bitmap covering power management, color encoding, sRGB,
    /// preferred timing, and GTF or continuous-frequency support.
    pub features: u8,
    /// Low bits of the red and green chromaticity coordinates.
    pub red_green_lo: u8,
    /// Low bits of the blue and white chromaticity coordinates.
    pub blue_white_lo: u8,
    /// High eight bits of the red x chromaticity coordinate.
    pub red_x: u8,
    /// High eight bits of the red y chromaticity coordinate.
    pub red_y: u8,
    /// High eight bits of the green x chromaticity coordinate.
    pub green_x: u8,
    /// High eight bits of the green y chromaticity coordinate.
    pub green_y: u8,
    /// High eight bits of the blue x chromaticity coordinate.
    pub blue_x: u8,
    /// High eight bits of the blue y chromaticity coordinate.
    pub blue_y: u8,
    /// High eight bits of the white-point x coordinate.
    pub white_x: u8,
    /// High eight bits of the white-point y coordinate.
    pub white_y: u8,
    /// Three-byte bitmap of legacy established timings.
    pub established_timings: EstTimings,
    /// Eight standard timing descriptors.
    pub standard_timings: [StdTiming; 8],
    /// Four 18-byte detailed timing or display descriptors.
    pub detailed_timings: [DetailedTiming; 4],
    /// Number of following 128-byte EDID extension blocks.
    pub extensions: u8,
    /// Block checksum chosen so all 128 bytes sum to zero modulo 256.
    pub checksum: u8,
}

/// Identity criteria used to match a stale or corrupted EDID against a known panel.
#[repr(C)]
pub struct DrmEdidIdent {
    /// Compact 32-bit panel identity combining manufacturer ID and product code.
    pub panel_id: u32,
    /// Optional NUL-terminated monitor name used to disambiguate the panel, or null.
    pub name: *mut c_char,
}

/// Decoded CTA-861 Short Audio Descriptor.
#[repr(C)]
pub struct CeaSad {
    /// Four-bit CTA audio format code from bits 6:3 of SAD byte 0.
    pub format: u8,
    /// Maximum channel count minus one, in bits 2:0 of SAD byte 0.
    pub channels: u8,
    /// Seven-bit sample-rate bitmask from SAD byte 1.
    pub freq: u8,
    /// Format-dependent third byte, such as PCM bit depth or compressed-audio profile.
    pub byte2: u8,
}

const _: () = assert!(size_of::<EstTimings>() == 3);
const _: () = assert!(core::mem::offset_of!(EstTimings, t1) == 0);
const _: () = assert!(core::mem::offset_of!(EstTimings, t2) == 1);
const _: () = assert!(core::mem::offset_of!(EstTimings, mfg_rsvd) == 2);
const _: () = assert!(size_of::<StdTiming>() == 2);
const _: () = assert!(core::mem::offset_of!(StdTiming, hsize) == 0);
const _: () = assert!(core::mem::offset_of!(StdTiming, vfreq_aspect) == 1);
const _: () = assert!(size_of::<DetailedPixelTiming>() == 16);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, hactive_lo) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, hblank_lo) == 1);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, hactive_hblank_hi) == 2);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, vactive_lo) == 3);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, vblank_lo) == 4);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, vactive_vblank_hi) == 5);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, hsync_offset_lo) == 6);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, hsync_pulse_width_lo) == 7);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, vsync_offset_pulse_width_lo) == 8);
const _: () =
    assert!(core::mem::offset_of!(DetailedPixelTiming, hsync_vsync_offset_pulse_width_hi) == 9);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, width_mm_lo) == 10);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, height_mm_lo) == 11);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, width_height_mm_hi) == 12);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, hborder) == 13);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, vborder) == 14);
const _: () = assert!(core::mem::offset_of!(DetailedPixelTiming, misc) == 15);
const _: () = assert!(size_of::<DetailedDataString>() == 13);
const _: () = assert!(core::mem::offset_of!(DetailedDataString, str) == 0);
const _: () = assert!(size_of::<[u8; 13]>() == 13);
const _: () = assert!(size_of::<DetailedDataMonitorRangeFormulaGtf2>() == 7);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaGtf2, reserved) == 0);
const _: () =
    assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaGtf2, hfreq_start_khz) == 1);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaGtf2, c) == 2);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaGtf2, m) == 3);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaGtf2, k) == 5);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaGtf2, j) == 6);
const _: () = assert!(size_of::<DetailedDataMonitorRangeFormulaCvt>() == 7);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, version) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, data1) == 1);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, data2) == 2);
const _: () =
    assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, supported_aspects) == 3);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, flags) == 4);
const _: () =
    assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, supported_scalings) == 5);
const _: () =
    assert!(core::mem::offset_of!(DetailedDataMonitorRangeFormulaCvt, preferred_refresh) == 6);
const _: () = assert!(size_of::<DetailedDataMonitorRangeFormula>() == 7);
const _: () = assert!(size_of::<DetailedDataMonitorRange>() == 13);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, min_vfreq) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, max_vfreq) == 1);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, min_hfreq_khz) == 2);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, max_hfreq_khz) == 3);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, pixel_clock_mhz) == 4);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, flags) == 5);
const _: () = assert!(core::mem::offset_of!(DetailedDataMonitorRange, formula) == 6);
const _: () = assert!(size_of::<DetailedDataWpindex>() == 4);
const _: () = assert!(core::mem::offset_of!(DetailedDataWpindex, white_yx_lo) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedDataWpindex, white_x_hi) == 1);
const _: () = assert!(core::mem::offset_of!(DetailedDataWpindex, white_y_hi) == 2);
const _: () = assert!(core::mem::offset_of!(DetailedDataWpindex, gamma) == 3);
const _: () = assert!(size_of::<DetailedDataColorPoint>() == 8);
const _: () = assert!(core::mem::offset_of!(DetailedDataColorPoint, windex1) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedDataColorPoint, wpindex1) == 1);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () = assert!(core::mem::offset_of!(DetailedDataColorPoint, windex2) == 4);
const _: () = assert!(core::mem::offset_of!(DetailedDataColorPoint, wpindex2) == 5);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () = assert!(size_of::<CvtTiming>() == 3);
const _: () = assert!(core::mem::offset_of!(CvtTiming, code) == 0);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () = assert!(size_of::<DetailedNonPixelData>() == 13);
const _: () = assert!(size_of::<DetailedNonPixel>() == 16);
const _: () = assert!(core::mem::offset_of!(DetailedNonPixel, pad1) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedNonPixel, r#type) == 1);
const _: () = assert!(core::mem::offset_of!(DetailedNonPixel, pad2) == 2);
const _: () = assert!(core::mem::offset_of!(DetailedNonPixel, data) == 3);
const _: () = assert!(size_of::<DetailedTimingData>() == 16);
const _: () = assert!(size_of::<DetailedTiming>() == 18);
const _: () = assert!(core::mem::offset_of!(DetailedTiming, pixel_clock) == 0);
const _: () = assert!(core::mem::offset_of!(DetailedTiming, data) == 2);
const _: () = assert!(size_of::<DrmEdidProductId>() == 10);
const _: () = assert!(core::mem::offset_of!(DrmEdidProductId, manufacturer_name) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEdidProductId, product_code) == 2);
const _: () = assert!(core::mem::offset_of!(DrmEdidProductId, serial_number) == 4);
const _: () = assert!(core::mem::offset_of!(DrmEdidProductId, week_of_manufacture) == 8);
const _: () = assert!(core::mem::offset_of!(DrmEdidProductId, year_of_manufacture) == 9);
const _: () = assert!(size_of::<EdidAnon8Anon8>() == 10);
const _: () = assert!(core::mem::offset_of!(EdidAnon8Anon8, mfg_id) == 0);
const _: () = assert!(size_of::<[u8; 2]>() == 2);
const _: () = assert!(core::mem::offset_of!(EdidAnon8Anon8, prod_code) == 2);
const _: () = assert!(size_of::<[u8; 2]>() == 2);
const _: () = assert!(core::mem::offset_of!(EdidAnon8Anon8, serial) == 4);
const _: () = assert!(core::mem::offset_of!(EdidAnon8Anon8, mfg_week) == 8);
const _: () = assert!(core::mem::offset_of!(EdidAnon8Anon8, mfg_year) == 9);
const _: () = assert!(size_of::<EdidAnon8>() == 10);
const _: () = assert!(size_of::<Edid>() == 128);
const _: () = assert!(core::mem::offset_of!(Edid, header) == 0);
const _: () = assert!(size_of::<[u8; 8]>() == 8);
const _: () = assert!(core::mem::offset_of!(Edid, _anon_8) == 8);
const _: () = assert!(core::mem::offset_of!(Edid, version) == 18);
const _: () = assert!(core::mem::offset_of!(Edid, revision) == 19);
const _: () = assert!(core::mem::offset_of!(Edid, input) == 20);
const _: () = assert!(core::mem::offset_of!(Edid, width_cm) == 21);
const _: () = assert!(core::mem::offset_of!(Edid, height_cm) == 22);
const _: () = assert!(core::mem::offset_of!(Edid, gamma) == 23);
const _: () = assert!(core::mem::offset_of!(Edid, features) == 24);
const _: () = assert!(core::mem::offset_of!(Edid, red_green_lo) == 25);
const _: () = assert!(core::mem::offset_of!(Edid, blue_white_lo) == 26);
const _: () = assert!(core::mem::offset_of!(Edid, red_x) == 27);
const _: () = assert!(core::mem::offset_of!(Edid, red_y) == 28);
const _: () = assert!(core::mem::offset_of!(Edid, green_x) == 29);
const _: () = assert!(core::mem::offset_of!(Edid, green_y) == 30);
const _: () = assert!(core::mem::offset_of!(Edid, blue_x) == 31);
const _: () = assert!(core::mem::offset_of!(Edid, blue_y) == 32);
const _: () = assert!(core::mem::offset_of!(Edid, white_x) == 33);
const _: () = assert!(core::mem::offset_of!(Edid, white_y) == 34);
const _: () = assert!(core::mem::offset_of!(Edid, established_timings) == 35);
const _: () = assert!(size_of::<EstTimings>() == 3);
const _: () = assert!(core::mem::offset_of!(Edid, standard_timings) == 38);
const _: () = assert!(size_of::<[StdTiming; 8]>() == 16);
const _: () = assert!(core::mem::offset_of!(Edid, detailed_timings) == 54);
const _: () = assert!(size_of::<[DetailedTiming; 4]>() == 72);
const _: () = assert!(core::mem::offset_of!(Edid, extensions) == 126);
const _: () = assert!(core::mem::offset_of!(Edid, checksum) == 127);
const _: () = assert!(size_of::<DrmEdidIdent>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmEdidIdent, panel_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEdidIdent, name) == 8);
const _: () = assert!(size_of::<CeaSad>() == 4);
const _: () = assert!(core::mem::offset_of!(CeaSad, format) == 0);
const _: () = assert!(core::mem::offset_of!(CeaSad, channels) == 1);
const _: () = assert!(core::mem::offset_of!(CeaSad, freq) == 2);
const _: () = assert!(core::mem::offset_of!(CeaSad, byte2) == 3);
