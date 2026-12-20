// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Port of Linux `drivers/gpu/drm/drm_edid.c`.
//!
//! Source-faithful transcription of Linux 7.2.3: EDID block validation and
//! the DDC read path, the DMT / established / standard / CEA / DisplayID mode
//! derivation, the CTA data-block iterator and its HDMI, HDR, DSC, VCDB and
//! Y420 parsers, the ELD and SAD helpers, the monitor-range and
//! reduced-blanking helpers, and the AVI/vendor infoframe helpers.
//!
//! Deviations:
//! - `struct drm_edid` is private to the C file; it is mirrored here as
//!   [`DrmEdid`] with the same two fields.
//! - The DDC adapter is the drm-kapi `I2cAdapter` Rust object. The
//!   `connector->ddc` pointer is cast to it in [`i2c_transfer`].
//! - The CTA/DisplayID mode tables are generated from the C tables (see the
//!   `TABLES` section at the end of the file); the `struct drm_display_mode`
//!   templates are materialised with [`mode_from_tpl`].
//! - Debug/error output goes through `drm_kapi::print::drm_log_at`
//!   instead of `va_format`.
//! - `drm_edid_load` (CONFIG_DRM_LOAD_EDID_FIRMWARE) is not built on the
//!   x86_64 target; it returns `-ENOENT`, as the disabled path does.

use alloc::{format, string::String};
use core::{
    ffi::{c_char, c_void},
    mem::{ManuallyDrop, zeroed},
    ptr::read_unaligned,
};

use drm_kapi::{
    config::{EINVAL, ENOMEM, ENXIO, GFP_KERNEL},
    i2c::{I2C_M_RD, I2cAdapter, I2cMsg},
    memory::krealloc,
    print::{DrmLogLevel, drm_log_at},
    types::ListHead,
};

use crate::{
    drm_connector_types::{
        DRM_FORCE_OFF, DRM_FORCE_UNSPECIFIED, DRM_OUTPUT_COLOR_FORMAT_RGB444,
        DRM_OUTPUT_COLOR_FORMAT_YCBCR420, DRM_OUTPUT_COLOR_FORMAT_YCBCR422,
        DRM_OUTPUT_COLOR_FORMAT_YCBCR444, DrmConnector, DrmHdmiDscCap, DrmHdmiInfo,
    },
    drm_device_types::DrmDevice,
    drm_displayid_internal_types::{
        DisplayidBlock, DisplayidDetailedTimingBlock, DisplayidDetailedTimings1,
        DisplayidFormulaTimingBlock, DisplayidFormulaTimings9, DisplayidIter, DisplayidTiledBlock,
        DisplayidVesaVendorSpecificBlock,
    },
    drm_edid_types::*,
    drm_modes_types::*,
    drm_print_types::DrmPrinter,
    hdmi_types::*,
    uapi_drm_consts::*,
};

// upstream: include/drm/drm_modes.h DRM_MODE_MATCH_* (drm_match flags)
const DRM_MODE_MATCH_TIMINGS: u32 = 1 << 0;
const DRM_MODE_MATCH_FLAGS: u32 = 1 << 2;
const DRM_MODE_MATCH_ASPECT_RATIO: u32 = 1 << 4;

// upstream: drm_edid.c oui()
#[inline]
fn oui(first: u8, second: u8, third: u8) -> i32 {
    ((first as i32) << 16) | ((second as i32) << 8) | third as i32
}

// upstream: drm_edid.c local defines
const EDID_EST_TIMINGS: usize = 16;
const EDID_STD_TIMINGS: usize = 8;
const EDID_DETAILED_TIMINGS: usize = 4;

const MICROSOFT_IEEE_OUI: i32 = 0xca125c;
const AMD_IEEE_OUI: i32 = 0x00001A;

const AMD_VSDB_V3_PAYLOAD_MIN_LEN: usize = 15;
const AMD_VSDB_V3_PAYLOAD_MAX_LEN: usize = 20;

const LEVEL_DMT: i32 = 0;
const LEVEL_GTF: i32 = 1;
const LEVEL_GTF2: i32 = 2;
const LEVEL_CVT: i32 = 3;

// upstream: include/drm/drm_edid.h enum drm_edid_quirk (the public prefix)
/// Public quirk bit index requesting a DPCD probe for the matched panel.
pub const DRM_EDID_QUIRK_DP_DPCD_PROBE: u32 = 0;
/// Number of public EDID quirks; internal quirk indices start here.
pub const DRM_EDID_QUIRK_NUM: u32 = 1;

// upstream: drm_edid.c enum drm_edid_internal_quirk (continues after the public quirks)
/// Selects the preferred timing by favoring the largest mode, breaking ties toward 60 Hz.
pub const EDID_QUIRK_PREFER_LARGE_60: u32 = DRM_EDID_QUIRK_NUM;
/// Replaces an excessively high detailed-timing clock with a fixed fallback value.
pub const EDID_QUIRK_135_CLOCK_TOO_HIGH: u32 = EDID_QUIRK_PREFER_LARGE_60 + 1;
/// Selects the preferred timing by favoring the largest mode, breaking ties toward 75 Hz.
pub const EDID_QUIRK_PREFER_LARGE_75: u32 = EDID_QUIRK_135_CLOCK_TOO_HIGH + 1;
/// Interprets detailed-timing physical dimensions as centimeters and scales them to millimeters.
pub const EDID_QUIRK_DETAILED_IN_CM: u32 = EDID_QUIRK_PREFER_LARGE_75 + 1;
/// Replaces detailed-timing physical size with the EDID's maximum display size.
pub const EDID_QUIRK_DETAILED_USE_MAXIMUM_SIZE: u32 = EDID_QUIRK_DETAILED_IN_CM + 1;
/// Forces positive horizontal and vertical sync polarity for detailed timings.
pub const EDID_QUIRK_DETAILED_SYNC_PP: u32 = EDID_QUIRK_DETAILED_USE_MAXIMUM_SIZE + 1;
/// Generates a 60 Hz reduced-blanking CVT mode instead of the detailed timing.
pub const EDID_QUIRK_FORCE_REDUCED_BLANKING: u32 = EDID_QUIRK_DETAILED_SYNC_PP + 1;
/// Forces the connector's reported color depth to 8 bits per component.
pub const EDID_QUIRK_FORCE_8BPC: u32 = EDID_QUIRK_FORCE_REDUCED_BLANKING + 1;
/// Forces the connector's reported color depth to 12 bits per component.
pub const EDID_QUIRK_FORCE_12BPC: u32 = EDID_QUIRK_FORCE_8BPC + 1;
/// Forces the connector's reported color depth to 6 bits per component.
pub const EDID_QUIRK_FORCE_6BPC: u32 = EDID_QUIRK_FORCE_12BPC + 1;
/// Forces the connector's reported color depth to 10 bits per component.
pub const EDID_QUIRK_FORCE_10BPC: u32 = EDID_QUIRK_FORCE_6BPC + 1;
/// Marks the connector as a non-desktop display.
pub const EDID_QUIRK_NON_DESKTOP: u32 = EDID_QUIRK_FORCE_10BPC + 1;
/// Caps the connector's maximum DSC bits per pixel at 15.
pub const EDID_QUIRK_CAP_DSC_15BPP: u32 = EDID_QUIRK_NON_DESKTOP + 1;

// upstream: include/drm/drm_edid.h
/// Size in bytes of one EDID block.
pub const EDID_LENGTH: usize = 128;
/// Primary DDC I2C slave address used to read EDID data.
pub const DDC_ADDR: u16 = 0x50;
/// Secondary DDC I2C slave address used by E-DDC and DisplayID reads.
pub const DDC_ADDR2: u16 = 0x52;
/// EDID extension tag for a CEA-861 extension block.
pub const CEA_EXT: u8 = 0x02;
/// EDID extension tag for a Video Timing Block extension.
pub const VTB_EXT: u8 = 0x10;
/// EDID extension tag for a Display Information extension.
pub const DI_EXT: u8 = 0x40;
/// EDID extension tag for a Localized String extension.
pub const LS_EXT: u8 = 0x50;
/// EDID extension tag for a Microdisplay Interface extension.
pub const MI_EXT: u8 = 0x60;
/// EDID extension tag for a DisplayID extension.
pub const DISPLAYID_EXT: u8 = 0x70;

// upstream: drm_edid.c DDC_SEGMENT_ADDR
const DDC_SEGMENT_ADDR: u16 = 0x30;

// upstream: drm_edid.c module_param edid_fixup (default; the parameter is 0400)
const EDID_FIXUP_DEFAULT: i32 = 6;

// upstream: drm_edid.c struct drm_edid_ident / DRM_EDID_IDENT_INIT (see drm_edid_types)

// Log helpers: the kernel-log replacement for pr_debug/pr_notice/DRM_DEBUG_KMS.
macro_rules! edid_dbg {
    ($($arg:tt)*) => {
        drm_log_at(DrmLogLevel::Debug, "drm_edid", file!(), line!(), &format!($($arg)*))
    };
}
macro_rules! edid_notice {
    ($($arg:tt)*) => {
        drm_log_at(DrmLogLevel::Info, "drm_edid", file!(), line!(), &format!($($arg)*))
    };
}
macro_rules! edid_warn {
    ($($arg:tt)*) => {
        drm_log_at(DrmLogLevel::Warn, "drm_edid", file!(), line!(), &format!($($arg)*))
    };
}

#[inline]
const fn bit(n: u32) -> u32 {
    1 << n
}

// upstream: include/drm/drm_edid.h drm_edid_encode_panel_id()
const fn encode_panel_id(c0: char, c1: char, c2: char, product_id: u32) -> u32 {
    ((((c0 as u32) - ('@' as u32)) & 0x1f) << 26)
        | ((((c1 as u32) - ('@' as u32)) & 0x1f) << 21)
        | ((((c2 as u32) - ('@' as u32)) & 0x1f) << 16)
        | (product_id & 0xffff)
}

// upstream: drm_edid.c struct edid_quirk
#[derive(Clone, Copy)]
/// EDID quirk-table entry pairing an encoded panel ID with quirk bits.
pub struct EdidQuirk {
    /// Encoded manufacturer and product panel identifier.
    pub panel_id: u32,
    /// Bitmask of EDID quirk indices to apply to the panel.
    pub quirks: u32,
}

// upstream: drm_edid.c struct minimode
#[derive(Clone, Copy)]
/// Compact timing descriptor used by the established-timing tables.
pub struct Minimode {
    /// Horizontal active pixels.
    pub w: i16,
    /// Vertical active lines.
    pub h: i16,
    /// Refresh rate in Hz.
    pub r: i16,
    /// Nonzero when the mode uses reduced blanking.
    pub rb: i16,
}

// upstream: drm_edid.c struct stereo_mandatory_mode
#[derive(Clone, Copy)]
/// Mandatory 3D stereo mode descriptor.
pub struct StereoMandatoryMode {
    /// Horizontal active pixels.
    pub width: i32,
    /// Vertical active lines.
    pub height: i32,
    /// Refresh rate in Hz.
    pub vrefresh: i32,
    /// DRM mode flags including interlace and 3D layout.
    pub flags: u32,
}

// upstream: drm_edid.c struct drm_edid (private to the C file)
#[repr(C)]
/// EDID image holding its allocation size and first block pointer.
pub struct DrmEdid {
    /// Size allocated for edid.
    pub size: usize,
    /// Pointer to the first block of the raw EDID image.
    pub edid: *const Edid,
}

// upstream: drm_edid.c struct drm_edid_match_closure
#[repr(C)]
/// Callback context used when matching an identifier against an EDID image.
pub struct DrmEdidMatchClosure {
    /// Identifier being matched.
    pub ident: *const DrmEdidIdent,
    /// Set to `true` once a matching identifier is found.
    pub matched: bool,
}

// upstream: drm_edid.c struct detailed_mode_closure
#[repr(C)]
/// Callback context used while extracting detailed timing modes from EDID blocks.
pub struct DetailedModeClosure {
    /// Connector receiving modes and display information.
    pub connector: *mut DrmConnector,
    /// EDID image whose descriptors are being parsed.
    pub drm_edid: *const DrmEdid,
    /// Whether the next mode added should be marked preferred.
    pub preferred: bool,
    /// Number of modes added during descriptor traversal.
    pub modes: i32,
}

// upstream: drm_edid.c struct cea_db (variable-length tag/length block)
#[repr(C)]
/// Variable-length CTA-861 data block with a tag/length byte and payload.
pub struct CeaDb {
    /// Header byte with the tag in bits 7:5 and payload length in bits 4:0.
    pub tag_length: u8,
    /// Start of the variable-length data block payload.
    pub data: [u8; 0],
}

// upstream: drm_edid.c struct drm_edid_iter
#[repr(C)]
/// Block iterator over an EDID image.
pub struct DrmEdidIter {
    /// EDID image being iterated.
    pub drm_edid: *const DrmEdid,
    /// Current block index.
    pub index: i32,
}

// upstream: drm_edid.c struct amd_vsdb_v3_payload (packed)
#[repr(C, packed)]
/// Packed AMD vendor-specific data-block version 3 payload.
pub struct AmdVsdbV3Payload {
    /// AMD IEEE OUI bytes in little-endian order.
    pub oui: [u8; 3],
    /// AMD VSDB payload version (expected value 3).
    pub version: u8,
    /// Feature capability bits; bit 6 advertises FreeSync replay mode.
    pub feature_caps: u8,
    /// Reserved payload bytes.
    pub rsvd0: [u8; 3],
    /// Color-space and EOTF bits; bits 7:6 encode panel type.
    pub cs_eotf_support: u8,
    /// Raw maximum luminance value for luminance range 1.
    pub lum1_max: u8,
    /// Raw minimum luminance value for luminance range 1.
    pub lum1_min: u8,
    /// Raw maximum luminance value for luminance range 2.
    pub lum2_max: u8,
    /// Raw minimum luminance value for luminance range 2.
    pub lum2_min: u8,
    /// Reserved payload bytes after the luminance fields.
    pub rsvd1: [u8; 2],
    /// Optional trailing bytes beyond the minimum version 3 payload.
    pub extra: [u8; AMD_VSDB_V3_PAYLOAD_MAX_LEN - AMD_VSDB_V3_PAYLOAD_MIN_LEN],
}

/// A `struct drm_display_mode` static initialiser (`DRM_MODE()` plus the
/// optional `.picture_aspect_ratio`), materialised per use by [`mode_from_tpl`].
// upstream: include/drm/drm_modes.h DRM_MODE()
#[derive(Clone, Copy)]
pub struct ModeTpl {
    /// Human-readable mode name.
    pub name: &'static str,
    /// Mode-type bitmask such as `DRM_MODE_TYPE_DRIVER`.
    pub r#type: u32,
    /// Pixel clock in kHz.
    pub clock: i32,
    /// Horizontal visible pixels.
    pub hdisplay: u16,
    /// Horizontal sync start position in pixels.
    pub hsync_start: u16,
    /// Horizontal sync end position in pixels.
    pub hsync_end: u16,
    /// Total horizontal pixels per scan line.
    pub htotal: u16,
    /// Horizontal skew in pixels.
    pub hskew: u16,
    /// Vertical visible scan lines.
    pub vdisplay: u16,
    /// Vertical sync start line.
    pub vsync_start: u16,
    /// Vertical sync end line.
    pub vsync_end: u16,
    /// Total vertical lines per frame.
    pub vtotal: u16,
    /// Vertical scan-doubling factor.
    pub vscan: u16,
    /// DRM mode flags describing sync polarity, interlace, and stereo layout.
    pub flags: u32,
    /// Optional HDMI picture aspect-ratio value.
    pub picture_aspect_ratio: HdmiPictureAspect,
}

impl ModeTpl {
    /// The C `{ }` entry: every field zero.
    pub const ZERO: ModeTpl = mt(
        "",
        0,
        0,
        [0, 0, 0, 0, 0],
        [0, 0, 0, 0, 0],
        0,
        HDMI_PICTURE_ASPECT_NONE,
    );
}

// Group the horizontal and vertical timing columns without changing the mode data.
const fn mt(
    name: &'static str,
    r#type: u32,
    clock: i32,
    horizontal: [u16; 5],
    vertical: [u16; 5],
    flags: u32,
    picture_aspect_ratio: HdmiPictureAspect,
) -> ModeTpl {
    let [hdisplay, hsync_start, hsync_end, htotal, hskew] = horizontal;
    let [vdisplay, vsync_start, vsync_end, vtotal, vscan] = vertical;
    ModeTpl {
        name,
        r#type,
        clock,
        hdisplay,
        hsync_start,
        hsync_end,
        htotal,
        hskew,
        vdisplay,
        vsync_start,
        vsync_end,
        vtotal,
        vscan,
        flags,
        picture_aspect_ratio,
    }
}

/// Materialise a `struct drm_display_mode` from its static template.
// upstream: include/drm/drm_modes.h DRM_MODE() designated initialiser
pub fn mode_from_tpl(t: &ModeTpl) -> DrmDisplayMode {
    // SAFETY: `DrmDisplayMode` is a plain `#[repr(C)]` struct composed of primitive scalar
    // fields and byte arrays, with no invalid bit patterns or non-zero niches. An all-zero
    // byte image represents valid initialization and mirrors kernel kzalloc.
    let mut m: DrmDisplayMode = unsafe { zeroed() };
    for (i, b) in t.name.bytes().take(31).enumerate() {
        m.name[i] = b as c_char;
    }
    m.status = MODE_OK;
    m.r#type = t.r#type as u8;
    m.clock = t.clock;
    m.hdisplay = t.hdisplay;
    m.hsync_start = t.hsync_start;
    m.hsync_end = t.hsync_end;
    m.htotal = t.htotal;
    m.hskew = t.hskew;
    m.vdisplay = t.vdisplay;
    m.vsync_start = t.vsync_start;
    m.vsync_end = t.vsync_end;
    m.vtotal = t.vtotal;
    m.vscan = t.vscan;
    m.flags = t.flags;
    m.picture_aspect_ratio = t.picture_aspect_ratio;
    m
}

// ---------------------------------------------------------------------------
// TABLES: generated from drm_edid.c by the B1d table script (see module header).
// ---------------------------------------------------------------------------

// upstream: drm_edid.c drm_dmt_modes[]
#[rustfmt::skip]
static DRM_DMT_MODES: [ModeTpl; 88] = [
    mt("640x350", DRM_MODE_TYPE_DRIVER, 31500, [640, 672, 736, 832, 0], [350, 382, 385, 445, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x400", DRM_MODE_TYPE_DRIVER, 31500, [640, 672, 736, 832, 0], [400, 401, 404, 445, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("720x400", DRM_MODE_TYPE_DRIVER, 35500, [720, 756, 828, 936, 0], [400, 401, 404, 446, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 25175, [640, 656, 752, 800, 0], [480, 490, 492, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 31500, [640, 664, 704, 832, 0], [480, 489, 492, 520, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 31500, [640, 656, 720, 840, 0], [480, 481, 484, 500, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 36000, [640, 696, 752, 832, 0], [480, 481, 484, 509, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 36000, [800, 824, 896, 1024, 0], [600, 601, 603, 625, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 40000, [800, 840, 968, 1056, 0], [600, 601, 605, 628, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 50000, [800, 856, 976, 1040, 0], [600, 637, 643, 666, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 49500, [800, 816, 896, 1056, 0], [600, 601, 604, 625, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 56250, [800, 832, 896, 1048, 0], [600, 601, 604, 631, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 73250, [800, 848, 880, 960, 0], [600, 603, 607, 636, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("848x480", DRM_MODE_TYPE_DRIVER, 33750, [848, 864, 976, 1088, 0], [480, 486, 494, 517, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768i", DRM_MODE_TYPE_DRIVER, 44900, [1024, 1032, 1208, 1264, 0], [768, 768, 776, 817, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 65000, [1024, 1048, 1184, 1344, 0], [768, 771, 777, 806, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 75000, [1024, 1048, 1184, 1328, 0], [768, 771, 777, 806, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 78750, [1024, 1040, 1136, 1312, 0], [768, 769, 772, 800, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 94500, [1024, 1072, 1168, 1376, 0], [768, 769, 772, 808, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 115500, [1024, 1072, 1104, 1184, 0], [768, 771, 775, 813, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1152x864", DRM_MODE_TYPE_DRIVER, 108000, [1152, 1216, 1344, 1600, 0], [864, 865, 868, 900, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 1390, 1430, 1650, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x768", DRM_MODE_TYPE_DRIVER, 68250, [1280, 1328, 1360, 1440, 0], [768, 771, 778, 790, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x768", DRM_MODE_TYPE_DRIVER, 79500, [1280, 1344, 1472, 1664, 0], [768, 771, 778, 798, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x768", DRM_MODE_TYPE_DRIVER, 102250, [1280, 1360, 1488, 1696, 0], [768, 771, 778, 805, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x768", DRM_MODE_TYPE_DRIVER, 117500, [1280, 1360, 1496, 1712, 0], [768, 771, 778, 809, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x768", DRM_MODE_TYPE_DRIVER, 140250, [1280, 1328, 1360, 1440, 0], [768, 771, 778, 813, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x800", DRM_MODE_TYPE_DRIVER, 71000, [1280, 1328, 1360, 1440, 0], [800, 803, 809, 823, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x800", DRM_MODE_TYPE_DRIVER, 83500, [1280, 1352, 1480, 1680, 0], [800, 803, 809, 831, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x800", DRM_MODE_TYPE_DRIVER, 106500, [1280, 1360, 1488, 1696, 0], [800, 803, 809, 838, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x800", DRM_MODE_TYPE_DRIVER, 122500, [1280, 1360, 1496, 1712, 0], [800, 803, 809, 843, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x800", DRM_MODE_TYPE_DRIVER, 146250, [1280, 1328, 1360, 1440, 0], [800, 803, 809, 847, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x960", DRM_MODE_TYPE_DRIVER, 108000, [1280, 1376, 1488, 1800, 0], [960, 961, 964, 1000, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x960", DRM_MODE_TYPE_DRIVER, 148500, [1280, 1344, 1504, 1728, 0], [960, 961, 964, 1011, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x960", DRM_MODE_TYPE_DRIVER, 175500, [1280, 1328, 1360, 1440, 0], [960, 963, 967, 1017, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x1024", DRM_MODE_TYPE_DRIVER, 108000, [1280, 1328, 1440, 1688, 0], [1024, 1025, 1028, 1066, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x1024", DRM_MODE_TYPE_DRIVER, 135000, [1280, 1296, 1440, 1688, 0], [1024, 1025, 1028, 1066, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x1024", DRM_MODE_TYPE_DRIVER, 157500, [1280, 1344, 1504, 1728, 0], [1024, 1025, 1028, 1072, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x1024", DRM_MODE_TYPE_DRIVER, 187250, [1280, 1328, 1360, 1440, 0], [1024, 1027, 1034, 1084, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1360x768", DRM_MODE_TYPE_DRIVER, 85500, [1360, 1424, 1536, 1792, 0], [768, 771, 777, 795, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1360x768", DRM_MODE_TYPE_DRIVER, 148250, [1360, 1408, 1440, 1520, 0], [768, 771, 776, 813, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1366x768", DRM_MODE_TYPE_DRIVER, 85500, [1366, 1436, 1579, 1792, 0], [768, 771, 774, 798, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1366x768", DRM_MODE_TYPE_DRIVER, 72000, [1366, 1380, 1436, 1500, 0], [768, 769, 772, 800, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1400x1050", DRM_MODE_TYPE_DRIVER, 101000, [1400, 1448, 1480, 1560, 0], [1050, 1053, 1057, 1080, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1400x1050", DRM_MODE_TYPE_DRIVER, 121750, [1400, 1488, 1632, 1864, 0], [1050, 1053, 1057, 1089, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1400x1050", DRM_MODE_TYPE_DRIVER, 156000, [1400, 1504, 1648, 1896, 0], [1050, 1053, 1057, 1099, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1400x1050", DRM_MODE_TYPE_DRIVER, 179500, [1400, 1504, 1656, 1912, 0], [1050, 1053, 1057, 1105, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1400x1050", DRM_MODE_TYPE_DRIVER, 208000, [1400, 1448, 1480, 1560, 0], [1050, 1053, 1057, 1112, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1440x900", DRM_MODE_TYPE_DRIVER, 88750, [1440, 1488, 1520, 1600, 0], [900, 903, 909, 926, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1440x900", DRM_MODE_TYPE_DRIVER, 106500, [1440, 1520, 1672, 1904, 0], [900, 903, 909, 934, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1440x900", DRM_MODE_TYPE_DRIVER, 136750, [1440, 1536, 1688, 1936, 0], [900, 903, 909, 942, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1440x900", DRM_MODE_TYPE_DRIVER, 157000, [1440, 1544, 1696, 1952, 0], [900, 903, 909, 948, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1440x900", DRM_MODE_TYPE_DRIVER, 182750, [1440, 1488, 1520, 1600, 0], [900, 903, 909, 953, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x900", DRM_MODE_TYPE_DRIVER, 108000, [1600, 1624, 1704, 1800, 0], [900, 901, 904, 1000, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x1200", DRM_MODE_TYPE_DRIVER, 162000, [1600, 1664, 1856, 2160, 0], [1200, 1201, 1204, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x1200", DRM_MODE_TYPE_DRIVER, 175500, [1600, 1664, 1856, 2160, 0], [1200, 1201, 1204, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x1200", DRM_MODE_TYPE_DRIVER, 189000, [1600, 1664, 1856, 2160, 0], [1200, 1201, 1204, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x1200", DRM_MODE_TYPE_DRIVER, 202500, [1600, 1664, 1856, 2160, 0], [1200, 1201, 1204, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x1200", DRM_MODE_TYPE_DRIVER, 229500, [1600, 1664, 1856, 2160, 0], [1200, 1201, 1204, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1600x1200", DRM_MODE_TYPE_DRIVER, 268250, [1600, 1648, 1680, 1760, 0], [1200, 1203, 1207, 1271, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1680x1050", DRM_MODE_TYPE_DRIVER, 119000, [1680, 1728, 1760, 1840, 0], [1050, 1053, 1059, 1080, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1680x1050", DRM_MODE_TYPE_DRIVER, 146250, [1680, 1784, 1960, 2240, 0], [1050, 1053, 1059, 1089, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1680x1050", DRM_MODE_TYPE_DRIVER, 187000, [1680, 1800, 1976, 2272, 0], [1050, 1053, 1059, 1099, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1680x1050", DRM_MODE_TYPE_DRIVER, 214750, [1680, 1808, 1984, 2288, 0], [1050, 1053, 1059, 1105, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1680x1050", DRM_MODE_TYPE_DRIVER, 245500, [1680, 1728, 1760, 1840, 0], [1050, 1053, 1059, 1112, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1792x1344", DRM_MODE_TYPE_DRIVER, 204750, [1792, 1920, 2120, 2448, 0], [1344, 1345, 1348, 1394, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1792x1344", DRM_MODE_TYPE_DRIVER, 261000, [1792, 1888, 2104, 2456, 0], [1344, 1345, 1348, 1417, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1792x1344", DRM_MODE_TYPE_DRIVER, 333250, [1792, 1840, 1872, 1952, 0], [1344, 1347, 1351, 1423, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1856x1392", DRM_MODE_TYPE_DRIVER, 218250, [1856, 1952, 2176, 2528, 0], [1392, 1393, 1396, 1439, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1856x1392", DRM_MODE_TYPE_DRIVER, 288000, [1856, 1984, 2208, 2560, 0], [1392, 1393, 1396, 1500, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1856x1392", DRM_MODE_TYPE_DRIVER, 356500, [1856, 1904, 1936, 2016, 0], [1392, 1395, 1399, 1474, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1200", DRM_MODE_TYPE_DRIVER, 154000, [1920, 1968, 2000, 2080, 0], [1200, 1203, 1209, 1235, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1200", DRM_MODE_TYPE_DRIVER, 193250, [1920, 2056, 2256, 2592, 0], [1200, 1203, 1209, 1245, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1200", DRM_MODE_TYPE_DRIVER, 245250, [1920, 2056, 2264, 2608, 0], [1200, 1203, 1209, 1255, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1200", DRM_MODE_TYPE_DRIVER, 281250, [1920, 2064, 2272, 2624, 0], [1200, 1203, 1209, 1262, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1200", DRM_MODE_TYPE_DRIVER, 317000, [1920, 1968, 2000, 2080, 0], [1200, 1203, 1209, 1271, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1440", DRM_MODE_TYPE_DRIVER, 234000, [1920, 2048, 2256, 2600, 0], [1440, 1441, 1444, 1500, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1440", DRM_MODE_TYPE_DRIVER, 297000, [1920, 2064, 2288, 2640, 0], [1440, 1441, 1444, 1500, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1920x1440", DRM_MODE_TYPE_DRIVER, 380500, [1920, 1968, 2000, 2080, 0], [1440, 1443, 1447, 1525, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("2048x1152", DRM_MODE_TYPE_DRIVER, 162000, [2048, 2074, 2154, 2250, 0], [1152, 1153, 1156, 1200, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("2560x1600", DRM_MODE_TYPE_DRIVER, 268500, [2560, 2608, 2640, 2720, 0], [1600, 1603, 1609, 1646, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("2560x1600", DRM_MODE_TYPE_DRIVER, 348500, [2560, 2752, 3032, 3504, 0], [1600, 1603, 1609, 1658, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("2560x1600", DRM_MODE_TYPE_DRIVER, 443250, [2560, 2768, 3048, 3536, 0], [1600, 1603, 1609, 1672, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("2560x1600", DRM_MODE_TYPE_DRIVER, 505250, [2560, 2768, 3048, 3536, 0], [1600, 1603, 1609, 1682, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("2560x1600", DRM_MODE_TYPE_DRIVER, 552750, [2560, 2608, 2640, 2720, 0], [1600, 1603, 1609, 1694, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 556744, [4096, 4104, 4136, 4176, 0], [2160, 2208, 2216, 2222, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 556188, [4096, 4104, 4136, 4176, 0], [2160, 2208, 2216, 2222, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
];

// upstream: drm_edid.c edid_est_modes[]
#[rustfmt::skip]
static EDID_EST_MODES: [ModeTpl; 17] = [
    mt("800x600", DRM_MODE_TYPE_DRIVER, 40000, [800, 840, 968, 1056, 0], [600, 601, 605, 628, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 36000, [800, 824, 896, 1024, 0], [600, 601, 603, 625, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 31500, [640, 656, 720, 840, 0], [480, 481, 484, 500, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 31500, [640, 664, 704, 832, 0], [480, 489, 492, 520, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 30240, [640, 704, 768, 864, 0], [480, 483, 486, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("640x480", DRM_MODE_TYPE_DRIVER, 25175, [640, 656, 752, 800, 0], [480, 490, 492, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("720x400", DRM_MODE_TYPE_DRIVER, 35500, [720, 738, 846, 900, 0], [400, 421, 423, 449, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("720x400", DRM_MODE_TYPE_DRIVER, 28320, [720, 738, 846, 900, 0], [400, 412, 414, 449, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1280x1024", DRM_MODE_TYPE_DRIVER, 135000, [1280, 1296, 1440, 1688, 0], [1024, 1025, 1028, 1066, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 78750, [1024, 1040, 1136, 1312, 0], [768, 769, 772, 800, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 75000, [1024, 1048, 1184, 1328, 0], [768, 771, 777, 806, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768", DRM_MODE_TYPE_DRIVER, 65000, [1024, 1048, 1184, 1344, 0], [768, 771, 777, 806, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1024x768i", DRM_MODE_TYPE_DRIVER, 44900, [1024, 1032, 1208, 1264, 0], [768, 768, 776, 817, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_NONE),
    mt("832x624", DRM_MODE_TYPE_DRIVER, 57284, [832, 864, 928, 1152, 0], [624, 625, 628, 667, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 49500, [800, 816, 896, 1056, 0], [600, 601, 604, 625, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("800x600", DRM_MODE_TYPE_DRIVER, 50000, [800, 856, 976, 1040, 0], [600, 637, 643, 666, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
    mt("1152x864", DRM_MODE_TYPE_DRIVER, 108000, [1152, 1216, 1344, 1600, 0], [864, 865, 868, 900, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_NONE),
];

// upstream: drm_edid.c edid_cea_modes_1[]
#[rustfmt::skip]
static EDID_CEA_MODES_1: [ModeTpl; 127] = [
    mt("640x480", DRM_MODE_TYPE_DRIVER, 25175, [640, 656, 752, 800, 0], [480, 490, 492, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480", DRM_MODE_TYPE_DRIVER, 27000, [720, 736, 798, 858, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480", DRM_MODE_TYPE_DRIVER, 27000, [720, 736, 798, 858, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 1390, 1430, 1650, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080i", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1094, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("720x480i", DRM_MODE_TYPE_DRIVER, 13500, [720, 739, 801, 858, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480i", DRM_MODE_TYPE_DRIVER, 13500, [720, 739, 801, 858, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("720x240", DRM_MODE_TYPE_DRIVER, 13500, [720, 739, 801, 858, 0], [240, 244, 247, 262, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x240", DRM_MODE_TYPE_DRIVER, 13500, [720, 739, 801, 858, 0], [240, 244, 247, 262, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("2880x480i", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2956, 3204, 3432, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_4_3),
    mt("2880x480i", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2956, 3204, 3432, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("2880x240", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2956, 3204, 3432, 0], [240, 244, 247, 262, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("2880x240", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2956, 3204, 3432, 0], [240, 244, 247, 262, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1440x480", DRM_MODE_TYPE_DRIVER, 54000, [1440, 1472, 1596, 1716, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("1440x480", DRM_MODE_TYPE_DRIVER, 54000, [1440, 1472, 1596, 1716, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x576", DRM_MODE_TYPE_DRIVER, 27000, [720, 732, 796, 864, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x576", DRM_MODE_TYPE_DRIVER, 27000, [720, 732, 796, 864, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 1720, 1760, 1980, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080i", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1094, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("720x576i", DRM_MODE_TYPE_DRIVER, 13500, [720, 732, 795, 864, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x576i", DRM_MODE_TYPE_DRIVER, 13500, [720, 732, 795, 864, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("720x288", DRM_MODE_TYPE_DRIVER, 13500, [720, 732, 795, 864, 0], [288, 290, 293, 312, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x288", DRM_MODE_TYPE_DRIVER, 13500, [720, 732, 795, 864, 0], [288, 290, 293, 312, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("2880x576i", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2928, 3180, 3456, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_4_3),
    mt("2880x576i", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2928, 3180, 3456, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("2880x288", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2928, 3180, 3456, 0], [288, 290, 293, 312, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("2880x288", DRM_MODE_TYPE_DRIVER, 54000, [2880, 2928, 3180, 3456, 0], [288, 290, 293, 312, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1440x576", DRM_MODE_TYPE_DRIVER, 54000, [1440, 1464, 1592, 1728, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("1440x576", DRM_MODE_TYPE_DRIVER, 54000, [1440, 1464, 1592, 1728, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2558, 2602, 2750, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("2880x480", DRM_MODE_TYPE_DRIVER, 108000, [2880, 2944, 3192, 3432, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("2880x480", DRM_MODE_TYPE_DRIVER, 108000, [2880, 2944, 3192, 3432, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("2880x576", DRM_MODE_TYPE_DRIVER, 108000, [2880, 2928, 3184, 3456, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("2880x576", DRM_MODE_TYPE_DRIVER, 108000, [2880, 2928, 3184, 3456, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080i", DRM_MODE_TYPE_DRIVER, 72000, [1920, 1952, 2120, 2304, 0], [1080, 1126, 1136, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080i", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1094, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 148500, [1280, 1720, 1760, 1980, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x576", DRM_MODE_TYPE_DRIVER, 54000, [720, 732, 796, 864, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x576", DRM_MODE_TYPE_DRIVER, 54000, [720, 732, 796, 864, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x576i", DRM_MODE_TYPE_DRIVER, 27000, [720, 732, 795, 864, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x576i", DRM_MODE_TYPE_DRIVER, 27000, [720, 732, 795, 864, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080i", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1094, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_INTERLACE, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 148500, [1280, 1390, 1430, 1650, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x480", DRM_MODE_TYPE_DRIVER, 54000, [720, 736, 798, 858, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480", DRM_MODE_TYPE_DRIVER, 54000, [720, 736, 798, 858, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x480i", DRM_MODE_TYPE_DRIVER, 27000, [720, 739, 801, 858, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480i", DRM_MODE_TYPE_DRIVER, 27000, [720, 739, 801, 858, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("720x576", DRM_MODE_TYPE_DRIVER, 108000, [720, 732, 796, 864, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x576", DRM_MODE_TYPE_DRIVER, 108000, [720, 732, 796, 864, 0], [576, 581, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x576i", DRM_MODE_TYPE_DRIVER, 54000, [720, 732, 795, 864, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x576i", DRM_MODE_TYPE_DRIVER, 54000, [720, 732, 795, 864, 0], [576, 580, 586, 625, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("720x480", DRM_MODE_TYPE_DRIVER, 108000, [720, 736, 798, 858, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480", DRM_MODE_TYPE_DRIVER, 108000, [720, 736, 798, 858, 0], [480, 489, 495, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("720x480i", DRM_MODE_TYPE_DRIVER, 54000, [720, 739, 801, 858, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_4_3),
    mt("720x480i", DRM_MODE_TYPE_DRIVER, 54000, [720, 739, 801, 858, 0], [480, 488, 494, 525, 0], DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC | DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_DBLCLK, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 59400, [1280, 3040, 3080, 3300, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 3700, 3740, 3960, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 3040, 3080, 3300, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 297000, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 297000, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 59400, [1280, 3040, 3080, 3300, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 3700, 3740, 3960, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 3040, 3080, 3300, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 1720, 1760, 1980, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 74250, [1280, 1390, 1430, 1650, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 148500, [1280, 1720, 1760, 1980, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 148500, [1280, 1390, 1430, 1650, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2558, 2602, 2750, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 74250, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 297000, [1920, 2448, 2492, 2640, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 297000, [1920, 2008, 2052, 2200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 59400, [1680, 3040, 3080, 3300, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 59400, [1680, 2908, 2948, 3168, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 59400, [1680, 2380, 2420, 2640, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 82500, [1680, 1940, 1980, 2200, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 99000, [1680, 1940, 1980, 2200, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 165000, [1680, 1740, 1780, 2000, 0], [720, 725, 730, 825, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 198000, [1680, 1740, 1780, 2000, 0], [720, 725, 730, 825, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 99000, [2560, 3558, 3602, 3750, 0], [1080, 1084, 1089, 1100, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 90000, [2560, 3008, 3052, 3200, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 118800, [2560, 3328, 3372, 3520, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 185625, [2560, 3108, 3152, 3300, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 198000, [2560, 2808, 2852, 3000, 0], [1080, 1084, 1089, 1100, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 371250, [2560, 2778, 2822, 2970, 0], [1080, 1084, 1089, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 495000, [2560, 3108, 3152, 3300, 0], [1080, 1084, 1089, 1250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 594000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 594000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 297000, [4096, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 297000, [4096, 5064, 5152, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 297000, [4096, 4184, 4272, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 594000, [4096, 5064, 5152, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 594000, [4096, 4184, 4272, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 594000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 594000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 90000, [1280, 2240, 2280, 2500, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1280x720", DRM_MODE_TYPE_DRIVER, 90000, [1280, 2240, 2280, 2500, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1680x720", DRM_MODE_TYPE_DRIVER, 99000, [1680, 2490, 2530, 2750, 0], [720, 725, 730, 750, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2558, 2602, 2750, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, [1920, 2558, 2602, 2750, 0], [1080, 1084, 1089, 1125, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("2560x1080", DRM_MODE_TYPE_DRIVER, 198000, [2560, 3558, 3602, 3750, 0], [1080, 1084, 1089, 1100, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 594000, [3840, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 594000, [4096, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 594000, [3840, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 1188000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 1188000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 1188000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 1188000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 396000, [5120, 7116, 7204, 7500, 0], [2160, 2168, 2178, 2200, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 396000, [5120, 6816, 6904, 7200, 0], [2160, 2168, 2178, 2200, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 396000, [5120, 5784, 5872, 6000, 0], [2160, 2168, 2178, 2200, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 742500, [5120, 5866, 5954, 6250, 0], [2160, 2168, 2178, 2475, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 742500, [5120, 6216, 6304, 6600, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 742500, [5120, 5284, 5372, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 1485000, [5120, 6216, 6304, 6600, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
];

// upstream: drm_edid.c edid_cea_modes_193[]
#[rustfmt::skip]
static EDID_CEA_MODES_193: [ModeTpl; 27] = [
    mt("5120x2160", DRM_MODE_TYPE_DRIVER, 1485000, [5120, 5284, 5372, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 1188000, [7680, 10232, 10408, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 1188000, [7680, 10032, 10208, 10800, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 1188000, [7680, 8232, 8408, 9000, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 2376000, [7680, 10232, 10408, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 2376000, [7680, 10032, 10208, 10800, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 2376000, [7680, 8232, 8408, 9000, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 4752000, [7680, 9792, 9968, 10560, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 4752000, [7680, 8032, 8208, 8800, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 1188000, [7680, 10232, 10408, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 1188000, [7680, 10032, 10208, 10800, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 1188000, [7680, 8232, 8408, 9000, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 2376000, [7680, 10232, 10408, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 2376000, [7680, 10032, 10208, 10800, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 2376000, [7680, 8232, 8408, 9000, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 4752000, [7680, 9792, 9968, 10560, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("7680x4320", DRM_MODE_TYPE_DRIVER, 4752000, [7680, 8032, 8208, 8800, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 1485000, [10240, 11732, 11908, 12500, 0], [4320, 4336, 4356, 4950, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 1485000, [10240, 12732, 12908, 13500, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 1485000, [10240, 10528, 10704, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 2970000, [10240, 11732, 11908, 12500, 0], [4320, 4336, 4356, 4950, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 2970000, [10240, 12732, 12908, 13500, 0], [4320, 4336, 4356, 4400, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 2970000, [10240, 10528, 10704, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 5940000, [10240, 12432, 12608, 13200, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("10240x4320", DRM_MODE_TYPE_DRIVER, 5940000, [10240, 10528, 10704, 11000, 0], [4320, 4336, 4356, 4500, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_64_27),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 1188000, [4096, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 1188000, [4096, 4184, 4272, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
];

// upstream: drm_edid.c edid_4k_modes[]
#[rustfmt::skip]
static EDID_4K_MODES: [ModeTpl; 5] = [
    ModeTpl::ZERO,
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 4016, 4104, 4400, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 4896, 4984, 5280, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("3840x2160", DRM_MODE_TYPE_DRIVER, 297000, [3840, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_16_9),
    mt("4096x2160", DRM_MODE_TYPE_DRIVER, 297000, [4096, 5116, 5204, 5500, 0], [2160, 2168, 2178, 2250, 0], DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC, HDMI_PICTURE_ASPECT_256_135),
];

// upstream: drm_edid.c est3_modes[]
#[rustfmt::skip]
static EST3_MODES: [Minimode; 44] = [
    Minimode { w: 640, h: 350, r: 85, rb: 0 },
    Minimode { w: 640, h: 400, r: 85, rb: 0 },
    Minimode { w: 720, h: 400, r: 85, rb: 0 },
    Minimode { w: 640, h: 480, r: 85, rb: 0 },
    Minimode { w: 848, h: 480, r: 60, rb: 0 },
    Minimode { w: 800, h: 600, r: 85, rb: 0 },
    Minimode { w: 1024, h: 768, r: 85, rb: 0 },
    Minimode { w: 1152, h: 864, r: 75, rb: 0 },
    Minimode { w: 1280, h: 768, r: 60, rb: 1 },
    Minimode { w: 1280, h: 768, r: 60, rb: 0 },
    Minimode { w: 1280, h: 768, r: 75, rb: 0 },
    Minimode { w: 1280, h: 768, r: 85, rb: 0 },
    Minimode { w: 1280, h: 960, r: 60, rb: 0 },
    Minimode { w: 1280, h: 960, r: 85, rb: 0 },
    Minimode { w: 1280, h: 1024, r: 60, rb: 0 },
    Minimode { w: 1280, h: 1024, r: 85, rb: 0 },
    Minimode { w: 1360, h: 768, r: 60, rb: 0 },
    Minimode { w: 1440, h: 900, r: 60, rb: 1 },
    Minimode { w: 1440, h: 900, r: 60, rb: 0 },
    Minimode { w: 1440, h: 900, r: 75, rb: 0 },
    Minimode { w: 1440, h: 900, r: 85, rb: 0 },
    Minimode { w: 1400, h: 1050, r: 60, rb: 1 },
    Minimode { w: 1400, h: 1050, r: 60, rb: 0 },
    Minimode { w: 1400, h: 1050, r: 75, rb: 0 },
    Minimode { w: 1400, h: 1050, r: 85, rb: 0 },
    Minimode { w: 1680, h: 1050, r: 60, rb: 1 },
    Minimode { w: 1680, h: 1050, r: 60, rb: 0 },
    Minimode { w: 1680, h: 1050, r: 75, rb: 0 },
    Minimode { w: 1680, h: 1050, r: 85, rb: 0 },
    Minimode { w: 1600, h: 1200, r: 60, rb: 0 },
    Minimode { w: 1600, h: 1200, r: 65, rb: 0 },
    Minimode { w: 1600, h: 1200, r: 70, rb: 0 },
    Minimode { w: 1600, h: 1200, r: 75, rb: 0 },
    Minimode { w: 1600, h: 1200, r: 85, rb: 0 },
    Minimode { w: 1792, h: 1344, r: 60, rb: 0 },
    Minimode { w: 1792, h: 1344, r: 75, rb: 0 },
    Minimode { w: 1856, h: 1392, r: 60, rb: 0 },
    Minimode { w: 1856, h: 1392, r: 75, rb: 0 },
    Minimode { w: 1920, h: 1200, r: 60, rb: 1 },
    Minimode { w: 1920, h: 1200, r: 60, rb: 0 },
    Minimode { w: 1920, h: 1200, r: 75, rb: 0 },
    Minimode { w: 1920, h: 1200, r: 85, rb: 0 },
    Minimode { w: 1920, h: 1440, r: 60, rb: 0 },
    Minimode { w: 1920, h: 1440, r: 75, rb: 0 },
];

// upstream: drm_edid.c extra_modes[]
#[rustfmt::skip]
static EXTRA_MODES: [Minimode; 7] = [
    Minimode { w: 1024, h: 576, r: 60, rb: 0 },
    Minimode { w: 1366, h: 768, r: 60, rb: 0 },
    Minimode { w: 1600, h: 900, r: 60, rb: 0 },
    Minimode { w: 1680, h: 945, r: 60, rb: 0 },
    Minimode { w: 1920, h: 1080, r: 60, rb: 0 },
    Minimode { w: 2048, h: 1152, r: 60, rb: 0 },
    Minimode { w: 2048, h: 1536, r: 60, rb: 0 },
];

// upstream: drm_edid.c edid_quirk_list[]
#[rustfmt::skip]
static EDID_QUIRK_LIST: [EdidQuirk; QUIRK_COUNT] = [
    EdidQuirk { panel_id: encode_panel_id('A', 'C', 'R', 44358), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('A', 'P', 'I', 0x7602), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('A', 'E', 'O', 0), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('B', 'N', 'Q', 0x78d6), quirks: bit(EDID_QUIRK_FORCE_8BPC) },
    EdidQuirk { panel_id: encode_panel_id('B', 'O', 'E', 0x78b), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('C', 'P', 'T', 0x17df), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('S', 'D', 'C', 0x3652), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('B', 'O', 'E', 0x0771), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('M', 'A', 'X', 1516), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('M', 'A', 'X', 0x77e), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('E', 'P', 'I', 59264), quirks: bit(EDID_QUIRK_135_CLOCK_TOO_HIGH) },
    EdidQuirk { panel_id: encode_panel_id('E', 'P', 'I', 8232), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('F', 'C', 'M', 13600), quirks: bit(EDID_QUIRK_PREFER_LARGE_75) | bit(EDID_QUIRK_DETAILED_IN_CM) },
    EdidQuirk { panel_id: encode_panel_id('G', 'S', 'M', 0x5bbf), quirks: bit(EDID_QUIRK_CAP_DSC_15BPP) },
    EdidQuirk { panel_id: encode_panel_id('G', 'S', 'M', 0x5b9a), quirks: bit(EDID_QUIRK_CAP_DSC_15BPP) },
    EdidQuirk { panel_id: encode_panel_id('L', 'G', 'D', 764), quirks: bit(EDID_QUIRK_FORCE_10BPC) },
    EdidQuirk { panel_id: encode_panel_id('L', 'P', 'L', 0), quirks: bit(EDID_QUIRK_DETAILED_USE_MAXIMUM_SIZE) },
    EdidQuirk { panel_id: encode_panel_id('L', 'P', 'L', 0x2a00), quirks: bit(EDID_QUIRK_DETAILED_USE_MAXIMUM_SIZE) },
    EdidQuirk { panel_id: encode_panel_id('S', 'A', 'M', 541), quirks: bit(EDID_QUIRK_DETAILED_SYNC_PP) },
    EdidQuirk { panel_id: encode_panel_id('S', 'A', 'M', 596), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('S', 'A', 'M', 638), quirks: bit(EDID_QUIRK_PREFER_LARGE_60) },
    EdidQuirk { panel_id: encode_panel_id('S', 'N', 'Y', 0x2541), quirks: bit(EDID_QUIRK_FORCE_12BPC) },
    EdidQuirk { panel_id: encode_panel_id('V', 'S', 'C', 5020), quirks: bit(EDID_QUIRK_FORCE_REDUCED_BLANKING) },
    EdidQuirk { panel_id: encode_panel_id('M', 'E', 'D', 0x7b8), quirks: bit(EDID_QUIRK_PREFER_LARGE_75) },
    EdidQuirk { panel_id: encode_panel_id('S', 'D', 'C', 18514), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('S', 'E', 'C', 0xd033), quirks: bit(EDID_QUIRK_FORCE_8BPC) },
    EdidQuirk { panel_id: encode_panel_id('E', 'T', 'R', 13896), quirks: bit(EDID_QUIRK_FORCE_8BPC) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91a8), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b0), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b1), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b2), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b3), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b4), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b5), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b6), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b7), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b8), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91b9), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91ba), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91bb), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91bc), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91bd), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91be), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('V', 'L', 'V', 0x91bf), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('H', 'V', 'R', 0xaa01), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('H', 'V', 'R', 0xaa02), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('O', 'V', 'R', 0x0001), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('O', 'V', 'R', 0x0003), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('O', 'V', 'R', 0x0004), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('O', 'V', 'R', 0x0012), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('A', 'C', 'R', 0x7fce), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('L', 'E', 'N', 0x0408), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('F', 'U', 'J', 0x1970), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('D', 'E', 'L', 0x7fce), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('S', 'E', 'C', 0x144a), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('A', 'U', 'S', 0xc102), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('S', 'N', 'Y', 0x0704), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('S', 'E', 'N', 0x1019), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('S', 'V', 'R', 0x1019), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('A', 'U', 'O', 0x1111), quirks: bit(EDID_QUIRK_NON_DESKTOP) },
    EdidQuirk { panel_id: encode_panel_id('S', 'H', 'P', 0x154c), quirks: bit(EDID_QUIRK_FORCE_6BPC) },
    EdidQuirk { panel_id: encode_panel_id('H', 'W', 'P', 0x2869), quirks: bit(DRM_EDID_QUIRK_DP_DPCD_PROBE) },
];

/// Number of entries in the static EDID quirk table.
pub const QUIRK_COUNT: usize = 62;

// upstream: drm_edid.c stereo_mandatory_modes[]
#[rustfmt::skip]
static STEREO_MANDATORY_MODES: [StereoMandatoryMode; 8] = [
    StereoMandatoryMode {
        width: 1920,
        height: 1080,
        vrefresh: 24,
        flags: DRM_MODE_FLAG_3D_TOP_AND_BOTTOM,
    },
    StereoMandatoryMode {
        width: 1920,
        height: 1080,
        vrefresh: 24,
        flags: DRM_MODE_FLAG_3D_FRAME_PACKING,
    },
    StereoMandatoryMode {
        width: 1920,
        height: 1080,
        vrefresh: 50,
        flags: DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_3D_SIDE_BY_SIDE_HALF,
    },
    StereoMandatoryMode {
        width: 1920,
        height: 1080,
        vrefresh: 60,
        flags: DRM_MODE_FLAG_INTERLACE | DRM_MODE_FLAG_3D_SIDE_BY_SIDE_HALF,
    },
    StereoMandatoryMode {
        width: 1280,
        height: 720,
        vrefresh: 50,
        flags: DRM_MODE_FLAG_3D_TOP_AND_BOTTOM,
    },
    StereoMandatoryMode {
        width: 1280,
        height: 720,
        vrefresh: 50,
        flags: DRM_MODE_FLAG_3D_FRAME_PACKING,
    },
    StereoMandatoryMode {
        width: 1280,
        height: 720,
        vrefresh: 60,
        flags: DRM_MODE_FLAG_3D_TOP_AND_BOTTOM,
    },
    StereoMandatoryMode {
        width: 1280,
        height: 720,
        vrefresh: 60,
        flags: DRM_MODE_FLAG_3D_FRAME_PACKING,
    },
];

// ---------------------------------------------------------------------------
// Block accessors and iterators.
// ---------------------------------------------------------------------------

// upstream: drm_edid.c edid_hfeeodb_extension_block_count() is defined with the CTA parsers below.

/// Calculate the HF-EEODB block count from the base EDID block.
///
/// # Safety
///
/// `edid` must be non-null, properly aligned, and point to at least 128 bytes
/// of initialized EDID base block memory.
// upstream: drm_edid.c edid_hfeeodb_block_count()
unsafe fn edid_hfeeodb_block_count(edid: *const Edid) -> i32 {
    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    let eeodb = unsafe { edid_hfeeodb_extension_block_count(edid) };
    if eeodb != 0 { eeodb + 1 } else { 0 }
}

/// Get the extension block count from the base EDID block.
///
/// # Safety
///
/// `edid` must be non-null, properly aligned, and point to at least 128 bytes
/// of initialized EDID base block memory (reads `extensions` at byte 126).
// upstream: drm_edid.c edid_extension_block_count()
unsafe fn edid_extension_block_count(edid: *const Edid) -> i32 {
    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    unsafe { (*edid).extensions as i32 }
}

/// Get the total block count (base block plus extensions).
///
/// # Safety
///
/// `edid` must be non-null, properly aligned, and point to at least 128 bytes
/// of initialized EDID base block memory.
// upstream: drm_edid.c edid_block_count()
unsafe fn edid_block_count(edid: *const Edid) -> i32 {
    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    unsafe { edid_extension_block_count(edid) + 1 }
}

// upstream: drm_edid.c edid_size_by_blocks()
const fn edid_size_by_blocks(num_blocks: i32) -> i32 {
    num_blocks * EDID_LENGTH as i32
}

/// Calculate the total size in bytes of the EDID based on its block count.
///
/// # Safety
///
/// `edid` must be non-null, properly aligned, and point to at least 128 bytes
/// of initialized EDID base block memory.
// upstream: drm_edid.c edid_size()
unsafe fn edid_size(edid: *const Edid) -> i32 {
    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    unsafe { edid_size_by_blocks(edid_block_count(edid)) }
}

/// Get a pointer to the EDID block at the given index.
///
/// # Safety
///
/// `edid` must be non-null and point to an allocated EDID buffer valid for at
/// least `(index + 1) * EDID_LENGTH` bytes when `index >= 0`.
// upstream: drm_edid.c edid_block_data()
unsafe fn edid_block_data(edid: *const Edid, index: i32) -> *const u8 {
    // SAFETY: `edid` is valid for `(index + 1) * EDID_LENGTH` bytes per the function's safety
    // contract.
    unsafe { (edid as *const u8).offset(index as isize * EDID_LENGTH as isize) }
}

/// Get a pointer to the EDID extension block at the given index.
///
/// # Safety
///
/// `edid` must be non-null and point to an allocated EDID buffer valid for at
/// least `(index + 2) * EDID_LENGTH` bytes when `index >= 0`.
// upstream: drm_edid.c edid_extension_block_data()
unsafe fn edid_extension_block_data(edid: *const Edid, index: i32) -> *const u8 {
    // SAFETY: `edid` is valid per the function's safety contract; the extension index is within its
    // allocation.
    unsafe { edid_block_data(edid, index + 1) }
}

/// Get the EDID block count indicated in the EDID data, ignoring allocation size.
///
/// # Safety
///
/// `drm_edid` must point to an initialized `DrmEdid` whose `edid` field points
/// to at least 128 bytes of initialized EDID base block memory.
// upstream: drm_edid.c __drm_edid_block_count(): EDID block count indicated in EDID, may exceed allocated size
unsafe fn __drm_edid_block_count(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` is valid per the function's safety contract.
    let mut num_blocks = unsafe { edid_block_count((*drm_edid).edid) };

    // HF-EEODB override
    // SAFETY: `drm_edid` is valid per the function's safety contract.
    if unsafe { (*drm_edid).size >= edid_size_by_blocks(2) as usize } {
        // Note: HF-EEODB may specify a smaller extension count than the regular one.
        // SAFETY: `drm_edid` is valid per the function's safety contract; its `edid` covers the
        // base block.
        let eeodb = unsafe { edid_hfeeodb_block_count((*drm_edid).edid) };
        if eeodb != 0 {
            num_blocks = eeodb;
        }
    }

    num_blocks
}

/// Get the EDID block count, bounded by the allocated buffer size.
///
/// # Safety
///
/// `drm_edid` must point to an initialized `DrmEdid` whose `edid` field points
/// to at least 128 bytes of initialized EDID base block memory.
// upstream: drm_edid.c drm_edid_block_count(): EDID block count, limited by allocated size
unsafe fn drm_edid_block_count(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` is valid per the function's safety contract; its `edid` field is readable
    // for the base block.
    unsafe {
        core::cmp::min(
            __drm_edid_block_count(drm_edid),
            (*drm_edid).size as i32 / EDID_LENGTH as i32,
        )
    }
}

/// Get the EDID extension block count, bounded by the allocated buffer size.
///
/// # Safety
///
/// `drm_edid` must point to an initialized `DrmEdid` whose `edid` field points
/// to at least 128 bytes of initialized EDID base block memory.
// upstream: drm_edid.c drm_edid_extension_block_count()
unsafe fn drm_edid_extension_block_count(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` is valid per the function's safety contract.
    unsafe { drm_edid_block_count(drm_edid) - 1 }
}

/// Get a pointer to the EDID block at the given index within a `DrmEdid`.
///
/// # Safety
///
/// `drm_edid` must point to an initialized `DrmEdid` whose `edid` field is
/// valid and readable for at least `(index + 1) * EDID_LENGTH` bytes.
// upstream: drm_edid.c drm_edid_block_data()
unsafe fn drm_edid_block_data(drm_edid: *const DrmEdid, index: i32) -> *const u8 {
    // SAFETY: `drm_edid` is valid per the function's safety contract; its `edid` is readable for
    // the requested block.
    unsafe { edid_block_data((*drm_edid).edid, index) }
}

/// Get a pointer to the EDID extension block at the given index within a `DrmEdid`.
///
/// # Safety
///
/// `drm_edid` must point to an initialized `DrmEdid` whose `edid` field is
/// valid and readable for at least `(index + 2) * EDID_LENGTH` bytes.
// upstream: drm_edid.c drm_edid_extension_block_data()
unsafe fn drm_edid_extension_block_data(drm_edid: *const DrmEdid, index: i32) -> *const u8 {
    // SAFETY: `drm_edid` is valid per the function's safety contract; its `edid` covers the
    // requested extension block.
    unsafe { edid_extension_block_data((*drm_edid).edid, index) }
}

/// Initialize a `DrmEdid` container view from a raw legacy EDID pointer.
///
/// # Safety
///
/// `drm_edid` must be non-null, aligned, and point to unaliased writable memory
/// for `DrmEdid`. If `edid` is non-null, it must point to an initialized EDID
/// buffer readable for at least `edid_size(edid)` bytes.
// upstream: drm_edid.c drm_edid_legacy_init(): initializer helper for legacy interfaces, where we have no choice but to trust edid size.
pub unsafe fn drm_edid_legacy_init(drm_edid: *mut DrmEdid, edid: *const Edid) -> *const DrmEdid {
    if edid.is_null() {
        return core::ptr::null();
    }

    // SAFETY: `drm_edid` is non-null, aligned and writable for one `DrmEdid` per the function's
    // safety contract.
    unsafe { core::ptr::write_bytes(drm_edid, 0, 1) };

    // SAFETY: `drm_edid` was just written above and is valid; `edid` is non-null and readable for
    // `edid_size(edid)` bytes.
    unsafe {
        (*drm_edid).edid = edid;
        (*drm_edid).size = edid_size(edid) as usize;
    }

    drm_edid
}

/// Initialize an EDID block iterator over a `DrmEdid`.
///
/// # Safety
///
/// `iter` must be non-null, aligned, and point to unaliased writable memory for
/// `DrmEdidIter`. `drm_edid` (if non-null) must point to a valid `DrmEdid` that
/// remains valid for the lifetime of the iteration.
// upstream: drm_edid.c drm_edid_iter_begin()
unsafe fn drm_edid_iter_begin(drm_edid: *const DrmEdid, iter: *mut DrmEdidIter) {
    // SAFETY: `iter` is non-null, aligned and writable for one `DrmEdidIter` per the function's
    // safety contract.
    unsafe {
        core::ptr::write_bytes(iter, 0, 1);
        (*iter).drm_edid = drm_edid;
    }
}

/// Advance the EDID iterator and return the next block pointer.
///
/// # Safety
///
/// `iter` must point to an initialized `DrmEdidIter` whose underlying `DrmEdid`
/// and pointed-to EDID buffer remain allocated, unaliased, and valid.
// upstream: drm_edid.c __drm_edid_iter_next()
unsafe fn __drm_edid_iter_next(iter: *mut DrmEdidIter) -> *const u8 {
    let mut block: *const u8 = core::ptr::null();

    // SAFETY: `iter` is valid per the function's safety contract.
    if unsafe { (*iter).drm_edid.is_null() } {
        return core::ptr::null();
    }

    // SAFETY: `iter` is valid per the function's safety contract, and its `drm_edid` was set by
    // `drm_edid_iter_begin`.
    if unsafe { (*iter).index < drm_edid_block_count((*iter).drm_edid) } {
        // SAFETY: `iter` is valid per the function's safety contract (see above).
        let idx = unsafe { (*iter).index };
        // SAFETY: `iter` is valid per the function's safety contract (see above).
        unsafe { (*iter).index += 1 };
        // SAFETY: `idx` is below the block count, so its block lies in the `drm_edid` buffer.
        block = unsafe { drm_edid_block_data((*iter).drm_edid, idx) };
    }

    block
}

/// Finalize and clear an EDID block iterator.
///
/// # Safety
///
/// `iter` must point to valid, unaliased, writable memory for `DrmEdidIter`.
// upstream: drm_edid.c drm_edid_iter_end()
unsafe fn drm_edid_iter_end(iter: *mut DrmEdidIter) {
    // SAFETY: `iter` is non-null, aligned and writable for one `DrmEdidIter` per the function's
    // safety contract.
    unsafe { core::ptr::write_bytes(iter, 0, 1) };
}

// upstream: drm_edid.c edid_header
static EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Repair corrupted EDID header bytes in-place.
///
/// # Safety
///
/// `edid` must be non-null, aligned, and point to at least 8 writable bytes.
// upstream: drm_edid.c edid_header_fix()
unsafe fn edid_header_fix(edid: *mut u8) {
    // SAFETY: `edid` is non-null and writable for 8 bytes per the function's safety contract;
    // `EDID_HEADER` is a static and cannot overlap it.
    unsafe { core::ptr::copy_nonoverlapping(EDID_HEADER.as_ptr(), edid, EDID_HEADER.len()) };
}

/// Sanity check the header of the base EDID block.
///
/// Return: 8 if the header is perfect, down to 0 if it's totally wrong.
///
/// # Safety
///
/// `_edid` must be non-null, aligned, and point to at least 8 readable bytes
/// representing an EDID base block header.
// upstream: drm_edid.c drm_edid_header_is_valid()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_header_is_valid(_edid: *const c_void) -> i32 {
    let edid = _edid as *const Edid;
    let mut score = 0;
    for (i, expected) in EDID_HEADER.iter().enumerate() {
        // SAFETY: `edid` is non-null and readable for the 8-byte header per the function's safety
        // contract; `i < 8`.
        if unsafe { (*edid).header[i] == *expected } {
            score += 1;
        }
    }
    score
}

/// Compute the expected checksum for a 128-byte EDID block.
///
/// # Safety
///
/// `block` must be non-null, aligned, and point to at least `EDID_LENGTH` (128)
/// initialized, readable bytes.
// upstream: drm_edid.c edid_block_compute_checksum()
unsafe fn edid_block_compute_checksum(block: *const u8) -> i32 {
    let mut csum: u8 = 0;
    for i in 0..EDID_LENGTH - 1 {
        // SAFETY: `block` is readable for `EDID_LENGTH` bytes per the function's safety contract;
        // `i < EDID_LENGTH - 1`.
        csum = csum.wrapping_add(unsafe { *block.add(i) });
    }
    let crc: u8 = (0x100i32 - csum as i32) as u8;
    crc as i32
}

/// Read the stored checksum byte from a 128-byte EDID block.
///
/// # Safety
///
/// `block` must be non-null, properly aligned as `Edid`, and point to at least
/// `EDID_LENGTH` (128) initialized bytes (reads byte 127).
// upstream: drm_edid.c edid_block_get_checksum()
unsafe fn edid_block_get_checksum(block: *const u8) -> i32 {
    // SAFETY: `block` is readable as an `Edid` (EDID_LENGTH bytes) per the function's safety
    // contract.
    unsafe { (*(block as *const Edid)).checksum as i32 }
}

/// Read the extension tag byte of an EDID block.
///
/// # Safety
///
/// `block` must be non-null and point to at least 1 initialized, readable byte.
// upstream: drm_edid.c edid_block_tag()
unsafe fn edid_block_tag(block: *const u8) -> i32 {
    // SAFETY: `block` is non-null and readable for one byte per the function's safety contract.
    unsafe { *block as i32 }
}

/// Check whether all 128 bytes of an EDID block are zero.
///
/// # Safety
///
/// `edid` must be non-null, aligned, and point to at least `EDID_LENGTH` (128)
/// initialized, readable bytes.
// upstream: drm_edid.c edid_block_is_zero() (mem_is_zero)
unsafe fn edid_block_is_zero(edid: *const u8) -> bool {
    // SAFETY: `edid` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    let bytes = unsafe { core::slice::from_raw_parts(edid, EDID_LENGTH) };
    bytes.iter().all(|&b| b == 0)
}

/// Compare a `DrmEdid` container against raw EDID bytes for equality.
///
/// # Safety
///
/// If `drm_edid` is non-null, `(*drm_edid).edid` must point to at least
/// `(*drm_edid).size` readable bytes. If `raw_edid` is non-null, it must point
/// to at least `raw_edid_size` readable bytes.
// upstream: drm_edid.c drm_edid_eq()
unsafe fn drm_edid_eq(
    drm_edid: *const DrmEdid,
    raw_edid: *const c_void,
    raw_edid_size: usize,
) -> bool {
    // SAFETY: `drm_edid` is non-null (short-circuit) and valid per the function's safety contract.
    let edid1_present =
        !drm_edid.is_null() && unsafe { !(*drm_edid).edid.is_null() && (*drm_edid).size != 0 };
    let edid2_present = !raw_edid.is_null() && raw_edid_size != 0;

    if edid1_present != edid2_present {
        return false;
    }

    if edid1_present {
        // SAFETY: `drm_edid` is valid, since `edid1_present` (checked above) implies it is
        // non-null.
        if unsafe { (*drm_edid).size != raw_edid_size } {
            return false;
        }

        // SAFETY: `drm_edid` is valid and `edid1_present` implies its `edid` is readable for `size`
        // bytes per the function's safety contract.
        let a =
            unsafe { core::slice::from_raw_parts((*drm_edid).edid as *const u8, (*drm_edid).size) };
        // SAFETY: `edid2_present` equals `edid1_present` (checked above), so `raw_edid` is non-null
        // and readable for `raw_edid_size` bytes.
        let b = unsafe { core::slice::from_raw_parts(raw_edid as *const u8, raw_edid_size) };
        if a != b {
            return false;
        }
    }

    true
}

// upstream: drm_edid.c enum edid_block_status
/// Status code returned when validating an EDID block.
pub type EdidBlockStatus = i32;
/// Block passed header, checksum, and version validation.
pub const EDID_BLOCK_OK: EdidBlockStatus = 0;
/// Reading the block over DDC failed.
pub const EDID_BLOCK_READ_FAIL: EdidBlockStatus = 1;
/// The block pointer was null.
pub const EDID_BLOCK_NULL: EdidBlockStatus = 2;
/// The block contents were all zero.
pub const EDID_BLOCK_ZERO: EdidBlockStatus = 3;
/// The block's fixed EDID header was invalid.
pub const EDID_BLOCK_HEADER_CORRUPT: EdidBlockStatus = 4;
/// The header can be repaired before the block is used.
pub const EDID_BLOCK_HEADER_REPAIR: EdidBlockStatus = 5;
/// A corrupt EDID header was repaired during validation.
pub const EDID_BLOCK_HEADER_FIXED: EdidBlockStatus = 6;
/// The block checksum was invalid.
pub const EDID_BLOCK_CHECKSUM: EdidBlockStatus = 7;
/// The base EDID version was unsupported or invalid.
pub const EDID_BLOCK_VERSION: EdidBlockStatus = 8;

/// Check the structural status and checksum of an EDID block.
///
/// # Safety
///
/// `block` must be non-null, aligned, and point to at least `EDID_LENGTH` (128)
/// initialized, readable bytes.
// upstream: drm_edid.c edid_block_check()
unsafe fn edid_block_check(block: *const u8, is_base_block: bool) -> EdidBlockStatus {
    if block.is_null() {
        return EDID_BLOCK_NULL;
    }

    if is_base_block {
        // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's
        // safety contract.
        let score = unsafe { drm_edid_header_is_valid(block as *const c_void) };

        if score < EDID_FIXUP_DEFAULT.clamp(0, 8) {
            // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's
            // safety contract.
            if unsafe { edid_block_is_zero(block) } {
                return EDID_BLOCK_ZERO;
            } else {
                return EDID_BLOCK_HEADER_CORRUPT;
            }
        }

        if score < 8 {
            return EDID_BLOCK_HEADER_REPAIR;
        }
    }

    // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    if unsafe { edid_block_compute_checksum(block) != edid_block_get_checksum(block) } {
        // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's
        // safety contract.
        if unsafe { edid_block_is_zero(block) } {
            return EDID_BLOCK_ZERO;
        } else {
            return EDID_BLOCK_CHECKSUM;
        }
    }

    // SAFETY: `block` is readable as a base `Edid` (EDID_LENGTH bytes) per the function's safety
    // contract.
    if is_base_block && unsafe { (*(block as *const Edid)).version != 1 } {
        return EDID_BLOCK_VERSION;
    }

    EDID_BLOCK_OK
}

// upstream: drm_edid.c edid_block_status_valid()
fn edid_block_status_valid(status: EdidBlockStatus, tag: i32) -> bool {
    status == EDID_BLOCK_OK
        || status == EDID_BLOCK_HEADER_FIXED
        || (status == EDID_BLOCK_CHECKSUM && tag == CEA_EXT as i32)
}

/// Check whether an EDID block is valid according to its status code.
///
/// # Safety
///
/// `block` must be non-null, aligned, and point to at least `EDID_LENGTH` (128)
/// initialized, readable bytes.
// upstream: drm_edid.c edid_block_valid()
unsafe fn edid_block_valid(block: *const u8, base: bool) -> bool {
    // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    unsafe { edid_block_status_valid(edid_block_check(block, base), edid_block_tag(block)) }
}

/// Log a diagnostic message for an EDID block status.
///
/// # Safety
///
/// If `block` is non-null, it must be properly aligned and point to at least
/// `EDID_LENGTH` (128) readable bytes.
// upstream: drm_edid.c edid_block_status_print()
unsafe fn edid_block_status_print(status: EdidBlockStatus, block: *const Edid, block_num: i32) {
    match status {
        EDID_BLOCK_OK => {}
        EDID_BLOCK_READ_FAIL => edid_dbg!("EDID block {} read failed", block_num),
        EDID_BLOCK_NULL => edid_dbg!("EDID block {} pointer is NULL", block_num),
        EDID_BLOCK_ZERO => edid_notice!("EDID block {} is all zeroes", block_num),
        EDID_BLOCK_HEADER_CORRUPT => edid_notice!("EDID has corrupt header"),
        EDID_BLOCK_HEADER_REPAIR => edid_dbg!("EDID corrupt header needs repair"),
        EDID_BLOCK_HEADER_FIXED => edid_dbg!("EDID corrupt header fixed"),
        EDID_BLOCK_CHECKSUM => {
            let b = block as *const u8;
            // SAFETY: `block` is readable for `EDID_LENGTH` bytes here: `edid_block_check` only
            // reports a checksum status for a non-null block.
            if edid_block_status_valid(status, unsafe { edid_block_tag(b) }) {
                edid_dbg!(
                    "EDID block {} (tag 0x{:02x}) checksum is invalid, remainder is {}, ignoring",
                    block_num,
                    // SAFETY: `block` is readable for `EDID_LENGTH` bytes here: `edid_block_check`
                    // only reports a checksum status for a non-null block.
                    unsafe { edid_block_tag(b) },
                    // SAFETY: `block` is readable for `EDID_LENGTH` bytes here: `edid_block_check`
                    // only reports a checksum status for a non-null block.
                    unsafe { edid_block_compute_checksum(b) }
                );
            } else {
                edid_notice!(
                    "EDID block {} (tag 0x{:02x}) checksum is invalid, remainder is {}",
                    block_num,
                    // SAFETY: `block` is readable for `EDID_LENGTH` bytes here: `edid_block_check`
                    // only reports a checksum status for a non-null block.
                    unsafe { edid_block_tag(b) },
                    // SAFETY: `block` is readable for `EDID_LENGTH` bytes here: `edid_block_check`
                    // only reports a checksum status for a non-null block.
                    unsafe { edid_block_compute_checksum(b) }
                );
            }
        }
        EDID_BLOCK_VERSION => {
            // SAFETY: `block` is readable as an `Edid` here: `edid_block_check` only reports a
            // version status for a non-null block.
            edid_notice!("EDID has major version {}, instead of 1", unsafe {
                (*block).version
            })
        }
        _ => edid_warn!(
            "EDID block {} unknown edid block status code {}",
            block_num,
            status
        ),
    }
}

/// Hex-dump an EDID block to the DRM log.
///
/// # Safety
///
/// `block` must be non-null, aligned, and point to at least `EDID_LENGTH` (128)
/// initialized, readable bytes.
// upstream: drm_edid.c edid_block_dump(level): print_hex_dump(level, prefix, DUMP_PREFIX_NONE, 16, 1, block, EDID_LENGTH, false)
unsafe fn edid_block_dump(level: DrmLogLevel, block: *const u8, block_num: i32) {
    // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    let status = unsafe { edid_block_check(block, block_num == 0) };
    let prefix = if status == EDID_BLOCK_ZERO {
        format!("\t[{:02x}] ZERO ", block_num)
    // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    } else if !edid_block_status_valid(status, unsafe { edid_block_tag(block) }) {
        format!("\t[{:02x}] BAD  ", block_num)
    } else {
        format!("\t[{:02x}] GOOD ", block_num)
    };

    // SAFETY: `block` is readable for `EDID_LENGTH` bytes per the function's safety contract.
    let bytes = unsafe { core::slice::from_raw_parts(block, EDID_LENGTH) };
    for row in bytes.chunks(16) {
        let hex: alloc::vec::Vec<String> = row.iter().map(|b| format!("{:02x}", b)).collect();
        drm_log_at(
            level,
            "drm_edid",
            file!(),
            line!(),
            &format!("{}{}", prefix, hex.join(" ")),
        );
    }
}

/// Validate a base or extension EDID block and optionally dump bad blocks to
/// the console.
///
/// # Safety
///
/// `block` must be non-null, properly aligned, and point to at least
/// `EDID_LENGTH` (128) bytes of readable and writable memory (header may be
/// repaired in-place). If `edid_corrupt` is non-null, it must point to writable
/// `bool` storage.
// upstream: drm_edid.c drm_edid_block_valid()
pub unsafe fn drm_edid_block_valid(
    block: *mut u8,
    block_num: i32,
    print_bad_edid: bool,
    edid_corrupt: *mut bool,
) -> bool {
    if block.is_null() {
        edid_warn!("WARN_ON(!block)");
        return false;
    }

    let is_base_block = block_num == 0;
    // SAFETY: `block` is writable and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    let mut status = unsafe { edid_block_check(block, is_base_block) };
    if status == EDID_BLOCK_HEADER_REPAIR {
        edid_dbg!("Fixing EDID header, your hardware may be failing");
        // SAFETY: `block` is writable for its 8 header bytes per the function's safety contract;
        // the header is repaired in place.
        unsafe { edid_header_fix(block) };

        // Retry with fixed header, update status if that worked.
        // SAFETY: `block` is writable and readable for `EDID_LENGTH` bytes per the function's
        // safety contract.
        status = unsafe { edid_block_check(block, is_base_block) };
        if status == EDID_BLOCK_OK {
            status = EDID_BLOCK_HEADER_FIXED;
        }
    }

    if !edid_corrupt.is_null() {
        // Unknown major version isn't corrupt but we can't use it. Only the
        // base block can reset edid_corrupt to false.
        if is_base_block && (status == EDID_BLOCK_OK || status == EDID_BLOCK_VERSION) {
            // SAFETY: `edid_corrupt` is non-null (checked above) and points to writable `bool`
            // storage per the function's safety contract.
            unsafe { *edid_corrupt = false };
        } else if status != EDID_BLOCK_OK {
            // SAFETY: `edid_corrupt` is non-null (checked above) and points to writable `bool`
            // storage per the function's safety contract.
            unsafe { *edid_corrupt = true };
        }
    }

    // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    unsafe {
        edid_block_status_print(status, block as *const Edid, block_num);
    }

    // Determine whether we can use this block with this status.
    // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's safety
    // contract.
    let valid = edid_block_status_valid(status, unsafe { edid_block_tag(block) });

    if !valid && print_bad_edid && status != EDID_BLOCK_ZERO {
        edid_notice!("Raw EDID:");
        // SAFETY: `block` is non-null and readable for `EDID_LENGTH` bytes per the function's
        // safety contract.
        unsafe {
            edid_block_dump(DrmLogLevel::Info, block, block_num);
        }
    }

    valid
}

/// Sanity-check an entire EDID record (including extensions).
///
/// Return: True if the EDID data is valid, false otherwise.
///
/// # Safety
///
/// `edid` must be non-null, aligned, and point to valid EDID memory readable
/// for at least `edid_size(edid)` bytes and writable for potential header repair.
// upstream: drm_edid.c drm_edid_is_valid()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_is_valid(edid: *mut Edid) -> bool {
    if edid.is_null() {
        return false;
    }

    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    for i in unsafe { 0..edid_block_count(edid) } {
        // SAFETY: `i` is within the block count, so the block lies within the `edid` buffer per the
        // function's safety contract.
        let block = unsafe { edid_block_data(edid, i) } as *mut u8;

        // SAFETY: `block` is a block of the live `edid` buffer (see above).
        if unsafe { !drm_edid_block_valid(block, i, true, core::ptr::null_mut()) } {
            return false;
        }
    }

    true
}

// ---------------------------------------------------------------------------
// Connector helpers and DDC probing.
// ---------------------------------------------------------------------------

/// `[CONNECTOR:%d:%s]` as printed by the drm_dbg_kms() calls in this file.
///
/// # Safety
///
/// # Safety
///
/// `connector` must be non-null, aligned, and point to a valid `DrmConnector`
/// whose `dev` field points to an initialized `DrmDevice`.
// upstream: drm_edid.c connector->base.id / connector->name
unsafe fn connector_tag(connector: *const DrmConnector) -> String {
    // SAFETY: `connector` is valid per the function's safety contract.
    let name = if unsafe { (*connector).name.is_null() } {
        String::new()
    } else {
        // SAFETY: `name` is non-null (checked above) and points to a NUL-terminated C string;
        // `connector` is valid per the function's safety contract.
        unsafe {
            core::ffi::CStr::from_ptr((*connector).name)
                .to_string_lossy()
                .into_owned()
        }
    };
    // SAFETY: `connector` is valid per the function's safety contract.
    unsafe { format!("[CONNECTOR:{}:{}]", (*connector).base.id, name) }
}

// upstream: drm_edid.c drm_debug_enabled(DRM_UT_KMS): the kernel log routes
// debug output unconditionally, so the "already reported" short cut is taken
// only when the counter says so.
const DRM_UT_KMS_ENABLED: bool = false;

/// `struct i2c_msg` transfer through the `I2cAdapter` object.
/// upstream: drivers/i2c/i2c-core-base.c i2c_transfer()
///
/// # Safety
///
/// # Safety
///
/// `adapter` must be non-null, aligned, and point to a valid `I2cAdapter`.
/// `msgs` must contain at least `num` messages with valid, properly sized
/// buffers adhering to Rust slice safety rules.
unsafe fn i2c_transfer(adapter: *const c_void, msgs: &mut [I2cMsg<'_>], num: usize) -> i32 {
    // SAFETY: `adapter` is non-null, aligned, and points to a valid `I2cAdapter` per the function's
    // safety contract.
    let adap = unsafe { &*(adapter as *const I2cAdapter<'static>) };
    adap.transfer(&mut msgs[..num])
}

/// Callback function pointer for reading an EDID block.
///
/// # Safety
///
/// Implementations must ensure that `buf` is writable for at least `len` bytes.
/// `context` must be the opaque pointer passed by the caller.
// upstream: drm_edid.c read_block_fn
pub type ReadBlockFn =
    unsafe extern "C" fn(context: *mut c_void, buf: *mut u8, block: u32, len: usize) -> i32;

/// Fetch one 128-byte EDID block over DDC through the adapter in `data`.
/// upstream: drm_edid.c drm_do_probe_ddc_edid()
///
/// # Safety
///
/// `data` must point to a valid `I2cAdapter`. `buf` must be non-null, aligned,
/// and point to at least `len` bytes of writable memory.
unsafe extern "C" fn drm_do_probe_ddc_edid(
    data: *mut c_void,
    buf: *mut u8,
    block: u32,
    len: usize,
) -> i32 {
    let adapter = data as *const c_void;
    let start: u8 = (block as usize * EDID_LENGTH) as u8;
    let segment: u8 = (block >> 1) as u8;
    let xfers: usize = if segment != 0 { 3 } else { 2 };
    let mut retries = 5;
    let mut ret;

    // The core I2C driver will automatically retry the transfer if the
    // adapter reports EAGAIN. Bit-banging transfers see spurious NAKs under
    // load, so retry the individual block a few times.
    loop {
        let mut segment_buf = [segment];
        let mut start_buf = [start];
        // SAFETY: `buf` is non-null, aligned, and writable for `len` bytes per the function's
        // safety contract; the slice is unaliased.
        let data_buf = unsafe { core::slice::from_raw_parts_mut(buf, len) };
        let mut msgs = [
            // Avoid sending the segment addr to not upset non-compliant DDC monitors.
            I2cMsg::new(DDC_SEGMENT_ADDR, 0, &mut segment_buf),
            I2cMsg::new(DDC_ADDR, 0, &mut start_buf),
            I2cMsg::new(DDC_ADDR, I2C_M_RD, data_buf),
        ];

        // SAFETY: `adapter` is valid per the function's safety contract, and `msgs` has 3 entries
        // so `3 - xfers..` is in bounds.
        ret = unsafe { i2c_transfer(adapter, &mut msgs[3 - xfers..], xfers) };

        if ret == -ENXIO {
            edid_dbg!("drm: skipping non-existent adapter");
            break;
        }

        if ret == xfers as i32 {
            break;
        }
        retries -= 1;
        if retries == 0 {
            break;
        }
    }

    if ret == xfers as i32 { 0 } else { -1 }
}

/// Filter out corrupt trailing extension blocks and reallocate the buffer.
///
/// # Safety
///
/// `edid` must point to a heap buffer of at least `*alloc_size` bytes allocated
/// via `kmalloc`/`krealloc`. `alloc_size` must point to valid writable storage
/// containing the current allocation size in bytes.
// upstream: drm_edid.c edid_filter_invalid_blocks()
unsafe fn edid_filter_invalid_blocks(edid: *mut Edid, alloc_size: &mut usize) -> *mut Edid {
    let mut valid_blocks: i32 = 0;

    // Note: If the EDID uses HF-EEODB, but has invalid blocks, we revert back to
    // the regular extension count here.
    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    for i in unsafe { 0..edid_block_count(edid) } {
        // SAFETY: `i` is below the block count, so the block lies within the `edid` buffer.
        let src_block = unsafe { edid_block_data(edid, i) };

        // SAFETY: `src_block` is a block of the live `edid` buffer (see above).
        if unsafe { edid_block_valid(src_block, i == 0) } {
            // SAFETY: `valid_blocks <= i`, so the destination block lies within the `edid` buffer.
            let dst_block = unsafe { edid_block_data(edid, valid_blocks) } as *mut u8;

            // SAFETY: both blocks lie within the `edid` buffer (see above), and `copy` permits
            // overlap.
            unsafe { core::ptr::copy(src_block, dst_block, EDID_LENGTH) };
            valid_blocks += 1;
        }
    }

    // We already trusted the base block to be valid here...
    if valid_blocks == 0 {
        edid_warn!("WARN_ON(!valid_blocks)");
        // SAFETY: `edid` is a heap allocation per the function's safety contract; it is released
        // here and not used afterwards.
        unsafe { drm_kapi::memory::kfree(edid) };
        return core::ptr::null_mut();
    }

    // SAFETY: `edid` is the live base block allocation per the function's safety contract.
    unsafe {
        (*edid).extensions = (valid_blocks - 1) as u8;
        (*edid).checksum = edid_block_compute_checksum(edid as *const u8) as u8;
    }

    *alloc_size = edid_size_by_blocks(valid_blocks) as usize;

    // SAFETY: `edid` is the live heap allocation and `alloc_size` was just updated; `krealloc`
    // leaves `edid` untouched on failure.
    let new = unsafe { krealloc(edid as *mut c_void, *alloc_size, GFP_KERNEL) } as *mut Edid;
    if new.is_null() {
        // SAFETY: `krealloc` failed and left `edid` allocated; `fail` releases it.
        unsafe { drm_kapi::memory::kfree(edid) };
    }

    new
}

/// Log bad EDID diagnostic information for a connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `edid` must be non-null,
/// aligned, and point to at least `num_blocks * EDID_LENGTH` readable bytes.
// upstream: drm_edid.c connector_bad_edid()
unsafe fn connector_bad_edid(connector: *mut DrmConnector, edid: *const Edid, num_blocks: i32) {
    // 0x7e in the EDID is the number of extension blocks. The EDID is 1 (base
    // block) + num_ext_blocks big, so it is also the index of the last block.
    // SAFETY: `edid` is non-null and readable for its base block per the function's safety
    // contract.
    let last_block = unsafe { (*edid).extensions as i32 };

    // Calculate real checksum for the last edid extension block data.
    if last_block < num_blocks {
        // SAFETY: `last_block < num_blocks`, so the block at `last_block * EDID_LENGTH` lies within
        // the `num_blocks * EDID_LENGTH` bytes `edid` covers; `connector` is valid.
        unsafe {
            (*connector).real_edid_checksum = edid_block_compute_checksum(
                (edid as *const u8).add(last_block as usize * EDID_LENGTH),
            ) as u8;
        }
    }

    // SAFETY: `connector` is valid per the function's safety contract.
    let old = unsafe { (*connector).bad_edid_counter };
    // SAFETY: `connector` is valid per the function's safety contract.
    unsafe { (*connector).bad_edid_counter = old.wrapping_add(1) };
    if old != 0 && !DRM_UT_KMS_ENABLED {
        return;
    }

    // SAFETY: `connector` is valid per the function's safety contract.
    edid_dbg!("{} EDID is invalid:", unsafe { connector_tag(connector) });
    for i in 0..num_blocks {
        // SAFETY: `i < num_blocks`, so the block at `i * EDID_LENGTH` lies within the `edid` buffer
        // per the function's safety contract.
        unsafe {
            edid_block_dump(
                DrmLogLevel::Debug,
                (edid as *const u8).add(i as usize * EDID_LENGTH),
                i,
            );
        }
    }
}

/// Load EDID firmware for a connector.
///
/// # Safety
///
/// `_connector` must point to a valid initialized `DrmConnector`.
// upstream: drm_edid.c drm_edid_load_firmware() (CONFIG_DRM_LOAD_EDID_FIRMWARE disabled: err_ptr(-ENOENT))
unsafe fn drm_edid_load_firmware(_connector: *mut DrmConnector) -> *const DrmEdid {
    core::ptr::null()
}

/// Fetch the override EDID for a connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` whose `edid_override_mutex`
/// is initialized and valid for locking.
// Get override or firmware EDID.
// upstream: drm_edid.c drm_edid_override_get()
unsafe fn drm_edid_override_get(connector: *mut DrmConnector) -> *const DrmEdid {
    let mut over: *const DrmEdid = core::ptr::null();

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    // SAFETY: `connector` is valid per the function's safety contract.
    if unsafe { !(*connector).edid_override.is_null() } {
        // SAFETY: `connector` is valid and `edid_override` is non-null (checked above).
        over = unsafe { drm_edid_dup((*connector).edid_override as *const DrmEdid) };
    }

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    if over.is_null() {
        // SAFETY: `connector` is valid per the function's safety contract.
        over = unsafe { drm_edid_load_firmware(connector) };
    }

    over
}

/// Print override EDID debug information into a sequence file.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `m` must point to a valid
/// `SeqFile` structure.
// For debugfs edid_override implementation.
// upstream: drm_edid.c drm_edid_override_show()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_override_show(
    connector: *mut DrmConnector,
    m: *mut drm_kapi::seq_file::SeqFile,
) -> i32 {
    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    // SAFETY: `connector` is valid per the function's safety contract.
    let drm_edid = unsafe { (*connector).edid_override as *const DrmEdid };
    if !drm_edid.is_null() {
        // SAFETY: `drm_edid` is non-null (checked above) and its `edid` buffer holds `size`
        // readable bytes.
        let bytes =
            unsafe { core::slice::from_raw_parts((*drm_edid).edid as *const u8, (*drm_edid).size) };
        // SAFETY: `m` is a valid seq_file and `bytes` is the live slice built above, per the
        // function's safety contract.
        unsafe { drm_kapi::seq_file::seq_write(m, bytes) };
    }

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    0
}

/// Set an override EDID blob for a connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `edid` is non-null,
/// it must point to at least `size` bytes of initialized readable memory.
// For debugfs edid_override implementation.
// upstream: drm_edid.c drm_edid_override_set()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_override_set(
    connector: *mut DrmConnector,
    edid: *const c_void,
    size: usize,
) -> i32 {
    // SAFETY: if `edid` is non-null it points to `size` readable bytes per the function's safety
    // contract.
    let drm_edid = unsafe { drm_edid_alloc(edid, size) };
    // SAFETY: `drm_edid` is the container just returned by `drm_edid_alloc`.
    if unsafe { !drm_edid_valid(drm_edid) } {
        // SAFETY: `connector` is valid per the function's safety contract.
        edid_dbg!("{} EDID override invalid", unsafe {
            connector_tag(connector)
        });
        // SAFETY: `drm_edid` is the container just allocated; it is released here and not used
        // afterwards.
        unsafe { drm_edid_free(drm_edid) };
        return -EINVAL;
    }

    // SAFETY: `connector` is valid per the function's safety contract.
    edid_dbg!("{} EDID override set", unsafe { connector_tag(connector) });

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    // SAFETY: `connector` is valid; `edid_override` is null or a container previously set by this
    // function.
    unsafe { drm_edid_free((*connector).edid_override as *const DrmEdid) };
    // SAFETY: `connector` is valid and `drm_edid` is the live container just validated.
    unsafe { (*connector).edid_override = drm_edid as *mut c_void };

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    0
}

/// Reset and clear any override EDID associated with a connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// For debugfs edid_override implementation.
// upstream: drm_edid.c drm_edid_override_reset()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_override_reset(connector: *mut DrmConnector) -> i32 {
    // SAFETY: `connector` is valid per the function's safety contract.
    edid_dbg!("{} EDID override reset", unsafe {
        connector_tag(connector)
    });

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    // SAFETY: `connector` is valid; `edid_override` is null or a container previously set by this
    // function.
    unsafe { drm_edid_free((*connector).edid_override as *const DrmEdid) };
    // SAFETY: `connector` is valid per the function's safety contract.
    unsafe { (*connector).edid_override = core::ptr::null_mut() };

    // SAFETY: `connector` is valid per the function's safety contract and its `edid_override_mutex`
    // is initialized.
    unsafe {
        drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!((*connector).edid_override_mutex));
    }

    0
}

/// Add modes from the override/firmware EDID, if available. Only to be used from
/// drm_helper_probe_single_connector_modes() as a fallback for when DDC probe
/// failed during drm_get_edid() and caused the override/firmware EDID to be
/// skipped.
///
/// Return: The number of modes added or 0 if we couldn't find any.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. Caller must hold
/// appropriate connector/mode configuration locks to update connector modes.
// upstream: drm_edid.c drm_edid_override_connector_update()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_override_connector_update(connector: *mut DrmConnector) -> i32 {
    let mut num_modes = 0;

    // SAFETY: `connector` is valid per the function's safety contract.
    let over = unsafe { drm_edid_override_get(connector) };
    if !over.is_null() {
        // SAFETY: `connector` and `over` (non-null, checked above) are valid per the function's
        // safety contract.
        if unsafe { drm_edid_connector_update(connector, over) == 0 } {
            // SAFETY: `connector` is valid per the function's safety contract; the caller holds the
            // mode locks.
            num_modes = unsafe { drm_edid_connector_add_modes(connector) };
        }

        // SAFETY: `over` is the container returned by `drm_edid_override_get` and is released once,
        // here.
        unsafe { drm_edid_free(over) };

        edid_dbg!(
            "{} adding {} modes via fallback override/firmware EDID",
            // SAFETY: `connector` is valid per the function's safety contract.
            unsafe { connector_tag(connector) },
            num_modes
        );
    }

    num_modes
}

/// Read a single EDID block using the provided read function.
///
/// # Safety
///
/// `block` must point to at least `EDID_LENGTH` (128) writable bytes. `read_block`
/// must be a valid function pointer callable with `context` and satisfying the
/// `ReadBlockFn` safety contract.
// upstream: drm_edid.c edid_block_read()
unsafe fn edid_block_read(
    block: *mut u8,
    block_num: u32,
    read_block: ReadBlockFn,
    context: *mut c_void,
) -> EdidBlockStatus {
    let is_base_block = block_num == 0;
    let mut status;

    for try_ in 0..4 {
        // SAFETY: `read_block` is valid per the function's safety contract and `block` is writable
        // for `EDID_LENGTH` bytes.
        if unsafe { read_block(context, block, block_num, EDID_LENGTH) != 0 } {
            return EDID_BLOCK_READ_FAIL;
        }

        // SAFETY: `block` is writable for `EDID_LENGTH` bytes per the function's safety contract.
        status = unsafe { edid_block_check(block, is_base_block) };
        if status == EDID_BLOCK_HEADER_REPAIR {
            // SAFETY: `block` is writable for its 8 header bytes per the function's safety
            // contract.
            unsafe { edid_header_fix(block) };

            // Retry with fixed header, update status if that worked.
            // SAFETY: `block` is writable for `EDID_LENGTH` bytes per the function's safety
            // contract.
            status = unsafe { edid_block_check(block, is_base_block) };
            if status == EDID_BLOCK_OK {
                status = EDID_BLOCK_HEADER_FIXED;
            }
        }

        // SAFETY: `block` is writable for `EDID_LENGTH` bytes per the function's safety contract.
        if edid_block_status_valid(status, unsafe { edid_block_tag(block) }) {
            return status;
        }

        // Fail early for unrepairable base block all zeros.
        if try_ == 0 && is_base_block && status == EDID_BLOCK_ZERO {
            return status;
        }
        if try_ == 3 {
            return status;
        }
    }

    unreachable!()
}

/// Read full EDID block data from an adapter or custom reader.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `read_block` must be
/// callable with `context`. `size` must point to writable `usize` storage.
/// Caller assumes ownership of the returned buffer and must free it via `kfree`.
// upstream: drm_edid.c _drm_do_get_edid()
unsafe fn _drm_do_get_edid(
    connector: *mut DrmConnector,
    read_block: ReadBlockFn,
    context: *mut c_void,
    size: *mut usize,
) -> *mut Edid {
    let mut invalid_blocks = 0;
    let mut num_blocks: i32;
    let mut alloc_size = EDID_LENGTH;
    let mut edid: *mut Edid;
    let mut new: *mut Edid;

    // SAFETY: `connector` is valid per the function's safety contract.
    let over = unsafe { drm_edid_override_get(connector) };
    if !over.is_null() {
        // SAFETY: `over` is non-null (checked above) and valid, as returned by
        // `drm_edid_override_get`.
        alloc_size = unsafe { (*over).size };
        // SAFETY: `over` is valid and its `edid` buffer is readable for `alloc_size` bytes.
        edid = unsafe {
            drm_kapi::memory::kmemdup_array(
                (*over).edid as *const c_void,
                alloc_size,
                1,
                GFP_KERNEL,
            )
        } as *mut Edid;
        // SAFETY: `over` is the owned container from `drm_edid_override_get`; it is released here.
        unsafe { drm_edid_free(over) };
        if edid.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: `edid` is the live duplicated buffer of `alloc_size` bytes, and `size` is
        // writable or null, per the function's safety contract.
        return unsafe { finish_ok(edid, alloc_size, size) };
    }

    edid = drm_kapi::memory::kmalloc(alloc_size, GFP_KERNEL) as *mut Edid;
    if edid.is_null() {
        return core::ptr::null_mut();
    }

    // SAFETY: `edid` is the live `kmalloc` buffer of at least `EDID_LENGTH` bytes; `read_block` and
    // `context` satisfy the function's safety contract.
    let status = unsafe { edid_block_read(edid as *mut u8, 0, read_block, context) };

    // SAFETY: `edid` is the live base block buffer read above.
    unsafe { edid_block_status_print(status, edid, 0) };

    if status == EDID_BLOCK_READ_FAIL {
        // SAFETY: `edid` is the live heap allocation from `kmalloc`, released by `fail`.
        return unsafe { fail(edid) };
    }

    // FIXME: Clarify what a corrupt EDID actually means.
    // SAFETY: `connector` is valid per the function's safety contract.
    unsafe {
        (*connector).edid_corrupt = !(status == EDID_BLOCK_OK || status == EDID_BLOCK_VERSION);
    }

    // SAFETY: `edid` is the live base block read above.
    if !edid_block_status_valid(status, unsafe { edid_block_tag(edid as *const u8) }) {
        if status == EDID_BLOCK_ZERO {
            // SAFETY: `connector` is valid per the function's safety contract.
            unsafe { (*connector).null_edid_counter += 1 };
        }

        // SAFETY: `connector` is valid per the function's safety contract; `edid` holds the base
        // block read above.
        unsafe { connector_bad_edid(connector, edid, 1) };
        // SAFETY: `edid` is the live heap allocation from `kmalloc`, released by `fail`.
        return unsafe { fail(edid) };
    }

    // SAFETY: `edid` is the live base block read above.
    if unsafe { edid_extension_block_count(edid) == 0 } {
        // SAFETY: `edid` is the live allocation of `alloc_size` bytes per the function's safety
        // contract.
        return unsafe { finish_ok(edid, alloc_size, size) };
    }

    // SAFETY: `edid` is the live base block read above.
    alloc_size = unsafe { edid_size(edid) } as usize;
    // SAFETY: `edid` is the live heap allocation from `kmalloc`; `krealloc` leaves it untouched on
    // failure.
    new = unsafe { krealloc(edid as *mut c_void, alloc_size, GFP_KERNEL) } as *mut Edid;
    if new.is_null() {
        // SAFETY: `krealloc` failed and left `edid` allocated; `fail` releases it.
        return unsafe { fail(edid) };
    }
    edid = new;

    // SAFETY: `edid` is the live allocation whose base block was read above.
    num_blocks = unsafe { edid_block_count(edid) };
    let mut i = 1;
    while i < num_blocks {
        // SAFETY: `i < num_blocks`, so the block lies within the `edid` allocation.
        let block = unsafe { edid_block_data(edid, i) } as *mut u8;

        // SAFETY: `block` is block `i` of the live allocation, writable for `EDID_LENGTH` bytes;
        // `read_block` and `context` satisfy the function's safety contract.
        let status = unsafe { edid_block_read(block, i as u32, read_block, context) };

        // SAFETY: `block` points into the live `edid` allocation (`i < num_blocks`).
        unsafe { edid_block_status_print(status, block as *const Edid, i) };

        // SAFETY: `block` points into the live `edid` allocation (`i < num_blocks`).
        if !edid_block_status_valid(status, unsafe { edid_block_tag(block) }) {
            if status == EDID_BLOCK_READ_FAIL {
                // SAFETY: `edid` is the live heap allocation from `kmalloc`, released by `fail`.
                return unsafe { fail(edid) };
            }
            invalid_blocks += 1;
        } else if i == 1 {
            // If the first EDID extension is a CTA extension, and the first
            // Data Block is HF-EEODB, override the extension block count.
            // Note: HF-EEODB could specify a smaller extension count too, but we
            // can't risk allocating a smaller amount.
            // SAFETY: `edid` is the live allocation; its base and first extension blocks were read
            // and validated above.
            let eeodb = unsafe { edid_hfeeodb_block_count(edid) };

            if eeodb > num_blocks {
                num_blocks = eeodb;
                alloc_size = edid_size_by_blocks(num_blocks) as usize;
                // SAFETY: `edid` is the live heap allocation; `krealloc` leaves it untouched on
                // failure.
                new = unsafe { krealloc(edid as *mut c_void, alloc_size, GFP_KERNEL) } as *mut Edid;
                if new.is_null() {
                    // SAFETY: `krealloc` failed and left `edid` allocated; `fail` releases it.
                    return unsafe { fail(edid) };
                }
                edid = new;
            }
        }
        i += 1;
    }

    if invalid_blocks != 0 {
        // SAFETY: `connector` is valid per the function's safety contract, and `edid` covers
        // `num_blocks` blocks.
        unsafe { connector_bad_edid(connector, edid, num_blocks) };

        // SAFETY: `edid` is the live allocation covering `num_blocks` blocks, and `alloc_size` is
        // writable storage.
        edid = unsafe { edid_filter_invalid_blocks(edid, &mut alloc_size) };
    }

    // SAFETY: `edid` is the live allocation of `alloc_size` bytes, and `size` is writable or null,
    // per the function's safety contract.
    unsafe { finish_ok(edid, alloc_size, size) }
}

/// Finalize successfully read EDID data.
///
/// # Safety
///
/// `edid` must point to a valid heap allocation of `alloc_size` bytes. `size`
/// must point to writable `usize` storage.
// `ok:` label of _drm_do_get_edid().
unsafe fn finish_ok(edid: *mut Edid, alloc_size: usize, size: *mut usize) -> *mut Edid {
    if !size.is_null() {
        // SAFETY: `size` is non-null (checked above) and points to writable `usize` storage per the
        // function's safety contract.
        unsafe { *size = alloc_size };
    }
    edid
}

/// Free partially read EDID memory on error.
///
/// # Safety
///
/// If `edid` is non-null, it must point to a valid heap allocation from
/// `kmalloc`/`krealloc` that is ready to be deallocated.
// `fail:` label of _drm_do_get_edid().
unsafe fn fail(edid: *mut Edid) -> *mut Edid {
    // SAFETY: per the function's safety contract, `edid` is a heap allocation ready to be
    // deallocated.
    unsafe { drm_kapi::memory::kfree(edid) };
    core::ptr::null_mut()
}

/// Get a pointer to the raw EDID data.
///
/// This is for transition only. Avoid using this like the plague.
///
/// Return: Pointer to raw EDID data.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid` whose `edid`
/// pointer remains valid for the caller's read access.
// upstream: drm_edid.c drm_edid_raw()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_raw(drm_edid: *const DrmEdid) -> *const Edid {
    // SAFETY: `drm_edid` is non-null (short-circuit) and valid per the function's safety contract.
    if drm_edid.is_null() || unsafe { (*drm_edid).size == 0 } {
        return core::ptr::null();
    }

    // Do not return pointers where relying on EDID extension count would lead
    // to buffer overflow.
    // SAFETY: `drm_edid` is valid per the function's safety contract; `edid_size` reads its base
    // block.
    if unsafe { edid_size((*drm_edid).edid) as usize > (*drm_edid).size } {
        edid_warn!("WARN_ON(edid_size > drm_edid->size)");
        return core::ptr::null();
    }

    // SAFETY: `drm_edid` is non-null (checked above) and valid for reads per the function's safety
    // contract.
    unsafe { (*drm_edid).edid }
}

/// Allocate a new `DrmEdid` container and copy raw EDID data into it.
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least `size` bytes of readable
/// memory. Caller assumes ownership of the returned container.
// Allocate struct drm_edid container *without* duplicating the edid data.
// upstream: drm_edid.c _drm_edid_alloc()
unsafe fn _drm_edid_alloc(edid: *const c_void, size: usize) -> *mut DrmEdid {
    if edid.is_null() || size == 0 || size < EDID_LENGTH {
        return core::ptr::null_mut();
    }

    let drm_edid = drm_kapi::memory::kzalloc_obj::<DrmEdid>();
    if !drm_edid.is_null() {
        // SAFETY: `drm_edid` is non-null (checked above) and was just allocated by `kzalloc_obj`,
        // so it is live and exclusively owned.
        unsafe {
            (*drm_edid).edid = edid as *const Edid;
            (*drm_edid).size = size;
        }
    }

    drm_edid
}

/// Allocate a new drm_edid container. Do not calculate edid size from edid, pass
/// the actual size that has been allocated for the data. There is no validation
/// of the raw EDID data against the size, but at least the EDID base block must
/// fit in the buffer.
///
/// The returned pointer must be freed using drm_edid_free().
///
/// Return: drm_edid container, or NULL on errors
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least `size` bytes of readable
/// memory. Caller assumes ownership of the returned container and must free
/// it using `drm_edid_free`.
// upstream: drm_edid.c drm_edid_alloc()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_alloc(edid: *const c_void, size: usize) -> *const DrmEdid {
    if edid.is_null() || size == 0 || size < EDID_LENGTH {
        return core::ptr::null();
    }

    // SAFETY: `edid` is non-null (checked above) and readable for `size` bytes per the function's
    // safety contract.
    let edid = unsafe { drm_kapi::memory::kmemdup_array(edid, size, 1, GFP_KERNEL) };
    if edid.is_null() {
        return core::ptr::null();
    }

    // SAFETY: `edid` is the non-null buffer of `size` bytes duplicated above.
    let drm_edid = unsafe { _drm_edid_alloc(edid, size) };
    if drm_edid.is_null() {
        // SAFETY: the container allocation failed, so the duplicated `edid` buffer is still owned
        // here and is released.
        unsafe { drm_kapi::memory::kfree(edid) };
    }

    drm_edid
}

/// The returned pointer must be freed using drm_edid_free().
///
/// Returns: drm_edid container copy, or NULL on errors
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid` container.
/// Caller assumes ownership of the returned duplicate and must free it
/// using `drm_edid_free`.
// upstream: drm_edid.c drm_edid_dup()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_dup(drm_edid: *const DrmEdid) -> *const DrmEdid {
    if drm_edid.is_null() {
        return core::ptr::null();
    }

    // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's safety contract.
    unsafe { drm_edid_alloc((*drm_edid).edid as *const c_void, (*drm_edid).size) }
}

/// Free the drm_edid container.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a `DrmEdid` container previously
/// allocated via `drm_edid_alloc` or `drm_edid_dup` and not yet freed.
// upstream: drm_edid.c drm_edid_free()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_free(drm_edid: *const DrmEdid) {
    if drm_edid.is_null() {
        return;
    }

    // SAFETY: `drm_edid` is non-null (checked above); its `edid` buffer is heap-owned per the
    // function's safety contract.
    unsafe { drm_kapi::memory::kfree((*drm_edid).edid as *mut Edid) };
    // SAFETY: `drm_edid` is non-null (checked above) and was allocated by `drm_edid_alloc` or
    // `drm_edid_dup`.
    unsafe { drm_kapi::memory::kfree(drm_edid as *mut DrmEdid) };
}

/// Probe DDC presence.
///
/// Return: True on success, false on failure.
///
/// # Safety
///
/// `adapter` must be non-null, properly aligned, and point to a valid `I2cAdapter`.
// upstream: drm_edid.c drm_probe_ddc()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_probe_ddc(adapter: *mut c_void) -> bool {
    let mut out: u8 = 0;

    // SAFETY: `adapter` is valid per the function's safety contract; `out` is a live 1-byte local
    // buffer.
    unsafe { drm_do_probe_ddc_edid(adapter, &mut out, 0, 1) == 0 }
}

/// Duplicate the raw EDID buffer, including its extensions.
/// upstream: drm_edid.c drm_edid_duplicate()
///
/// # Safety
///
/// If `edid` is non-null, it must point to valid EDID memory readable for at
/// least `edid_size(edid)` bytes. Caller assumes ownership of returned memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_duplicate(edid: *const Edid) -> *mut Edid {
    if edid.is_null() {
        return core::ptr::null_mut();
    }

    // SAFETY: `edid` is non-null (checked above) and readable for `edid_size(edid)` bytes per the
    // function's safety contract.
    unsafe {
        drm_kapi::memory::kmemdup_array(
            edid as *const c_void,
            edid_size(edid) as usize,
            1,
            GFP_KERNEL,
        ) as *mut Edid
    }
}

// Shared body of the switcheroo wrappers. vga_switcheroo is not part of the
// x86_64 target, so the DDC lock/unlock pair is a no-op and the
// PCI-device check is taken as satisfied.
// upstream: drm_edid.c drm_get_edid_switcheroo() / drm_edid_read_switcheroo()

/// Get EDID data for a vga_switcheroo output.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `adapter` must point to
/// a valid `I2cAdapter`. Caller assumes ownership of returned EDID memory.
// upstream: drm_edid.c drm_get_edid_switcheroo()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_get_edid_switcheroo(
    connector: *mut DrmConnector,
    adapter: *mut c_void,
) -> *mut Edid {
    // SAFETY: `connector` and `adapter` are valid per the function's safety contract.
    unsafe { drm_get_edid(connector, adapter) }
}

/// Get EDID data for a vga_switcheroo output, via drm_edid_read_ddc().
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `adapter` must point to
/// a valid `I2cAdapter`. Caller assumes ownership of returned `DrmEdid`.
// upstream: drm_edid.c drm_edid_read_switcheroo()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_read_switcheroo(
    connector: *mut DrmConnector,
    adapter: *mut c_void,
) -> *const DrmEdid {
    // SAFETY: `connector` and `adapter` are valid per the function's safety contract.
    unsafe { drm_edid_read_ddc(connector, adapter) }
}

/// Get EDID data using the given I2C adapter (`drm_get_edid()`); attaches
/// the result to the connector.
///
/// Return: Pointer to valid EDID or NULL if we couldn't find any.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `adapter` must point to
/// a valid `I2cAdapter`. Caller assumes ownership of returned EDID memory.
// upstream: drm_edid.c drm_get_edid()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_get_edid(
    connector: *mut DrmConnector,
    adapter: *mut c_void,
) -> *mut Edid {
    // SAFETY: `connector` is valid per the function's safety contract.
    if unsafe { (*connector).force == DRM_FORCE_OFF } {
        return core::ptr::null_mut();
    }

    // SAFETY: `connector` and `adapter` are valid per the function's safety contract.
    if unsafe { (*connector).force == DRM_FORCE_UNSPECIFIED && !drm_probe_ddc(adapter) } {
        return core::ptr::null_mut();
    }

    // SAFETY: `connector` is valid per the function's safety contract; `drm_do_probe_ddc_edid` is a
    // valid read callback and `adapter` a valid I2C adapter.
    let edid = unsafe {
        _drm_do_get_edid(
            connector,
            drm_do_probe_ddc_edid,
            adapter,
            core::ptr::null_mut(),
        )
    };
    // SAFETY: `connector` is valid per the function's safety contract; `edid` is null or the buffer
    // just returned by `_drm_do_get_edid`.
    unsafe { drm_connector_update_edid_property(connector, edid) };
    edid
}

/// Read EDID data using a custom block read function.
///
/// The EDID may be overridden using debugfs override_edid or firmware EDID,
/// in this priority order. Having either of them bypasses actual EDID reads.
///
/// The returned pointer must be freed using drm_edid_free().
///
/// Return: Pointer to EDID, or NULL if probe/read failed.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `read_block` must be a
/// valid function pointer callable with `context`. Caller assumes ownership of
/// returned `DrmEdid`.
// upstream: drm_edid.c drm_edid_read_custom()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_read_custom(
    connector: *mut DrmConnector,
    read_block: ReadBlockFn,
    context: *mut c_void,
) -> *const DrmEdid {
    let mut size: usize = 0;

    // SAFETY: `connector` is valid and `read_block`/`context` satisfy the function's safety
    // contract; `size` is a live local.
    let edid = unsafe { _drm_do_get_edid(connector, read_block, context, &mut size) };
    if edid.is_null() {
        return core::ptr::null();
    }

    // Sanity check for now.
    if size == 0 {
        edid_warn!("drm_WARN_ON(!size)");
    }

    // SAFETY: `edid` is non-null (checked above) and is the buffer of `size` bytes returned by
    // `_drm_do_get_edid`.
    let drm_edid = unsafe { _drm_edid_alloc(edid as *const c_void, size) };
    if drm_edid.is_null() {
        // SAFETY: the container allocation failed, so `edid` from `_drm_do_get_edid` is still owned
        // here and is released.
        unsafe { drm_kapi::memory::kfree(edid) };
    }

    drm_edid
}

/// Read EDID using the given I2C adapter.
///
/// Prefer initializing connector->ddc with drm_connector_init_with_ddc() and
/// using drm_edid_read() instead of this function.
///
/// Return: Pointer to EDID, or NULL if probe/read failed.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `adapter` must point to
/// a valid `I2cAdapter`. Caller assumes ownership of returned `DrmEdid`.
// upstream: drm_edid.c drm_edid_read_ddc()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_read_ddc(
    connector: *mut DrmConnector,
    adapter: *mut c_void,
) -> *const DrmEdid {
    // SAFETY: `connector` is valid per the function's safety contract.
    if unsafe { (*connector).force == DRM_FORCE_OFF } {
        return core::ptr::null();
    }

    // SAFETY: `connector` and `adapter` are valid per the function's safety contract.
    if unsafe { (*connector).force == DRM_FORCE_UNSPECIFIED && !drm_probe_ddc(adapter) } {
        return core::ptr::null();
    }

    // Note: Do *not* call connector updates here.
    // SAFETY: `connector` and `adapter` are valid per the function's safety contract.
    unsafe { drm_edid_read_custom(connector, drm_do_probe_ddc_edid, adapter) }
}

/// Read EDID using the connector's I2C adapter.
///
/// Return: Pointer to EDID, or NULL if probe/read failed.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` whose `ddc` field (if
/// present) points to a valid `I2cAdapter`. Caller assumes ownership of returned
/// `DrmEdid`.
// upstream: drm_edid.c drm_edid_read()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_read(connector: *mut DrmConnector) -> *const DrmEdid {
    // SAFETY: `connector` is valid per the function's safety contract.
    if unsafe { (*connector).ddc.is_null() } {
        edid_warn!("drm_WARN_ON(!connector->ddc)");
        return core::ptr::null();
    }

    // SAFETY: `connector` is valid per the function's safety contract, and its `ddc` field is
    // non-null (checked above).
    unsafe { drm_edid_read_ddc(connector, (*connector).ddc) }
}

/// Get the vendor and product identification.
///
/// # Safety
///
/// `id` must be non-null, aligned, and point to unaliased writable memory for
/// `DrmEdidProductId`. If `drm_edid` is non-null, it must point to a valid
/// `DrmEdid` struct.
// upstream: drm_edid.c drm_edid_get_product_id()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_get_product_id(
    drm_edid: *const DrmEdid,
    id: *mut DrmEdidProductId,
) {
    // SAFETY: `drm_edid` is non-null (checked first), so reading its `edid` field is valid.
    if !drm_edid.is_null()
        && unsafe { !(*drm_edid).edid.is_null() && (*drm_edid).size >= EDID_LENGTH }
    {
        // SAFETY: `drm_edid.edid` is non-null and readable for `EDID_LENGTH` bytes (checked
        // above), and `id` is writable for one `DrmEdidProductId` per the function's safety
        // contract. The product id is the 10 bytes at offset 8 of the base block.
        unsafe {
            core::ptr::copy_nonoverlapping(
                core::ptr::addr_of!((*(*drm_edid).edid)._anon_8) as *const u8,
                id as *mut u8,
                core::mem::size_of::<DrmEdidProductId>(),
            );
        }
    } else {
        // SAFETY: per the function's safety contract, `id` is non-null, aligned, and writable for
        // one `DrmEdidProductId`.
        unsafe { core::ptr::write_bytes(id, 0, 1) };
    }
}

// upstream: include/drm/drm_edid.h drm_edid_decode_mfg_id()
fn drm_edid_decode_mfg_id(mfg_id: u16) -> [u8; 4] {
    [
        b'@' + ((mfg_id >> 10) & 0x1f) as u8,
        b'@' + ((mfg_id >> 5) & 0x1f) as u8,
        b'@' + (mfg_id & 0x1f) as u8,
        0,
    ]
}

// upstream: drm_edid.c decode_date()
fn decode_date(id: &DrmEdidProductId) -> String {
    let week = id.week_of_manufacture as i32;
    let year = id.year_of_manufacture as i32 + 1990;

    if week == 0xff {
        format!("model year: {}", year)
    } else if week == 0 {
        format!("year of manufacture: {}", year)
    } else {
        format!("week/year of manufacture: {}/{}", week, year)
    }
}

/// Print decoded product id to printer.
///
/// See VESA E-EDID 1.4 section 3.4.
///
/// # Safety
///
/// `p` must be non-null, aligned, and point to a valid `DrmPrinter`. `id` must
/// point to a valid `DrmEdidProductId`.
// upstream: drm_edid.c drm_edid_print_product_id()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_print_product_id(
    p: *mut DrmPrinter,
    id: *const DrmEdidProductId,
    raw: bool,
) {
    // SAFETY: `id` points to a valid `DrmEdidProductId` per the function's safety contract.
    let id = unsafe { &*id };
    let vend = drm_edid_decode_mfg_id(u16::from_be(id.manufacturer_name));
    let vend = core::str::from_utf8(&vend[..3]).unwrap_or("");
    let product_code = id.product_code;
    let serial = id.serial_number;
    let date = decode_date(id);

    drm_printf_str(
        p,
        &format!(
            "manufacturer name: {}, product code: {}, serial number: {}, {}\n",
            vend,
            u16::from_le(product_code),
            u32::from_le(serial),
            date
        ),
    );

    if raw {
        // SAFETY: `id` is a valid DrmEdidProductId (see above), so the slice covers exactly its size_of bytes.
        let bytes = unsafe {
            core::slice::from_raw_parts(
                id as *const DrmEdidProductId as *const u8,
                core::mem::size_of::<DrmEdidProductId>(),
            )
        };
        let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
        drm_printf_str(p, &format!("raw product id: {}\n", hex));
    }
}

/// Emit a formatted string through the DRM printer.
// upstream: include/drm/drm_print.h drm_printf()
fn drm_printf_str(p: *mut DrmPrinter, s: &str) {
    let mut buf = alloc::vec::Vec::with_capacity(s.len() + 1);
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    // SAFETY: `buf` is a local vector on the stack with capacity `s.len() + 1`, populated
    // with valid bytes from `s`, NUL-terminated, and remains alive and pinned in memory for
    // the duration of synchronous `drm_puts`. `p` is expected to point to a valid `DrmPrinter`
    // provided by the caller.
    unsafe { crate::drm_print_upstream::drm_puts(p, buf.as_ptr() as *const c_char) };
}

/// Read the 2-byte manufacturer ID from an EDID base block.
///
/// # Safety
///
/// `edid` must be non-null, aligned, and point to at least 10 initialized,
/// readable bytes (reads bytes 8..10).
// upstream: include/drm/drm_edid.h EDID_PRODUCT_ID()/mfg_id: bytes 8..10 and 10..12 of the base block
#[inline]
unsafe fn edid_mfg_id(edid: *const Edid) -> [u8; 2] {
    // SAFETY: `edid` points to at least 10 readable bytes per the function contract, so offset 8 is in bounds.
    let p = unsafe { (edid as *const u8).add(8) };
    // SAFETY: `p` and `p + 1` are bytes 8 and 9 of the base block, in bounds per the contract above.
    unsafe { [*p, *p.add(1)] }
}

/// Read the 2-byte product code from an EDID base block.
///
/// # Safety
///
/// `edid` must be non-null, aligned, and point to at least 12 initialized,
/// readable bytes (reads bytes 10..12).
#[inline]
unsafe fn edid_prod_code(edid: *const Edid) -> [u8; 2] {
    // SAFETY: `edid` points to at least 12 readable bytes per the function contract, so offset 10 is in bounds.
    let p = unsafe { (edid as *const u8).add(10) };
    // SAFETY: `p` and `p + 1` are bytes 10 and 11 of the base block, in bounds per the contract above.
    unsafe { [*p, *p.add(1)] }
}

/// Get a panel's ID from EDID.
///
/// This function uses the first block of the EDID of a panel and (assuming that
/// the EDID is valid) extracts the ID out of it. The ID is a 32-bit value (16
/// bits of manufacturer ID and 16 bits of per-manufacturer ID).
///
/// Return: A 32-bit ID that should be different for each make/model of panel.
///         Return 0 if the EDID size is less than a base block.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid` struct whose
/// `edid` buffer is readable for at least 12 bytes when `size >= 12`.
// upstream: drm_edid.c drm_edid_get_panel_id()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_get_panel_id(drm_edid: *const DrmEdid) -> u32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let edid = unsafe { (*drm_edid).edid };

    // SAFETY: same `drm_edid` proof as the line above.
    if unsafe { (*drm_edid).size } < EDID_LENGTH {
        return 0;
    }

    // The bottom half (the product id) is decoded as little endian, the top half
    // (the mfg_id) is stored big endian; any unique number is fine.
    // SAFETY: `edid` is the base block of the valid DrmEdid and has at least 12 readable bytes (size checked above).
    let [m0, m1] = unsafe { edid_mfg_id(edid) };
    // SAFETY: same `edid` proof as the line above; bytes 10..12 are within those 12 bytes.
    let [p0, p1] = unsafe { edid_prod_code(edid) };
    let product = p0 as u32 | ((p1 as u32) << 8);
    ((m0 as u32) << 24) | ((m1 as u32) << 16) | product
}

/// Get a panel's EDID base block.
///
/// This function returns the drm_edid containing the first block of the EDID of
/// a panel. It must assume that the EDID is correct, at least as far as the base
/// block is concerned. Caller should call drm_edid_free() after use.
///
/// Return: Pointer to allocated EDID base block, or NULL on any failure.
///
/// # Safety
///
/// `adapter` must be non-null, aligned, and point to a valid `I2cAdapter`.
/// Caller assumes ownership of returned EDID base block memory.
// upstream: drm_edid.c drm_edid_read_base_block()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_read_base_block(adapter: *mut c_void) -> *const DrmEdid {
    let base_block = drm_kapi::memory::kzalloc(EDID_LENGTH, GFP_KERNEL) as *mut u8;
    if base_block.is_null() {
        return core::ptr::null();
    }

    // SAFETY: `base_block` is a fresh non-null kzalloc buffer of EDID_LENGTH bytes; `adapter` is valid per the function contract.
    let status = unsafe { edid_block_read(base_block, 0, drm_do_probe_ddc_edid, adapter) };

    // SAFETY: `base_block` is a live EDID_LENGTH-byte buffer (non-null, checked above).
    unsafe { edid_block_status_print(status, base_block as *const Edid, 0) };

    // SAFETY: `base_block` is a live EDID_LENGTH-byte buffer (non-null, checked above).
    if !edid_block_status_valid(status, unsafe { edid_block_tag(base_block) }) {
        // SAFETY: `base_block` is a live EDID_LENGTH-byte buffer (non-null, checked above).
        unsafe { edid_block_dump(DrmLogLevel::Info, base_block, 0) };
        // SAFETY: `base_block` came from kzalloc above and is freed once on this path.
        unsafe { drm_kapi::memory::kfree(base_block) };
        return core::ptr::null();
    }

    // SAFETY: `base_block` is a non-null, status-validated EDID_LENGTH-byte buffer.
    unsafe { _drm_edid_alloc(base_block as *const c_void, EDID_LENGTH) }
}

// ---------------------------------------------------------------------------
// Quirks, mode list fixups and detailed-timing walkers.
// ---------------------------------------------------------------------------

/// Recover an enclosing `DrmDisplayMode` pointer from an embedded `head` link.
///
/// # Safety
///
/// `link` must be non-null and point to the `head` field of a valid, allocated
/// `DrmDisplayMode` struct.
// upstream: drm_edid.c struct drm_display_mode list helpers
#[inline]
unsafe fn mode_entry(link: *mut ListHead) -> *mut DrmDisplayMode {
    // SAFETY: `link` is the `head` field of a live DrmDisplayMode per the function contract, so stepping back by its offset stays in that allocation.
    unsafe {
        (link as *mut u8).sub(core::mem::offset_of!(DrmDisplayMode, head)) as *mut DrmDisplayMode
    }
}

/// Iterate a `struct drm_display_mode` list (`list_for_each_entry_safe`).
///
/// # Safety
///
/// # Safety
///
/// `head` must point to an initialized circular doubly-linked `ListHead` whose
/// elements are embedded `head` fields of valid `DrmDisplayMode` structs.
#[inline]
unsafe fn for_each_mode(head: *mut ListHead, mut f: impl FnMut(*mut DrmDisplayMode)) {
    // SAFETY: `head` is an initialized circular list head per the function contract.
    let mut cursor = unsafe { (*head).next };
    while cursor != head {
        // SAFETY: `cursor` is a node of the initialized list per the function contract.
        let next = unsafe { (*cursor).next };
        // SAFETY: `cursor` is a valid list node per the function contract, so it is an embedded head field.
        f(unsafe { mode_entry(cursor) });
        cursor = next;
    }
}

/// Look up matching hardware quirks for an EDID.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid` struct.
// upstream: drm_edid.c edid_get_quirks()
unsafe fn edid_get_quirks(drm_edid: *const DrmEdid) -> u32 {
    for quirk in EDID_QUIRK_LIST.iter() {
        // SAFETY: `drm_edid` is valid per the function contract; the ident only borrows a null name.
        if unsafe {
            drm_edid_match(
                drm_edid,
                &DrmEdidIdent {
                    panel_id: quirk.panel_id,
                    name: core::ptr::null_mut(),
                },
            )
        } {
            return quirk.quirks;
        }
    }

    0
}

/// Check whether a connector EDID has a specific internal quirk.
///
/// # Safety
///
/// `connector` must point to a valid initialized `DrmConnector`.
// upstream: drm_edid.c drm_edid_has_internal_quirk()
unsafe fn drm_edid_has_internal_quirk(connector: *mut DrmConnector, quirk: u32) -> bool {
    // SAFETY: `connector` points to a valid initialized DrmConnector per the function contract.
    unsafe { (*connector).display_info.quirks & bit(quirk) != 0 }
}

/// upstream: drm_edid.c drm_edid_has_quirk()
///
/// # Safety
///
/// `connector` must point to a valid initialized `DrmConnector`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_has_quirk(connector: *mut DrmConnector, quirk: u32) -> bool {
    // SAFETY: `connector` points to a valid initialized DrmConnector per the function contract.
    unsafe { (*connector).display_info.quirks & bit(quirk) != 0 }
}

/// Walk the mode list for connector, clearing the preferred status on existing
/// modes and setting it anew for the right mode ala quirks.
///
/// # Safety
///
/// # Safety
///
/// `connector` must point to a valid initialized `DrmConnector` whose `probed_modes`
/// list is initialized and valid for traversal and flag modification.
// upstream: drm_edid.c edid_fixup_preferred()
unsafe fn edid_fixup_preferred(connector: *mut DrmConnector) {
    // SAFETY: `connector` is valid and its probed_modes is an initialized list per the function contract.
    if unsafe { drm_kapi::list::list_empty(&(*connector).probed_modes) } {
        return;
    }

    let mut target_refresh = 0;
    // SAFETY: `connector` is valid per the function contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_PREFER_LARGE_60) } {
        target_refresh = 60;
    }
    // SAFETY: `connector` is valid per the function contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_PREFER_LARGE_75) } {
        target_refresh = 75;
    }

    // SAFETY: `connector` is valid per the function contract; addr_of_mut only forms a raw pointer.
    let head = unsafe { core::ptr::addr_of_mut!((*connector).probed_modes) };
    // SAFETY: `head` addresses the initialized probed_modes list head; `(*head).next` is one of its nodes.
    let mut preferred_mode = unsafe { mode_entry((*head).next) };

    // SAFETY: `head` is the initialized probed_modes list (function contract); the closure only touches modes of that list. The closing line of this call (below) closes this block, which also covers the closure body.
    unsafe {
        for_each_mode(head, |cur_mode| {
            (*cur_mode).r#type &= !(DRM_MODE_TYPE_PREFERRED as u8);

            if cur_mode == preferred_mode {
                return;
            }

            // Largest mode is preferred.
            if mode_size(cur_mode) > mode_size(preferred_mode) {
                preferred_mode = cur_mode;
            }

            let cur_vrefresh = crate::drm_modes_upstream::drm_mode_vrefresh(cur_mode);
            let preferred_vrefresh = crate::drm_modes_upstream::drm_mode_vrefresh(preferred_mode);
            // At a given size, try to get closest to target refresh.
            if mode_size(cur_mode) == mode_size(preferred_mode)
                && mode_refresh_diff(cur_vrefresh, target_refresh)
                    < mode_refresh_diff(preferred_vrefresh, target_refresh)
            {
                preferred_mode = cur_mode;
            }
        })
    };

    // SAFETY: `preferred_mode` is a node of the initialized probed_modes list per the function contract.
    unsafe { (*preferred_mode).r#type |= DRM_MODE_TYPE_PREFERRED as u8 };
}

/// Calculate the pixel area (width * height) of a mode.
///
/// # Safety
///
/// `m` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c MODE_SIZE()
#[inline]
unsafe fn mode_size(m: *const DrmDisplayMode) -> i32 {
    // SAFETY: `m` is a valid DrmDisplayMode per the function contract.
    unsafe { (*m).hdisplay as i32 * (*m).vdisplay as i32 }
}

// upstream: drm_edid.c MODE_REFRESH_DIFF()
#[inline]
fn mode_refresh_diff(c: i32, t: i32) -> i32 {
    (c - t).abs()
}

/// Check whether a mode uses reduced blanking.
///
/// # Safety
///
/// `mode` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c mode_is_rb()
unsafe fn mode_is_rb(mode: *const DrmDisplayMode) -> bool {
    // SAFETY: `mode` is a valid DrmDisplayMode per the function contract.
    let m = unsafe { &*mode };
    (m.htotal as i32 - m.hdisplay as i32 == 160)
        && (m.hsync_end as i32 - m.hdisplay as i32 == 80)
        && (m.hsync_end as i32 - m.hsync_start as i32 == 32)
        && (m.vsync_start as i32 - m.vdisplay as i32 == 3)
}

/// Walk the DMT mode list looking for a match for the given parameters.
///
/// Return: A newly allocated copy of the mode, or NULL if not found.
///
/// # Safety
///
/// `dev` must be non-null, aligned, and point to a valid `DrmDevice`. Caller
/// assumes ownership of the returned mode.
// upstream: drm_edid.c drm_mode_find_dmt()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_mode_find_dmt(
    dev: *mut DrmDevice,
    hsize: i32,
    vsize: i32,
    fresh: i32,
    rb: bool,
) -> *mut DrmDisplayMode {
    for t in DRM_DMT_MODES.iter() {
        let ptr = mode_from_tpl(t);

        if hsize != ptr.hdisplay as i32 {
            continue;
        }
        if vsize != ptr.vdisplay as i32 {
            continue;
        }
        // SAFETY: `ptr` is a local, fully initialized mode from the DMT template table.
        if fresh != unsafe { crate::drm_modes_upstream::drm_mode_vrefresh(&ptr) } {
            continue;
        }
        // SAFETY: `ptr` is a local, fully initialized mode from the DMT template table.
        if rb != unsafe { mode_is_rb(&ptr) } {
            continue;
        }

        // SAFETY: `dev` is a valid DrmDevice per the function contract; `ptr` is a local initialized mode.
        return unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &ptr) };
    }

    core::ptr::null_mut()
}

/// Check whether a detailed timing descriptor matches a display descriptor type.
///
/// # Safety
///
/// `descriptor` must be non-null, aligned, and point to an 18-byte `DetailedTiming`.
// upstream: drm_edid.c is_display_descriptor()
unsafe fn is_display_descriptor(descriptor: *const DetailedTiming, ty: u8) -> bool {
    // The EDID descriptors are only byte-aligned in CTA blocks, so the 16-bit
    // pixel clock is read unaligned, as the C code does.
    // SAFETY: `descriptor` is a valid 18-byte DetailedTiming per the function contract; the unaligned read copies the other_data bytes into a local that outlives the reference.
    let other_copy = unsafe {
        core::ptr::addr_of!((*descriptor).data.other_data)
            .cast::<ManuallyDrop<DetailedNonPixel>>()
            .read_unaligned()
    };
    let other = &*other_copy;
    // SAFETY: `descriptor` is a valid 18-byte DetailedTiming per the function contract; pixel_clock is read unaligned as the C code does.
    (unsafe { read_unaligned(core::ptr::addr_of!((*descriptor).pixel_clock)) }) == 0
        && other.pad1 == 0
        && other.r#type == ty
}

/// Check whether a detailed timing block is a pixel timing descriptor.
///
/// # Safety
///
/// `descriptor` must be non-null, aligned, and point to an 18-byte `DetailedTiming`.
// upstream: drm_edid.c is_detailed_timing_descriptor()
unsafe fn is_detailed_timing_descriptor(descriptor: *const DetailedTiming) -> bool {
    // SAFETY: `descriptor` is a valid 18-byte DetailedTiming per the function contract; pixel_clock is read unaligned.
    (unsafe { read_unaligned(core::ptr::addr_of!((*descriptor).pixel_clock)) }) != 0
}

/// Detailed-block callback (`detailed_cb`).
///
/// # Safety
///
/// `timing` must point to an 18-byte detailed timing descriptor. `closure` is an
/// opaque pointer passed by the caller.
pub type DetailedCb = unsafe fn(timing: *const DetailedTiming, closure: *mut c_void);

/// Iterate over detailed timing descriptors within a CEA extension block.
///
/// # Safety
///
/// `ext` must point to at least `EDID_LENGTH` (128) readable bytes of a CEA block.
/// `cb` must be a valid callback adhering to `DetailedCb` and callable with `closure`.
// upstream: drm_edid.c cea_for_each_detailed_block()
unsafe fn cea_for_each_detailed_block(ext: *const u8, cb: DetailedCb, closure: *mut c_void) {
    // SAFETY: `ext` points to at least EDID_LENGTH readable bytes per the function contract; offset 2 is in bounds.
    let d = unsafe { *ext.add(0x02) };
    // `d` comes from the EDID and is range-checked below before `det_base` is dereferenced.
    let det_base = ext.wrapping_add(d as usize);

    if !(4..=127).contains(&d) {
        return;
    }

    let n = (127 - d as usize) / 18;
    for i in 0..n {
        // SAFETY: `cb` is a valid DetailedCb per the function contract; for i < n, offset d + 18*i + 18 <= 127, inside the CEA block.
        unsafe { cb(det_base.add(18 * i) as *const DetailedTiming, closure) };
    }
}

/// Iterate over detailed timing descriptors within a VTB extension block.
///
/// # Safety
///
/// `ext` must point to at least `EDID_LENGTH` (128) readable bytes of a VTB block.
/// `cb` must be a valid callback adhering to `DetailedCb` and callable with `closure`.
// upstream: drm_edid.c vtb_for_each_detailed_block()
unsafe fn vtb_for_each_detailed_block(ext: *const u8, cb: DetailedCb, closure: *mut c_void) {
    // SAFETY: `ext` points to at least 128 readable bytes per the function contract; offset 2 is in bounds.
    let n = core::cmp::min(unsafe { *ext.add(0x02) } as i32, 6) as usize;
    // SAFETY: offset 5 is inside the 128-byte VTB block per the function contract.
    let det_base = unsafe { ext.add(5) };

    // SAFETY: offset 1 is inside the readable 128-byte VTB block per the function contract.
    if unsafe { *ext.add(0x01) } != 1 {
        return; // unknown version
    }

    for i in 0..n {
        // SAFETY: `cb` is a valid DetailedCb per the function contract; n <= 6 keeps 5 + 18*i + 18 <= 113 inside the block.
        unsafe { cb(det_base.add(18 * i) as *const DetailedTiming, closure) };
    }
}

/// Iterate over detailed timing blocks across base and extension blocks of an EDID.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`. `cb` must be a valid callback
/// adhering to `DetailedCb` and callable with `closure`.
// upstream: drm_edid.c drm_for_each_detailed_block()
unsafe fn drm_for_each_detailed_block(
    drm_edid: *const DrmEdid,
    cb: DetailedCb,
    closure: *mut c_void,
) {
    if drm_edid.is_null() {
        return;
    }

    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    let base = unsafe { (*drm_edid).edid };
    for i in 0..EDID_DETAILED_TIMINGS {
        // SAFETY: `base` is the valid base block; i < EDID_DETAILED_TIMINGS indexes inside detailed_timings, and `cb` is a valid DetailedCb.
        unsafe { cb(core::ptr::addr_of!((*base).detailed_timings[i]), closure) };
    }

    // SAFETY: DrmEdidIter is plain data for which the all-zero pattern is valid; drm_edid_iter_begin initializes it before any use.
    let mut edid_iter: DrmEdidIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per the function contract; `edid_iter` is a local.
    unsafe { drm_edid_iter_begin(drm_edid, &mut edid_iter) };
    loop {
        // SAFETY: `edid_iter` was initialized by drm_edid_iter_begin above.
        let ext = unsafe { __drm_edid_iter_next(&mut edid_iter) };
        if ext.is_null() {
            break;
        }
        // SAFETY: `ext` was returned by the iterator and checked non-null above.
        match unsafe { *ext } {
            // SAFETY: `ext` is a valid extension block from the iterator (tag matched CEA_EXT).
            CEA_EXT => unsafe { cea_for_each_detailed_block(ext, cb, closure) },
            // SAFETY: `ext` is a valid extension block from the iterator (tag matched VTB_EXT).
            VTB_EXT => unsafe { vtb_for_each_detailed_block(ext, cb, closure) },
            _ => {}
        }
    }
    // SAFETY: `edid_iter` was started by drm_edid_iter_begin above.
    unsafe { drm_edid_iter_end(&mut edid_iter) };
}

/// Callback to check if a descriptor specifies reduced blanking.
///
/// # Safety
///
/// `descriptor` must point to a valid `DetailedTiming`. `data` must point to
/// writable `bool` storage.
// upstream: drm_edid.c is_rb()
unsafe fn is_rb(descriptor: *const DetailedTiming, data: *mut c_void) {
    // SAFETY: `data` points to writable bool storage per the function contract.
    let res = unsafe { &mut *(data as *mut bool) };

    // SAFETY: `descriptor` points to a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(descriptor, EDID_DETAIL_MONITOR_RANGE) } {
        return;
    }

    // SAFETY: `descriptor` points to a valid DetailedTiming per the function contract.
    let d = unsafe { &*descriptor };
    // SAFETY: the descriptor is a monitor-range type (checked above), so the other_data union member is the active variant.
    let range = unsafe { &*d.data.other_data };
    // SAFETY: same monitor-range descriptor as above; the range union member is the active variant.
    let range_data = unsafe { &*range.data.range };
    if range_data.flags == DRM_EDID_CVT_SUPPORT_FLAG
        // SAFETY: the flags check above selects the CVT formula member, so reading its flags is the active variant.
        && unsafe { range_data.formula.cvt.flags } & DRM_EDID_CVT_FLAGS_REDUCED_BLANKING != 0
    {
        *res = true;
    }
}

/// Check whether the monitor EDID indicates support for reduced blanking.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// EDID 1.4 defines this explicitly.  For EDID 1.3, we guess, badly.
// upstream: drm_edid.c drm_monitor_supports_rb()
unsafe fn drm_monitor_supports_rb(drm_edid: *const DrmEdid) -> bool {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    if unsafe { (*(*drm_edid).edid).revision } >= 4 {
        let mut ret = false;
        // SAFETY: `drm_edid` is valid per the function contract; `ret` is a live local bool whose address is the writable storage is_rb expects.
        unsafe {
            drm_for_each_detailed_block(drm_edid, is_rb, &mut ret as *mut bool as *mut c_void)
        };
        return ret;
    }

    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    unsafe { drm_edid_is_digital(drm_edid) }
}

/// Callback to locate a GTF2 descriptor within detailed timing blocks.
///
/// # Safety
///
/// `descriptor` must point to a valid `DetailedTiming`. `data` must point to
/// writable `*const DetailedTiming` storage.
// upstream: drm_edid.c find_gtf2()
unsafe fn find_gtf2(descriptor: *const DetailedTiming, data: *mut c_void) {
    let res = data as *mut *const DetailedTiming;

    // SAFETY: `descriptor` points to a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(descriptor, EDID_DETAIL_MONITOR_RANGE) } {
        return;
    }

    // SAFETY: `descriptor` is a valid monitor-range descriptor (checked above), so the other_data/range members are the active variant.
    let range = unsafe { &*(*(*descriptor).data.other_data).data.range };
    if range.flags == DRM_EDID_SECONDARY_GTF_SUPPORT_FLAG {
        // SAFETY: `data` points to writable `*const DetailedTiming` storage per the function contract.
        unsafe { *res = descriptor };
    }
}

/// Search an EDID for a secondary GTF curve descriptor block.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// Find the secondary GTF range descriptor, if any.
unsafe fn find_gtf2_descriptor(drm_edid: *const DrmEdid) -> *const DetailedTiming {
    let mut descriptor: *const DetailedTiming = core::ptr::null();
    // SAFETY: `drm_edid` is valid per the function contract; `descriptor` is a local slot the callback writes a `*const DetailedTiming` into.
    unsafe {
        drm_for_each_detailed_block(
            drm_edid,
            find_gtf2,
            core::ptr::addr_of_mut!(descriptor) as *mut c_void,
        );
    }
    descriptor
}

/// Extract the secondary GTF horizontal break frequency.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// Secondary GTF curve kicks in above some break frequency.
// upstream: drm_edid.c drm_gtf2_hbreak()
unsafe fn drm_gtf2_hbreak(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let descriptor = unsafe { find_gtf2_descriptor(drm_edid) };

    if descriptor.is_null() {
        0
    } else {
        // SAFETY: `descriptor` was selected by find_gtf2 for the secondary GTF flag, so the other_data/range members are the active GTF2 variant.
        let gtf2 = unsafe { &*(*(*descriptor).data.other_data).data.range };
        // SAFETY: same descriptor as above; the GTF2 formula member is the active variant.
        (unsafe { gtf2.formula.gtf2.hfreq_start_khz }) as i32 * 2
    }
}

/// Extract the secondary GTF 2C parameter.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_gtf2_2c()
unsafe fn drm_gtf2_2c(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let descriptor = unsafe { find_gtf2_descriptor(drm_edid) };

    if descriptor.is_null() {
        0
    } else {
        // SAFETY: `descriptor` was selected by find_gtf2 for the secondary GTF flag, so the GTF2 formula member is active.
        let range = unsafe { &*(*(*descriptor).data.other_data).data.range };
        // SAFETY: same GTF2 descriptor as above.
        (unsafe { range.formula.gtf2.c }) as i32
    }
}

/// Extract the secondary GTF M parameter.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_gtf2_m()
unsafe fn drm_gtf2_m(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let descriptor = unsafe { find_gtf2_descriptor(drm_edid) };

    if descriptor.is_null() {
        0
    } else {
        // SAFETY: `descriptor` was selected by find_gtf2 for the secondary GTF flag, so the GTF2 formula member is active.
        let range = unsafe { &*(*(*descriptor).data.other_data).data.range };
        // SAFETY: same GTF2 descriptor as above.
        u16::from_le(unsafe { range.formula.gtf2.m }) as i32
    }
}

/// Extract the secondary GTF K parameter.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_gtf2_k()
unsafe fn drm_gtf2_k(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let descriptor = unsafe { find_gtf2_descriptor(drm_edid) };

    if descriptor.is_null() {
        0
    } else {
        // SAFETY: `descriptor` was selected by find_gtf2 for the secondary GTF flag, so the GTF2 formula member is active.
        let range = unsafe { &*(*(*descriptor).data.other_data).data.range };
        // SAFETY: same GTF2 descriptor as above.
        (unsafe { range.formula.gtf2.k }) as i32
    }
}

/// Extract the secondary GTF 2J parameter.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_gtf2_2j()
unsafe fn drm_gtf2_2j(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let descriptor = unsafe { find_gtf2_descriptor(drm_edid) };

    if descriptor.is_null() {
        0
    } else {
        // SAFETY: `descriptor` was selected by find_gtf2 for the secondary GTF flag, so the GTF2 formula member is active.
        let range = unsafe { &*(*(*descriptor).data.other_data).data.range };
        // SAFETY: same GTF2 descriptor as above.
        (unsafe { range.formula.gtf2.j }) as i32
    }
}

/// Callback to determine the timing generation level supported by a descriptor.
///
/// # Safety
///
/// `descriptor` must point to a valid `DetailedTiming`. `data` must point to
/// writable `i32` storage.
// upstream: drm_edid.c get_timing_level()
unsafe fn get_timing_level(descriptor: *const DetailedTiming, data: *mut c_void) {
    let res = data as *mut i32;

    // SAFETY: `descriptor` points to a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(descriptor, EDID_DETAIL_MONITOR_RANGE) } {
        return;
    }

    // SAFETY: `descriptor` is a valid monitor-range descriptor (checked above); the range member is the active variant.
    let flags = unsafe { (*(*(*descriptor).data.other_data).data.range).flags };
    match flags {
        // SAFETY: `data` points to writable i32 storage per the function contract.
        DRM_EDID_DEFAULT_GTF_SUPPORT_FLAG => unsafe { *res = LEVEL_GTF },
        // SAFETY: `data` points to writable i32 storage per the function contract.
        DRM_EDID_SECONDARY_GTF_SUPPORT_FLAG => unsafe { *res = LEVEL_GTF2 },
        // SAFETY: `data` points to writable i32 storage per the function contract.
        DRM_EDID_CVT_SUPPORT_FLAG => unsafe { *res = LEVEL_CVT },
        _ => {}
    }
}

/// Determine the highest timing standard supported by a monitor EDID.
///
/// # Safety
///
/// `drm_edid` must point to a valid `DrmEdid`.
// Get standard timing level (CVT/GTF/DMT).
// upstream: drm_edid.c standard_timing_level()
unsafe fn standard_timing_level(drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` points to a valid DrmEdid per the function contract.
    let edid = unsafe { (*drm_edid).edid };

    // SAFETY: `edid` is the valid base block of `drm_edid` per the function contract.
    if unsafe { (*edid).revision } >= 4 {
        // If the range descriptor doesn't indicate otherwise default to CVT.
        let mut ret = LEVEL_CVT;

        // SAFETY: `drm_edid` is valid per the function contract; `ret` is a live local i32 that get_timing_level writes through the data pointer.
        unsafe {
            drm_for_each_detailed_block(
                drm_edid,
                get_timing_level,
                core::ptr::addr_of_mut!(ret) as *mut c_void,
            );
        }

        ret
    // SAFETY: `edid` and `drm_edid` are valid per the function contract.
    } else if unsafe { (*edid).revision >= 3 && drm_gtf2_hbreak(drm_edid) != 0 } {
        LEVEL_GTF2
    // SAFETY: `edid` is the valid base block of `drm_edid` per the function contract.
    } else if unsafe { (*edid).revision } >= 2 {
        LEVEL_GTF
    } else {
        LEVEL_DMT
    }
}

// 0 is reserved.  The spec says 0x01 fill for unused timings.  Some old
// monitors fill with ascii space (0x20) instead.
// upstream: drm_edid.c bad_std_timing()
fn bad_std_timing(a: u8, b: u8) -> bool {
    (a == 0x00 && b == 0x00) || (a == 0x01 && b == 0x01) || (a == 0x20 && b == 0x20)
}

/// Calculate the horizontal sync frequency (in kHz) for a display mode.
///
/// # Safety
///
/// `mode` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_mode_hsync()
unsafe fn drm_mode_hsync(mode: *const DrmDisplayMode) -> i32 {
    // SAFETY: `mode` is a valid DrmDisplayMode per the function contract.
    let m = unsafe { &*mode };
    if m.htotal as i32 <= 0 {
        return 0;
    }

    // DIV_ROUND_CLOSEST(mode->clock, mode->htotal)
    let d = m.htotal as i32;
    (m.clock + d / 2) / d
}

/// Synthesize a display mode using GTF2 curve calculations.
///
/// # Safety
///
/// `dev` must point to a valid `DrmDevice`. `drm_edid` must point to a valid
/// `DrmEdid`. Caller assumes ownership of returned mode.
// upstream: drm_edid.c drm_gtf2_mode()
unsafe fn drm_gtf2_mode(
    dev: *mut DrmDevice,
    drm_edid: *const DrmEdid,
    hsize: i32,
    vsize: i32,
    vrefresh_rate: i32,
) -> *mut DrmDisplayMode {
    // This is potentially wrong if there's ever a monitor with more than one
    // ranges section, each claiming a different secondary GTF curve.
    let mut mode =
        // SAFETY: `dev` is a valid DrmDevice per the function contract.
        unsafe { crate::drm_modes_upstream::drm_gtf_mode(dev, hsize, vsize, vrefresh_rate, false, 0) };
    if mode.is_null() {
        return core::ptr::null_mut();
    }

    // SAFETY: `mode` is non-null (checked above) and `drm_edid` is valid per the function contract.
    if unsafe { drm_mode_hsync(mode) > drm_gtf2_hbreak(drm_edid) } {
        // SAFETY: `mode` is the non-null mode allocated above and not yet destroyed.
        unsafe { crate::drm_modes_upstream::drm_mode_destroy(dev, mode) };
        // SAFETY: `dev` and `drm_edid` are valid per the function contract; the drm_gtf2_* arguments are evaluated inside this same block and are covered by it.
        mode = unsafe {
            crate::drm_modes_upstream::drm_gtf_mode_complex(
                dev,
                hsize,
                vsize,
                vrefresh_rate,
                false,
                0,
                drm_gtf2_m(drm_edid),
                drm_gtf2_2c(drm_edid),
                drm_gtf2_k(drm_edid),
                drm_gtf2_2j(drm_edid),
            )
        };
    }

    mode
}

/// Take the standard timing params (in this case width, aspect, and refresh)
/// and convert them into a real mode using CVT/GTF/DMT.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` with an initialized `dev`.
/// `drm_edid` must point to a valid `DrmEdid`. `t` must point to a valid 2-byte
/// `StdTiming` descriptor. Caller assumes ownership of returned mode.
// upstream: drm_edid.c drm_mode_std()
unsafe fn drm_mode_std(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
    t: *const StdTiming,
) -> *mut DrmDisplayMode {
    // SAFETY: `connector` is a valid DrmConnector per the function contract.
    let dev = unsafe { (*connector).dev };
    let mut mode: *mut DrmDisplayMode;
    // SAFETY: `t` points to a valid 2-byte StdTiming per the function contract.
    let vfreq_aspect = unsafe { (*t).vfreq_aspect };
    // SAFETY: `t` points to a valid 2-byte StdTiming per the function contract.
    let hsize_raw = unsafe { (*t).hsize };
    let aspect_ratio =
        ((vfreq_aspect as u32) & EDID_TIMING_ASPECT_MASK) >> EDID_TIMING_ASPECT_SHIFT;
    let vfreq = ((vfreq_aspect as u32) & EDID_TIMING_VFREQ_MASK) >> EDID_TIMING_VFREQ_SHIFT;
    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    let timing_level = unsafe { standard_timing_level(drm_edid) };

    if bad_std_timing(hsize_raw, vfreq_aspect) {
        return core::ptr::null_mut();
    }

    // According to the EDID spec, the hdisplay = hsize * 8 + 248.
    let mut hsize = hsize_raw as i32 * 8 + 248;
    // vrefresh_rate = vfreq + 60.
    let vrefresh_rate = vfreq as i32 + 60;
    // The vdisplay is calculated based on the aspect ratio.
    let vsize = if aspect_ratio == 0 {
        // SAFETY: `drm_edid` is valid per the function contract, so its base block pointer is valid.
        if unsafe { (*(*drm_edid).edid).revision } < 3 {
            hsize
        } else {
            (hsize * 10) / 16
        }
    } else if aspect_ratio == 1 {
        (hsize * 3) / 4
    } else if aspect_ratio == 2 {
        (hsize * 4) / 5
    } else {
        (hsize * 9) / 16
    };
    let mut vsize = vsize;

    // HDTV hack, part 1.
    if vrefresh_rate == 60 && ((hsize == 1360 && vsize == 765) || (hsize == 1368 && vsize == 769)) {
        hsize = 1366;
        vsize = 768;
    }

    // If this connector already has a mode for this size and refresh rate
    // (because it came from detailed or CVT info), use that instead. This way we
    // don't have to guess at interlace or reduced blanking.
    // SAFETY: `connector` is valid per the function contract; addr_of_mut only forms a raw pointer.
    let head = unsafe { core::ptr::addr_of_mut!((*connector).probed_modes) };
    let mut found = false;
    // SAFETY: `head` addresses the initialized probed_modes list head of `connector`.
    let mut cursor = unsafe { (*head).next };
    while cursor != head {
        // SAFETY: `cursor` is a node of the initialized list, so it is a valid list head field.
        let m = unsafe { mode_entry(cursor) };
        // SAFETY: `m` is a valid mode from the probed list (see above); the three checks in this condition read it.
        if unsafe { (*m).hdisplay as i32 } == hsize
            && unsafe { (*m).vdisplay as i32 } == vsize
            && unsafe { crate::drm_modes_upstream::drm_mode_vrefresh(m) } == vrefresh_rate
        {
            found = true;
            break;
        }
        // SAFETY: `cursor` is a node of the initialized list.
        cursor = unsafe { (*cursor).next };
    }
    if found {
        return core::ptr::null_mut();
    }

    // HDTV hack, part 2.
    if hsize == 1366 && vsize == 768 && vrefresh_rate == 60 {
        // SAFETY: `dev` is a valid DrmDevice per the function contract; the remaining arguments are plain integers and bools.
        mode = unsafe {
            crate::drm_modes_upstream::drm_cvt_mode(
                dev,
                1366,
                768,
                vrefresh_rate,
                false,
                false,
                false,
            )
        };
        if mode.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: `mode` is the non-null mode just returned by drm_cvt_mode above.
        unsafe { (*mode).hdisplay = 1366 };
        // SAFETY: `mode` is the non-null mode just returned by drm_cvt_mode above.
        unsafe { (*mode).hsync_start -= 1 };
        // SAFETY: `mode` is the non-null mode just returned by drm_cvt_mode above.
        unsafe { (*mode).hsync_end -= 1 };
        return mode;
    }

    // Check whether it can be found in the default mode table.
    // SAFETY: `drm_edid` is valid per the function contract.
    if unsafe { drm_monitor_supports_rb(drm_edid) } {
        // SAFETY: `dev` is a valid DrmDevice per the function contract.
        mode = unsafe { drm_mode_find_dmt(dev, hsize, vsize, vrefresh_rate, true) };
        if !mode.is_null() {
            return mode;
        }
    }
    // SAFETY: `dev` is a valid DrmDevice per the function contract.
    mode = unsafe { drm_mode_find_dmt(dev, hsize, vsize, vrefresh_rate, false) };
    if !mode.is_null() {
        return mode;
    }

    // Okay, generate it.
    match timing_level {
        LEVEL_DMT => {}
        LEVEL_GTF => {
            // SAFETY: `dev` is a valid DrmDevice per the function contract.
            mode = unsafe {
                crate::drm_modes_upstream::drm_gtf_mode(dev, hsize, vsize, vrefresh_rate, false, 0)
            }
        }
        // SAFETY: `dev` and `drm_edid` are valid per the function contract.
        LEVEL_GTF2 => mode = unsafe { drm_gtf2_mode(dev, drm_edid, hsize, vsize, vrefresh_rate) },
        LEVEL_CVT => {
            // SAFETY: `dev` is a valid DrmDevice per the function contract; the remaining arguments are plain integers and bools.
            mode = unsafe {
                crate::drm_modes_upstream::drm_cvt_mode(
                    dev,
                    hsize,
                    vsize,
                    vrefresh_rate,
                    false,
                    false,
                    false,
                )
            }
        }
        _ => {}
    }
    mode
}

/// Apply hardware quirks to interlaced detailed timings.
///
/// # Safety
///
/// `mode` must point to a valid, writable `DrmDisplayMode`. `pt` must point
/// to a valid `DetailedPixelTiming` descriptor.
// EDID is delightfully ambiguous about how interlaced modes are to be encoded.
// Our internal representation is of frame height, but some HDTV detailed timings
// are encoded as field height.
// upstream: drm_edid.c drm_mode_do_interlace_quirk()
unsafe fn drm_mode_do_interlace_quirk(mode: *mut DrmDisplayMode, pt: *const DetailedPixelTiming) {
    // The format list here is from CEA, in frame size.
    const CEA_INTERLACED: [(i32, i32); 7] = [
        (1920, 1080),
        (720, 480),
        (1440, 480),
        (2880, 480),
        (720, 576),
        (1440, 576),
        (2880, 576),
    ];

    // SAFETY: `pt` points to a valid DetailedPixelTiming per the function contract.
    if unsafe { (*pt).misc } as i32 & DRM_EDID_PT_INTERLACED as i32 == 0 {
        return;
    }

    for &(w, h) in CEA_INTERLACED.iter() {
        // SAFETY: `mode` is valid and writable per the function contract.
        if unsafe { (*mode).hdisplay as i32 == w && (*mode).vdisplay as i32 == h / 2 } {
            // SAFETY: `mode` is valid and writable per the function contract; these are plain field updates on it.
            unsafe {
                (*mode).vdisplay *= 2;
                (*mode).vsync_start *= 2;
                (*mode).vsync_end *= 2;
                (*mode).vtotal *= 2;
                (*mode).vtotal |= 1;
            }
        }
    }

    // SAFETY: `mode` is valid and writable per the function contract.
    unsafe { (*mode).flags |= DRM_MODE_FLAG_INTERLACE };
}

/// Create a new mode from an EDID detailed timing section. An EDID detailed
/// timing block contains enough info for us to create and return a new struct
/// drm_display_mode.
///
/// # Safety
///
/// `dev` must point to a valid `DrmDevice`. `drm_edid` must point to a valid
/// `DrmEdid`. `timing` must point to an 18-byte `DetailedTiming`. Caller assumes
/// ownership of returned mode.
// upstream: drm_edid.c drm_mode_detailed()
unsafe fn drm_mode_detailed(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
    timing: *const DetailedTiming,
) -> *mut DrmDisplayMode {
    // SAFETY: `connector` is a valid DrmConnector per the function contract.
    let dev = unsafe { (*connector).dev };
    let pt: *const DetailedPixelTiming =
        // SAFETY: `timing` points to a valid 18-byte DetailedTiming per the function contract; addr_of only forms the raw pointer.
        unsafe { core::ptr::addr_of!((*timing).data.pixel_data) as *const DetailedPixelTiming };
    // SAFETY: `pt` points into the valid DetailedTiming's pixel_data (see above).
    let p = unsafe { &*pt };
    let hactive = (((p.hactive_hblank_hi & 0xf0) as u32) << 4) | p.hactive_lo as u32;
    let vactive = (((p.vactive_vblank_hi & 0xf0) as u32) << 4) | p.vactive_lo as u32;
    let hblank = (((p.hactive_hblank_hi & 0xf) as u32) << 8) | p.hblank_lo as u32;
    let vblank = (((p.vactive_vblank_hi & 0xf) as u32) << 8) | p.vblank_lo as u32;
    let hsync_offset =
        (((p.hsync_vsync_offset_pulse_width_hi & 0xc0) as u32) << 2) | p.hsync_offset_lo as u32;
    let hsync_pulse_width = (((p.hsync_vsync_offset_pulse_width_hi & 0x30) as u32) << 4)
        | p.hsync_pulse_width_lo as u32;
    let vsync_offset = (((p.hsync_vsync_offset_pulse_width_hi & 0xc) as u32) << 2)
        | (p.vsync_offset_pulse_width_lo as u32 >> 4);
    let vsync_pulse_width = (((p.hsync_vsync_offset_pulse_width_hi & 0x3) as u32) << 4)
        | (p.vsync_offset_pulse_width_lo as u32 & 0xf);

    // Ignore tiny modes.
    if hactive < 64 || vactive < 64 {
        return core::ptr::null_mut();
    }

    if p.misc & DRM_EDID_PT_STEREO != 0 {
        // SAFETY: `connector` is valid per the function contract.
        edid_dbg!("{} Stereo mode not supported", unsafe {
            connector_tag(connector)
        });
        return core::ptr::null_mut();
    }
    if p.misc & DRM_EDID_PT_SEPARATE_SYNC == 0 {
        // SAFETY: `connector` is valid per the function contract.
        edid_dbg!("{} Composite sync not supported", unsafe {
            connector_tag(connector)
        });
    }

    // It is incorrect if hsync/vsync width is zero.
    if hsync_pulse_width == 0 || vsync_pulse_width == 0 {
        edid_dbg!(
            "{} Incorrect Detailed timing. Wrong Hsync/Vsync pulse width",
            // SAFETY: `connector` is valid per the function contract.
            unsafe { connector_tag(connector) }
        );
        return core::ptr::null_mut();
    }

    let mode: *mut DrmDisplayMode;
    // SAFETY: `connector` is valid per the function contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_FORCE_REDUCED_BLANKING) } {
        // SAFETY: `dev` is a valid DrmDevice per the function contract; hactive and vactive are the parsed timing sizes.
        mode = unsafe {
            crate::drm_modes_upstream::drm_cvt_mode(
                dev,
                hactive as i32,
                vactive as i32,
                60,
                true,
                false,
                false,
            )
        };
        if mode.is_null() {
            return core::ptr::null_mut();
        }
    } else {
        // SAFETY: `dev` is a valid DrmDevice per the function contract.
        let m = unsafe { crate::drm_modes_upstream::drm_mode_create(dev) };
        if m.is_null() {
            return core::ptr::null_mut();
        }
        mode = m;

        // SAFETY: `connector` is valid per the function contract.
        if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_135_CLOCK_TOO_HIGH) } {
            // SAFETY: `mode` is the non-null mode returned by drm_mode_create above.
            unsafe { (*mode).clock = 1088 * 10 };
        } else {
            // SAFETY: `mode` is valid (see above); `timing` is a valid 18-byte DetailedTiming and pixel_clock is read unaligned as in the C code.
            unsafe {
                (*mode).clock =
                    u16::from_le(read_unaligned(core::ptr::addr_of!((*timing).pixel_clock))) as i32
                        * 10;
            }
        }

        // SAFETY: `mode` is the non-null mode returned by drm_mode_create above and is exclusively owned here.
        unsafe {
            (*mode).hdisplay = hactive as u16;
            (*mode).hsync_start = ((*mode).hdisplay as u32 + hsync_offset) as u16;
            (*mode).hsync_end = ((*mode).hsync_start as u32 + hsync_pulse_width) as u16;
            (*mode).htotal = ((*mode).hdisplay as u32 + hblank) as u16;

            (*mode).vdisplay = vactive as u16;
            (*mode).vsync_start = ((*mode).vdisplay as u32 + vsync_offset) as u16;
            (*mode).vsync_end = ((*mode).vsync_start as u32 + vsync_pulse_width) as u16;
            (*mode).vtotal = ((*mode).vdisplay as u32 + vblank) as u16;
        }

        // Some EDIDs have bogus h/vsync_end values.
        // SAFETY: `mode` is valid (see above).
        if unsafe { (*mode).hsync_end > (*mode).htotal } {
            // SAFETY: `mode` is valid (see above) and `connector` is valid per the function contract.
            unsafe {
                edid_dbg!(
                    "{} reducing hsync_end {}->{}",
                    connector_tag(connector),
                    (*mode).hsync_end,
                    (*mode).htotal
                );
                (*mode).hsync_end = (*mode).htotal;
            }
        }
        // SAFETY: `mode` is valid (see above).
        if unsafe { (*mode).vsync_end > (*mode).vtotal } {
            // SAFETY: `mode` is valid (see above) and `connector` is valid per the function contract.
            unsafe {
                edid_dbg!(
                    "{} reducing vsync_end {}->{}",
                    connector_tag(connector),
                    (*mode).vsync_end,
                    (*mode).vtotal
                );
                (*mode).vsync_end = (*mode).vtotal;
            }
        }

        // SAFETY: `mode` is the new valid mode and `pt` points at this timing's pixel data (see above).
        unsafe { drm_mode_do_interlace_quirk(mode, pt) };

        // SAFETY: `connector` is valid per the function contract.
        if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_DETAILED_SYNC_PP) } {
            // SAFETY: `mode` is the valid new mode (see above).
            unsafe { (*mode).flags |= DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC };
        } else {
            // SAFETY: `mode` is the valid new mode (see above).
            unsafe {
                (*mode).flags |= if p.misc & DRM_EDID_PT_HSYNC_POSITIVE != 0 {
                    DRM_MODE_FLAG_PHSYNC
                } else {
                    DRM_MODE_FLAG_NHSYNC
                };
            }
            // SAFETY: `mode` is the valid new mode (see above).
            unsafe {
                (*mode).flags |= if p.misc & DRM_EDID_PT_VSYNC_POSITIVE != 0 {
                    DRM_MODE_FLAG_PVSYNC
                } else {
                    DRM_MODE_FLAG_NVSYNC
                };
            }
        }
    }

    // set_size:
    // SAFETY: `mode` is the valid new mode (see above).
    unsafe {
        (*mode).width_mm =
            (p.width_mm_lo as u32 | (((p.width_height_mm_hi & 0xf0) as u32) << 4)) as u16;
        (*mode).height_mm =
            (p.height_mm_lo as u32 | (((p.width_height_mm_hi & 0xf) as u32) << 8)) as u16;
    }

    // SAFETY: `connector` is valid per the function contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_DETAILED_IN_CM) } {
        // SAFETY: `mode` is valid (see above).
        unsafe {
            (*mode).width_mm *= 10;
            (*mode).height_mm *= 10;
        }
    }

    // SAFETY: `connector` is valid per the function contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_DETAILED_USE_MAXIMUM_SIZE) } {
        // SAFETY: `mode` is valid and `drm_edid` is valid per the function contract.
        unsafe {
            (*mode).width_mm = (*(*drm_edid).edid).width_cm as u16 * 10;
            (*mode).height_mm = (*(*drm_edid).edid).height_cm as u16 * 10;
        }
    }

    // SAFETY: `mode` is valid (see above).
    unsafe { (*mode).r#type = DRM_MODE_TYPE_DRIVER as u8 };
    // SAFETY: `mode` is the valid new mode (see above).
    unsafe { crate::drm_modes_upstream::drm_mode_set_name(mode) };

    mode
}

/// Check whether a mode's horizontal frequency falls within a descriptor range.
///
/// # Safety
///
/// `mode` must point to a valid `DrmDisplayMode`. `t` must point to an 18-byte
/// monitor range descriptor.
// upstream: drm_edid.c mode_in_hsync_range()
unsafe fn mode_in_hsync_range(
    mode: *const DrmDisplayMode,
    edid: *const Edid,
    t: *const u8,
) -> bool {
    // SAFETY: `t` points to an 18-byte range descriptor per the function contract; the indices read are below 9.
    let tt = |i: usize| unsafe { *t.add(i) as i32 };
    let mut hmin = tt(7);
    // SAFETY: `edid` is a valid base block per the function contract.
    if unsafe { (*edid).revision } >= 4 {
        hmin += if tt(4) & 0x04 != 0 { 255 } else { 0 };
    }
    let mut hmax = tt(8);
    // SAFETY: `edid` is a valid base block per the function contract.
    if unsafe { (*edid).revision } >= 4 {
        hmax += if tt(4) & 0x08 != 0 { 255 } else { 0 };
    }
    // SAFETY: `mode` is a valid DrmDisplayMode per the function contract.
    let hsync = unsafe { drm_mode_hsync(mode) };

    hsync <= hmax && hsync >= hmin
}

/// Check whether a mode's vertical frequency falls within a descriptor range.
///
/// # Safety
///
/// `mode` must point to a valid `DrmDisplayMode`. `t` must point to an 18-byte
/// monitor range descriptor.
// upstream: drm_edid.c mode_in_vsync_range()
unsafe fn mode_in_vsync_range(
    mode: *const DrmDisplayMode,
    edid: *const Edid,
    t: *const u8,
) -> bool {
    // SAFETY: `t` points to an 18-byte range descriptor per the function contract; the indices read are below 7.
    let tt = |i: usize| unsafe { *t.add(i) as i32 };
    let mut vmin = tt(5);
    // SAFETY: `edid` is a valid base block per the function contract.
    if unsafe { (*edid).revision } >= 4 {
        vmin += if tt(4) & 0x01 != 0 { 255 } else { 0 };
    }
    let mut vmax = tt(6);
    // SAFETY: `edid` is a valid base block per the function contract.
    if unsafe { (*edid).revision } >= 4 {
        vmax += if tt(4) & 0x02 != 0 { 255 } else { 0 };
    }
    // SAFETY: `mode` is a valid DrmDisplayMode per the function contract.
    let vsync = unsafe { crate::drm_modes_upstream::drm_mode_vrefresh(mode) };

    vsync <= vmax && vsync >= vmin
}

/// Determine the maximum supported pixel clock from an EDID range descriptor.
///
/// # Safety
///
/// `edid` must point to a valid 128-byte base EDID block. `t` must point to an
/// 18-byte monitor range descriptor.
// upstream: drm_edid.c range_pixel_clock()
unsafe fn range_pixel_clock(edid: *const Edid, t: *const u8) -> u32 {
    // SAFETY: `t` points to an 18-byte range descriptor per the function contract; the indices read are at most 12.
    let tt = |i: usize| unsafe { *t.add(i) as u32 };

    // unspecified
    if tt(9) == 0 || tt(9) == 255 {
        return 0;
    }

    // 1.4 with CVT support gives us real precision, yay
    // SAFETY: `edid` is a valid base block per the function contract.
    if unsafe { (*edid).revision } >= 4 && tt(10) == DRM_EDID_CVT_SUPPORT_FLAG as u32 {
        return (tt(9) * 10000).wrapping_sub((tt(12) >> 2) * 250);
    }

    // 1.3 is pathetic, so fuzz up a bit
    tt(9) * 10000 + 5001
}

/// Check whether a mode falls within the timing and clock limits of an EDID range.
///
/// # Safety
///
/// `mode` must point to a valid `DrmDisplayMode`. `edid` must point to a valid
/// 128-byte base EDID block. `timing` must point to a valid `DetailedTiming`.
// upstream: drm_edid.c mode_in_range()
unsafe fn mode_in_range(
    mode: *const DrmDisplayMode,
    drm_edid: *const DrmEdid,
    timing: *const DetailedTiming,
) -> bool {
    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    let edid = unsafe { (*drm_edid).edid };
    let t = timing as *const u8;
    // SAFETY: `t` points into the 18-byte timing descriptor per the function contract; the indices read are at most 13.
    let tt = |i: usize| unsafe { *t.add(i) as u32 };

    // SAFETY: `mode`, `edid` and `t` are valid per the function contract.
    if !unsafe { mode_in_hsync_range(mode, edid, t) } {
        return false;
    }

    // SAFETY: `mode`, `edid` and `t` are valid per the function contract.
    if !unsafe { mode_in_vsync_range(mode, edid, t) } {
        return false;
    }

    // SAFETY: `edid` and `t` are valid per the function contract.
    let max_clock = unsafe { range_pixel_clock(edid, t) };
    // SAFETY: `mode` is a valid DrmDisplayMode per the function contract.
    if max_clock != 0 && unsafe { (*mode).clock } as u32 > max_clock {
        return false;
    }

    // 1.4 max horizontal check
    // SAFETY: `edid` is a valid base block per the function contract.
    if unsafe { (*edid).revision } >= 4
        && tt(10) == DRM_EDID_CVT_SUPPORT_FLAG as u32
        && tt(13) != 0
        // SAFETY: `mode` is a valid DrmDisplayMode per the function contract.
        && unsafe { (*mode).hdisplay } as u32 > 8 * (tt(13) + (256 * (tt(12) & 0x3)))
    {
        return false;
    }

    // SAFETY: `mode` and `drm_edid` are valid per the function contract.
    !unsafe { mode_is_rb(mode) && !drm_monitor_supports_rb(drm_edid) }
}

/// Validate whether an inferred mode is supported by a connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `mode` must point to a
/// valid `DrmDisplayMode`.
// upstream: drm_edid.c valid_inferred_mode()
unsafe fn valid_inferred_mode(connector: *const DrmConnector, mode: *const DrmDisplayMode) -> bool {
    let mut ok = false;

    // SAFETY: `connector` is a valid DrmConnector per the function contract.
    let head = unsafe { core::ptr::addr_of!((*connector).probed_modes) as *mut ListHead };
    // SAFETY: `head` is the initialized probed_modes list head.
    let mut cursor = unsafe { (*head).next };
    while cursor != head {
        // SAFETY: `cursor` is a node of the initialized list.
        let m = unsafe { mode_entry(cursor) };
        // SAFETY: `mode` is valid per the function contract; `m` is a list node (above).
        if unsafe { (*mode).hdisplay == (*m).hdisplay }
            && unsafe { (*mode).vdisplay == (*m).vdisplay }
            // SAFETY: `mode` is valid per the function contract; `m` is a list node (above).
            && unsafe {
                crate::drm_modes_upstream::drm_mode_vrefresh(mode)
                    == crate::drm_modes_upstream::drm_mode_vrefresh(m)
            }
        {
            return false; // duplicated
        }
        // SAFETY: `mode` is valid and `m` is a list node (see above).
        if unsafe { (*mode).hdisplay <= (*m).hdisplay && (*mode).vdisplay <= (*m).vdisplay } {
            ok = true;
        }
        // SAFETY: `cursor` is a node of the initialized list.
        cursor = unsafe { (*cursor).next };
    }
    ok
}

/// Add DMT modes that fall within the monitor's supported range.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `edid` must point to a
/// valid 128-byte base EDID block. `timing` must point to a valid `DetailedTiming`.
// upstream: drm_edid.c drm_dmt_modes_for_range()
unsafe fn drm_dmt_modes_for_range(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
    timing: *const DetailedTiming,
) -> i32 {
    let mut modes = 0;
    // SAFETY: `connector` is valid per the function contract.
    let dev = unsafe { (*connector).dev };

    for t in DRM_DMT_MODES.iter() {
        let m = mode_from_tpl(t);
        // SAFETY: `connector`, `drm_edid` and `timing` are valid per the function contract; `m` is a local mode.
        if unsafe { mode_in_range(&m, drm_edid, timing) && valid_inferred_mode(connector, &m) } {
            // SAFETY: `dev` is valid per the function contract; `m` is a local mode.
            let newmode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &m) };
            if !newmode.is_null() {
                // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
                unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
                modes += 1;
            }
        }
    }

    modes
}

/// upstream: drm_edid.c drm_mode_fixup_1366x768(): fix up 1366x768 mode from 1368x768;
/// GFT/CVT can't express 1366 width which isn't dividable by 8.
///
/// # Safety
///
/// `mode` must be non-null, aligned, and point to a valid, writable `DrmDisplayMode`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_mode_fixup_1366x768(mode: *mut DrmDisplayMode) {
    // SAFETY: `mode` is valid per the function contract.
    if unsafe { (*mode).hdisplay == 1368 && (*mode).vdisplay == 768 } {
        // SAFETY: `mode` is valid and writable per the function contract.
        unsafe {
            (*mode).hdisplay = 1366;
            (*mode).hsync_start -= 1;
            (*mode).hsync_end -= 1;
            crate::drm_modes_upstream::drm_mode_set_name(mode);
        }
    }
}

/// Add standard GTF modes that fall within the monitor's supported range.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`. `timing` must point to a valid `DetailedTiming`.
// upstream: drm_edid.c drm_gtf_modes_for_range()
unsafe fn drm_gtf_modes_for_range(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
    timing: *const DetailedTiming,
) -> i32 {
    let mut modes = 0;
    // SAFETY: `connector` is valid per the function contract.
    let dev = unsafe { (*connector).dev };

    for m in EXTRA_MODES.iter() {
        // SAFETY: `dev` is valid per the function contract; the remaining arguments are plain integers and bools.
        let newmode = unsafe {
            crate::drm_modes_upstream::drm_gtf_mode(
                dev, m.w as i32, m.h as i32, m.r as i32, false, 0,
            )
        };
        if newmode.is_null() {
            return modes;
        }

        // SAFETY: `newmode` is non-null (checked above) and valid.
        unsafe { drm_mode_fixup_1366x768(newmode) };
        // SAFETY: `newmode` is a valid non-null mode; `connector`, `drm_edid` and `timing` are valid per the function contract.
        if !unsafe {
            mode_in_range(newmode, drm_edid, timing) || !valid_inferred_mode(connector, newmode)
        } {
            // SAFETY: `newmode` is the mode just created and not yet added or destroyed.
            unsafe { crate::drm_modes_upstream::drm_mode_destroy(dev, newmode) };
            continue;
        }

        // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
        modes += 1;
    }

    modes
}

/// Add secondary GTF modes that fall within the monitor's supported range.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`. `timing` must point to a valid `DetailedTiming`.
// upstream: drm_edid.c drm_gtf2_modes_for_range()
unsafe fn drm_gtf2_modes_for_range(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
    timing: *const DetailedTiming,
) -> i32 {
    let mut modes = 0;
    // SAFETY: `connector` is valid per the function contract.
    let dev = unsafe { (*connector).dev };

    for m in EXTRA_MODES.iter() {
        // SAFETY: `dev` and `drm_edid` are valid per the function contract.
        let newmode = unsafe { drm_gtf2_mode(dev, drm_edid, m.w as i32, m.h as i32, m.r as i32) };
        if newmode.is_null() {
            return modes;
        }

        // SAFETY: `newmode` is non-null (checked above) and valid.
        unsafe { drm_mode_fixup_1366x768(newmode) };
        // SAFETY: `newmode` is a valid non-null mode; `connector`, `drm_edid` and `timing` are valid per the function contract.
        if !unsafe {
            mode_in_range(newmode, drm_edid, timing) || !valid_inferred_mode(connector, newmode)
        } {
            // SAFETY: `newmode` is the mode just created and not yet added or destroyed.
            unsafe { crate::drm_modes_upstream::drm_mode_destroy(dev, newmode) };
            continue;
        }

        // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
        modes += 1;
    }

    modes
}

/// Add CVT modes that fall within the monitor's supported range.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`. `timing` must point to a valid `DetailedTiming`.
// upstream: drm_edid.c drm_cvt_modes_for_range()
unsafe fn drm_cvt_modes_for_range(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
    timing: *const DetailedTiming,
) -> i32 {
    let mut modes = 0;
    // SAFETY: `connector` is valid per the function contract.
    let dev = unsafe { (*connector).dev };
    // SAFETY: `drm_edid` is valid per the function contract.
    let rb = unsafe { drm_monitor_supports_rb(drm_edid) };

    for m in EXTRA_MODES.iter() {
        // SAFETY: `dev` is valid per the function contract; the remaining arguments are plain integers and bools.
        let newmode = unsafe {
            crate::drm_modes_upstream::drm_cvt_mode(
                dev, m.w as i32, m.h as i32, m.r as i32, rb, false, false,
            )
        };
        if newmode.is_null() {
            return modes;
        }

        // SAFETY: `newmode` is non-null (checked above) and valid.
        unsafe { drm_mode_fixup_1366x768(newmode) };
        // SAFETY: `newmode` is a valid non-null mode; `connector`, `drm_edid` and `timing` are valid per the function contract.
        if !unsafe {
            mode_in_range(newmode, drm_edid, timing) || !valid_inferred_mode(connector, newmode)
        } {
            // SAFETY: `newmode` is the mode just created and not yet added or destroyed.
            unsafe { crate::drm_modes_upstream::drm_mode_destroy(dev, newmode) };
            continue;
        }

        // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
        modes += 1;
    }

    modes
}

/// Callback to derive inferred modes from a range descriptor block.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `c` must point to a valid
/// `DetailedModeClosure` whose connector and EDID pointers are valid.
// upstream: drm_edid.c do_inferred_modes()
unsafe fn do_inferred_modes(timing: *const DetailedTiming, c: *mut c_void) {
    // SAFETY: `c` points to a valid DetailedModeClosure per the function contract.
    let closure = unsafe { &mut *(c as *mut DetailedModeClosure) };
    // SAFETY: `timing` is a valid 18-byte DetailedTiming per the function contract. The
    // range view is plain bytes, valid for any contents, and is only used after the
    // descriptor test below.
    let range = unsafe { &*(*(*timing).data.other_data).data.range };

    // SAFETY: `timing` is a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(timing, EDID_DETAIL_MONITOR_RANGE) } {
        return;
    }

    // SAFETY: `closure` is valid (see above) and `timing` is the descriptor being walked.
    closure.modes +=
        unsafe { drm_dmt_modes_for_range(closure.connector, closure.drm_edid, timing) };

    // SAFETY: `closure.drm_edid` is a valid DrmEdid per the function contract.
    if unsafe { (*(*closure.drm_edid).edid).revision } < 2 {
        return; // GTF not defined yet
    }

    match range.flags {
        DRM_EDID_SECONDARY_GTF_SUPPORT_FLAG => {
            // SAFETY: `closure` is valid (see above) and `timing` is the descriptor being walked.
            closure.modes +=
                unsafe { drm_gtf2_modes_for_range(closure.connector, closure.drm_edid, timing) };
        }
        DRM_EDID_DEFAULT_GTF_SUPPORT_FLAG => {
            // SAFETY: `closure` is valid (see above) and `timing` is the descriptor being walked.
            closure.modes +=
                unsafe { drm_gtf_modes_for_range(closure.connector, closure.drm_edid, timing) };
        }
        DRM_EDID_CVT_SUPPORT_FLAG => {
            // SAFETY: `closure.drm_edid` is a valid DrmEdid per the function contract.
            if unsafe { (*(*closure.drm_edid).edid).revision } < 4 {
                return;
            }

            // SAFETY: `closure` is valid (see above) and `timing` is the descriptor being walked.
            closure.modes +=
                unsafe { drm_cvt_modes_for_range(closure.connector, closure.drm_edid, timing) };
        }
        _ => {}
    }
}

/// Derive and add inferred modes from range descriptors to connector probed modes.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_inferred_modes()
unsafe fn add_inferred_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    let mut closure = DetailedModeClosure {
        connector,
        drm_edid,
        preferred: false,
        modes: 0,
    };

    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    if unsafe { (*(*drm_edid).edid).revision } >= 1 {
        // SAFETY: `drm_edid` is valid per the function contract; `closure` is a live local passed as the opaque callback pointer.
        unsafe {
            drm_for_each_detailed_block(
                drm_edid,
                do_inferred_modes,
                &mut closure as *mut _ as *mut c_void,
            );
        }
    }

    closure.modes
}

/// Add established timings III modes from an established timings descriptor.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `timing` must point to
/// a valid `DetailedTiming`.
// upstream: drm_edid.c drm_est3_modes()
unsafe fn drm_est3_modes(connector: *mut DrmConnector, timing: *const DetailedTiming) -> i32 {
    let mut modes = 0;
    // SAFETY: `timing` points to an 18-byte descriptor per the function contract; offset 6 plus the 6 bytes read stays inside it.
    let est = unsafe { (timing as *const u8).add(6) };

    for i in 0..6usize {
        for j in (0..=7usize).rev() {
            let m = (i * 8) + (7 - j);
            if m >= EST3_MODES.len() {
                break;
            }
            // SAFETY: i < 6, so est + i is within the 18-byte descriptor (offset 6 + 5).
            if unsafe { *est.add(i) } & (1 << j) != 0 {
                let e = EST3_MODES[m];
                // SAFETY: `connector` is valid per the function contract.
                let mode = unsafe {
                    drm_mode_find_dmt(
                        (*connector).dev,
                        e.w as i32,
                        e.h as i32,
                        e.r as i32,
                        e.rb != 0,
                    )
                };
                if !mode.is_null() {
                    // SAFETY: `connector` is valid per the function contract and `mode` is non-null (checked above).
                    unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, mode) };
                    modes += 1;
                }
            }
        }
    }

    modes
}

/// Callback to parse established timing modes from a detailed block.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `c` must point to a valid
/// `DetailedModeClosure`.
// upstream: drm_edid.c do_established_modes()
unsafe fn do_established_modes(timing: *const DetailedTiming, c: *mut c_void) {
    // SAFETY: `c` points to a valid DetailedModeClosure per the function contract.
    let closure = unsafe { &mut *(c as *mut DetailedModeClosure) };

    // SAFETY: `timing` is a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(timing, EDID_DETAIL_EST_TIMINGS) } {
        return;
    }

    // SAFETY: `closure` and `timing` are valid per the function contract.
    closure.modes += unsafe { drm_est3_modes(closure.connector, timing) };
}

/// Get established modes from EDID and add them. Each EDID block contains a
/// bitmap of the supported "established modes" list. Tease them out and add
/// them to the global modes list.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_established_modes()
unsafe fn add_established_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `connector` is valid per the function contract.
    let dev = unsafe { (*connector).dev };
    // SAFETY: `drm_edid` is valid per the function contract.
    let edid = unsafe { (*drm_edid).edid };
    // SAFETY: `edid` is the valid base block (see above); addr_of only forms a raw pointer.
    let et = unsafe { core::ptr::addr_of!((*edid).established_timings) };
    // SAFETY: `et` points into the valid base block (see above); the three field reads are plain loads.
    let est_bits: u32 =
        unsafe { (*et).t1 as u32 | ((*et).t2 as u32) << 8 | (((*et).mfg_rsvd as u32 & 0x80) << 9) };
    let mut modes = 0;
    let mut closure = DetailedModeClosure {
        connector,
        drm_edid,
        preferred: false,
        modes: 0,
    };

    for (i, mode_template) in EDID_EST_MODES.iter().enumerate().take(EDID_EST_TIMINGS + 1) {
        if est_bits & (1 << i) != 0 {
            let m = mode_from_tpl(mode_template);
            // SAFETY: `dev` is valid per the function contract; `m` is a local mode.
            let newmode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &m) };
            if !newmode.is_null() {
                // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
                unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
                modes += 1;
            }
        }
    }

    // SAFETY: `edid` is the valid base block (see above).
    if unsafe { (*edid).revision } >= 1 {
        // SAFETY: `drm_edid` is valid per the function contract; `closure` is a live local passed as the opaque callback pointer.
        unsafe {
            drm_for_each_detailed_block(
                drm_edid,
                do_established_modes,
                &mut closure as *mut _ as *mut c_void,
            );
        }
    }

    modes + closure.modes
}

/// Callback to parse standard timing modes from a detailed block.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `c` must point to a valid
/// `DetailedModeClosure`.
// upstream: drm_edid.c do_standard_modes()
unsafe fn do_standard_modes(timing: *const DetailedTiming, c: *mut c_void) {
    // SAFETY: `c` points to a valid DetailedModeClosure per the function contract.
    let closure = unsafe { &mut *(c as *mut DetailedModeClosure) };
    let connector = closure.connector;
    // SAFETY: `timing` is a valid DetailedTiming per the function contract; the descriptor type is checked below before `data` is used.
    let data = unsafe { &*(*timing).data.other_data as *const DetailedNonPixel };

    // SAFETY: `timing` is a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(timing, EDID_DETAIL_STD_MODES) } {
        return;
    }

    for i in 0..6usize {
        // SAFETY: `data` points into the valid descriptor (see above); i < 6 indexes the six standard timings.
        let std = unsafe { core::ptr::addr_of!((*data).data.timings[i]) as *const StdTiming };

        // SAFETY: `connector`, `closure.drm_edid` and `std` are valid per the function contract.
        let newmode = unsafe { drm_mode_std(connector, closure.drm_edid, std) };
        if !newmode.is_null() {
            // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
            unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
            closure.modes += 1;
        }
    }
}

/// Get standard modes from EDID and add them. Standard modes can be calculated
/// using the appropriate standard (DMT, GTF, or CVT). Grab them from EDID and
/// add them to the list.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_standard_modes()
unsafe fn add_standard_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    let mut modes = 0;
    let mut closure = DetailedModeClosure {
        connector,
        drm_edid,
        preferred: false,
        modes: 0,
    };

    for i in 0..EDID_STD_TIMINGS {
        // SAFETY: `connector` and `drm_edid` are valid per the function contract; i < EDID_STD_TIMINGS indexes standard_timings.
        let newmode = unsafe {
            drm_mode_std(
                connector,
                drm_edid,
                core::ptr::addr_of!((*(*drm_edid).edid).standard_timings[i]),
            )
        };
        if !newmode.is_null() {
            // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
            unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
            modes += 1;
        }
    }

    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    if unsafe { (*(*drm_edid).edid).revision } >= 1 {
        // SAFETY: `drm_edid` is valid per the function contract; `closure` is a live local passed as the opaque callback pointer.
        unsafe {
            drm_for_each_detailed_block(
                drm_edid,
                do_standard_modes,
                &mut closure as *mut _ as *mut c_void,
            );
        }
    }

    // XXX should also look for standard codes in VTB blocks.

    modes + closure.modes
}

/// Add CVT modes defined in a detailed CVT descriptor.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `timing` must point to
/// a valid `DetailedTiming`.
// upstream: drm_edid.c drm_cvt_modes()
unsafe fn drm_cvt_modes(connector: *mut DrmConnector, timing: *const DetailedTiming) -> i32 {
    let mut modes = 0;
    // SAFETY: `connector` is valid per the function contract.
    let dev = unsafe { (*connector).dev };
    const RATES: [i32; 5] = [60, 85, 75, 60, 50];
    let empty = [0u8; 3];

    for i in 0..4usize {
        // SAFETY: `timing` is a valid DetailedTiming per the function contract (do_cvt_mode checks the CVT descriptor type); i < 4 indexes the four CVT entries.
        let cvt = unsafe {
            core::ptr::addr_of!((*(*timing).data.other_data).data.cvt[i]) as *const CvtTiming
        };
        // SAFETY: `cvt` points to an element of the valid descriptor (see above).
        let code = unsafe { (*cvt).code };

        if code == empty {
            continue;
        }

        let height = (code[0] as i32 + (((code[1] & 0xf0) as i32) << 4) + 1) * 2;
        let width = match code[1] & 0x0c {
            0x04 => height * 16 / 9,
            0x08 => height * 16 / 10,
            0x0c => height * 15 / 9,
            // default - because compiler doesn't see that we've enumerated all cases
            _ => height * 4 / 3,
        };

        for (j, rate) in RATES.iter().enumerate().take(5).skip(1) {
            if code[2] & (1 << j) != 0 {
                // SAFETY: `dev` is valid per the function contract; the remaining arguments are plain integers and bools.
                let newmode = unsafe {
                    crate::drm_modes_upstream::drm_cvt_mode(
                        dev,
                        width,
                        height,
                        *rate,
                        j == 0,
                        false,
                        false,
                    )
                };
                if !newmode.is_null() {
                    // SAFETY: `connector` is valid per the function contract and `newmode` is non-null (checked above).
                    unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
                    modes += 1;
                }
            }
        }
    }

    modes
}

/// Callback to parse CVT modes from a detailed block.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `c` must point to a valid
/// `DetailedModeClosure`.
// upstream: drm_edid.c do_cvt_mode()
unsafe fn do_cvt_mode(timing: *const DetailedTiming, c: *mut c_void) {
    // SAFETY: `c` points to a valid DetailedModeClosure per the function contract.
    let closure = unsafe { &mut *(c as *mut DetailedModeClosure) };

    // SAFETY: `timing` is a valid DetailedTiming per the function contract.
    if !unsafe { is_display_descriptor(timing, EDID_DETAIL_CVT_3BYTE) } {
        return;
    }

    // SAFETY: `closure` and `timing` are valid per the function contract.
    closure.modes += unsafe { drm_cvt_modes(closure.connector, timing) };
}

/// Parse CVT mode descriptors in an EDID and add them to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_cvt_modes()
unsafe fn add_cvt_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    let mut closure = DetailedModeClosure {
        connector,
        drm_edid,
        preferred: false,
        modes: 0,
    };

    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    if unsafe { (*(*drm_edid).edid).revision } >= 3 {
        // SAFETY: `drm_edid` is valid per the function contract; `closure` is a live local passed as the opaque callback pointer.
        unsafe {
            drm_for_each_detailed_block(
                drm_edid,
                do_cvt_mode,
                &mut closure as *mut _ as *mut c_void,
            )
        };
    }

    // XXX should also look for CVT codes in VTB blocks.

    closure.modes
}

/// Callback to synthesize a mode from a detailed timing block.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `c` must point to a valid
/// `DetailedModeClosure`.
// upstream: drm_edid.c do_detailed_mode()
unsafe fn do_detailed_mode(timing: *const DetailedTiming, c: *mut c_void) {
    // SAFETY: `c` points to a valid DetailedModeClosure per the function contract.
    let closure = unsafe { &mut *(c as *mut DetailedModeClosure) };

    // SAFETY: `timing` is a valid DetailedTiming per the function contract.
    if !unsafe { is_detailed_timing_descriptor(timing) } {
        return;
    }

    // SAFETY: `closure` and `timing` are valid per the function contract.
    let newmode = unsafe { drm_mode_detailed(closure.connector, closure.drm_edid, timing) };
    if newmode.is_null() {
        return;
    }

    if closure.preferred {
        // SAFETY: `newmode` is non-null (checked above) and owned here.
        unsafe { (*newmode).r#type |= DRM_MODE_TYPE_PREFERRED as u8 };
    }

    // Detailed modes are limited to 10kHz pixel clock resolution, so fix up
    // anything that looks like CEA/HDMI mode, but the clock is just slightly off.
    // SAFETY: `closure.connector` is valid and `newmode` is non-null (checked above).
    unsafe { fixup_detailed_cea_mode_clock(closure.connector, newmode) };

    // SAFETY: `closure.connector` is valid and `newmode` is non-null (checked above).
    unsafe { crate::drm_modes_upstream::drm_mode_probed_add(closure.connector, newmode) };
    closure.modes += 1;
    closure.preferred = false;
}

/// Add modes from detailed timings.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_detailed_modes()
unsafe fn add_detailed_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `drm_edid` is a valid DrmEdid per the function contract.
    let edid = unsafe { (*drm_edid).edid };
    // SAFETY: `edid` is the valid base block (see above).
    let preferred = if unsafe { (*edid).revision } >= 4 {
        true // first detailed timing is always preferred
    } else {
        // SAFETY: `edid` is the valid base block (see above).
        unsafe { (*edid).features & DRM_EDID_FEATURE_PREFERRED_TIMING != 0 }
    };
    let mut closure = DetailedModeClosure {
        connector,
        drm_edid,
        preferred,
        modes: 0,
    };

    // SAFETY: `drm_edid` is valid per the function contract; `closure` is a live local passed as the opaque callback pointer.
    unsafe {
        drm_for_each_detailed_block(
            drm_edid,
            do_detailed_mode,
            &mut closure as *mut _ as *mut c_void,
        );
    }

    closure.modes
}

// CTA-861-H Table 60 - CTA Tag Codes
/// CTA data-block tag for audio data blocks.
pub const CTA_DB_AUDIO: u8 = 1;
/// CTA data-block tag for video data blocks.
pub const CTA_DB_VIDEO: u8 = 2;
/// CTA data-block tag for vendor-specific data blocks.
pub const CTA_DB_VENDOR: u8 = 3;
/// CTA data-block tag for speaker-allocation data blocks.
pub const CTA_DB_SPEAKER: u8 = 4;
/// CTA data-block tag for extended-tag data blocks.
pub const CTA_DB_EXTENDED_TAG: u8 = 7;

// CTA-861-H Table 62 - CTA Extended Tag Codes
/// Extended CTA tag for the Video Capability Data Block.
pub const CTA_EXT_DB_VIDEO_CAP: u8 = 0;
/// Extended CTA tag for vendor-specific video data.
pub const CTA_EXT_DB_VENDOR: u8 = 1;
/// Extended CTA tag for HDR static metadata.
pub const CTA_EXT_DB_HDR_STATIC_METADATA: u8 = 6;
/// Extended CTA tag for YCbCr 4:2:0 video data.
pub const CTA_EXT_DB_420_VIDEO_DATA: u8 = 14;
/// Extended CTA tag for the YCbCr 4:2:0 capability map.
pub const CTA_EXT_DB_420_VIDEO_CAP_MAP: u8 = 15;
/// Extended CTA tag for the HDMI Forum EDID Extension Override Data Block.
pub const CTA_EXT_DB_HF_EEODB: u8 = 0x78;
/// Extended CTA tag for the HDMI Forum source capability data block.
pub const CTA_EXT_DB_HF_SCDB: u8 = 0x79;

/// CEA extension flag bit advertising basic audio support.
pub const EDID_BASIC_AUDIO: u8 = 1 << 6;
/// CEA extension flag bit advertising YCbCr 4:4:4 support.
pub const EDID_CEA_YCRCB444: u8 = 1 << 5;
/// CEA extension flag bit advertising YCbCr 4:2:2 support.
pub const EDID_CEA_YCRCB422: u8 = 1 << 4;
/// VCDB flag bit advertising selectable quantization ranges.
pub const EDID_CEA_VCDB_QS: u8 = 1 << 6;

// upstream: drm_displayid_internal.h DATA_BLOCK_CTA
/// DisplayID data-block tag containing a CTA data block.
pub const DATA_BLOCK_CTA: u8 = 0x81;

// upstream: include/uapi/linux/fb.h KHZ2PICOS()
#[inline]
fn khz2picos(a: u32) -> u64 {
    1_000_000_000u64.checked_div(a as u64).unwrap_or(0)
}

/// Search EDID for CEA extension block.
///
/// FIXME: Prefer not returning pointers to raw EDID data.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`. `ext_index`
/// must point to a valid, writable `i32`. The returned raw pointer points
/// directly into the underlying EDID buffer and is only valid while the
/// `DrmEdid` remains alive.
// upstream: drm_edid.c drm_edid_find_extension()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_find_extension(
    drm_edid: *const DrmEdid,
    ext_id: i32,
    ext_index: *mut i32,
) -> *const u8 {
    let mut edid_ext: *const u8 = core::ptr::null();

    // No EDID or EDID extensions.
    // SAFETY: `drm_edid` is non-null here (short-circuit above) and valid per the function contract.
    if drm_edid.is_null() || unsafe { drm_edid_extension_block_count(drm_edid) } == 0 {
        return core::ptr::null();
    }

    // Find CEA extension.
    // SAFETY: `ext_index` is a valid, writable `i32` per the function's safety contract.
    let mut i = unsafe { *ext_index };
    // SAFETY: `drm_edid` is non-null and valid (checked above).
    while i < unsafe { drm_edid_extension_block_count(drm_edid) } {
        // SAFETY: `drm_edid` is valid; i is below the block count checked by the loop condition.
        edid_ext = unsafe { drm_edid_extension_block_data(drm_edid, i) };
        // SAFETY: `edid_ext` was returned by drm_edid_extension_block_data for an index below the block count.
        if unsafe { edid_block_tag(edid_ext) } == ext_id {
            break;
        }
        i += 1;
    }

    // SAFETY: `drm_edid` is valid (see above).
    if i >= unsafe { drm_edid_extension_block_count(drm_edid) } {
        return core::ptr::null();
    }

    // SAFETY: `ext_index` is a valid, writable `i32` per the function's safety contract.
    unsafe { *ext_index = i + 1 };

    edid_ext
}

/// Return true if the EDID has a CTA extension or a DisplayID CTA data block.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_edid_has_cta_extension()
unsafe fn drm_edid_has_cta_extension(drm_edid: *const DrmEdid) -> bool {
    let mut found = false;

    // Look for a top level CEA extension block.
    // SAFETY: DrmEdidIter is plain data for which the all-zero pattern is valid; drm_edid_iter_begin initializes it before use.
    let mut edid_iter: DrmEdidIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per the function contract; `edid_iter` is a local.
    unsafe { drm_edid_iter_begin(drm_edid, &mut edid_iter) };
    loop {
        // SAFETY: `edid_iter` was initialized by drm_edid_iter_begin above.
        let ext = unsafe { __drm_edid_iter_next(&mut edid_iter) };
        if ext.is_null() {
            break;
        }
        // SAFETY: `ext` was returned by the iterator and checked non-null above.
        if unsafe { *ext } == CEA_EXT {
            found = true;
            break;
        }
    }
    // SAFETY: `edid_iter` was started by drm_edid_iter_begin above.
    unsafe { drm_edid_iter_end(&mut edid_iter) };

    if found {
        return true;
    }

    // CEA blocks can also be found embedded in a DisplayID block.
    // SAFETY: DisplayidIter is plain data for which the all-zero pattern is valid; displayid_iter_edid_begin initializes it before use.
    let mut iter: DisplayidIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per the function contract; `iter` is a local.
    unsafe {
        crate::drm_displayid_upstream::displayid_iter_edid_begin(
            drm_edid as *const c_void,
            &mut iter,
        )
    };
    loop {
        // SAFETY: `iter` was initialized by displayid_iter_edid_begin above.
        let block = unsafe { crate::drm_displayid_upstream::__displayid_iter_next(&mut iter) };
        if block.is_null() {
            break;
        }
        // SAFETY: `block` was returned by the iterator and checked non-null above.
        if unsafe { (*block).tag } == DATA_BLOCK_CTA {
            found = true;
            break;
        }
    }
    // SAFETY: `iter` was started by displayid_iter_edid_begin above.
    unsafe { crate::drm_displayid_upstream::displayid_iter_end(&mut iter) };

    found
}

/// Materialised copy of the CEA mode for `vic`, or `None` (the C NULL).
// upstream: drm_edid.c cea_mode_for_vic()
fn cea_mode_for_vic(vic: u8) -> Option<DrmDisplayMode> {
    if vic >= 1 && (vic as usize) < 1 + EDID_CEA_MODES_1.len() {
        return Some(mode_from_tpl(&EDID_CEA_MODES_1[vic as usize - 1]));
    }
    if vic >= 193 && (vic as usize) < 193 + EDID_CEA_MODES_193.len() {
        return Some(mode_from_tpl(&EDID_CEA_MODES_193[vic as usize - 193]));
    }
    None
}

// upstream: drm_edid.c cea_num_vics()
const fn cea_num_vics() -> u8 {
    (193 + EDID_CEA_MODES_193.len()) as u8
}

// upstream: drm_edid.c cea_next_vic()
fn cea_next_vic(mut vic: u8) -> u8 {
    vic += 1;
    if vic == 1 + EDID_CEA_MODES_1.len() as u8 {
        vic = 193;
    }
    vic
}

/// Calculate the alternate clock for the CEA mode (60Hz vs. 59.94Hz etc.)
///
/// # Safety
///
/// `cea_mode` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c cea_mode_alternate_clock()
unsafe fn cea_mode_alternate_clock(cea_mode: *const DrmDisplayMode) -> u32 {
    // SAFETY: `cea_mode` is a valid DrmDisplayMode per the function contract.
    let mut clock = unsafe { (*cea_mode).clock } as u32;

    // SAFETY: `cea_mode` is a valid DrmDisplayMode per the function contract.
    if unsafe { crate::drm_modes_upstream::drm_mode_vrefresh(cea_mode) } % 6 != 0 {
        return clock;
    }

    // edid_cea_modes contains the 59.94Hz variant for 240 and 480 line modes,
    let clock_u64 = clock as u64;
    // SAFETY: `cea_mode` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*cea_mode).vdisplay == 240 || (*cea_mode).vdisplay == 480 } {
        clock = ((clock_u64 * 1001 + 500) / 1000) as u32;
    } else {
        clock = ((clock_u64 * 1000 + 500) / 1001) as u32;
    }

    clock
}

/// For certain VICs the spec allows the vertical front porch to vary by one or
/// two lines. cea_modes[] stores the variant with the shortest vertical front
/// porch, so the other variants are made by increasing the vertical front porch.
///
/// # Safety
///
/// `mode` must be non-null, aligned, and point to a valid, writable `DrmDisplayMode`.
// upstream: drm_edid.c cea_mode_alternate_timings()
unsafe fn cea_mode_alternate_timings(vic: u8, mode: *mut DrmDisplayMode) -> bool {
    // SAFETY: `mode` is a valid, writable DrmDisplayMode per the function contract.
    let m = unsafe { &mut *mode };
    if ((vic == 8 || vic == 9 || vic == 12 || vic == 13) && m.vtotal < 263)
        || ((vic == 23 || vic == 24 || vic == 27 || vic == 28) && m.vtotal < 314)
    {
        m.vsync_start += 1;
        m.vsync_end += 1;
        m.vtotal += 1;

        return true;
    }

    false
}

/// Match a display mode against CEA modes with clock tolerance.
///
/// # Safety
///
/// `to_match` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_match_cea_mode_clock_tolerance()
unsafe fn drm_match_cea_mode_clock_tolerance(
    to_match: *const DrmDisplayMode,
    clock_tolerance: u32,
) -> u8 {
    let mut match_flags = DRM_MODE_MATCH_TIMINGS | DRM_MODE_MATCH_FLAGS;

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).clock } == 0 {
        return 0;
    }

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).picture_aspect_ratio } != 0 {
        match_flags |= DRM_MODE_MATCH_ASPECT_RATIO;
    }

    let mut vic: u8 = 1;
    while vic < cea_num_vics() {
        let Some(mut cea_mode) = cea_mode_for_vic(vic) else {
            vic = cea_next_vic(vic);
            continue;
        };

        // Check both 60Hz and 59.94Hz.
        let clock1 = cea_mode.clock as u32;
        // SAFETY: `cea_mode` is a local valid mode returned by cea_mode_for_vic.
        let clock2 = unsafe { cea_mode_alternate_clock(&cea_mode) };

        // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
        if unsafe {
            abs_diff((*to_match).clock as u32, clock1) > clock_tolerance
                && abs_diff((*to_match).clock as u32, clock2) > clock_tolerance
        } {
            vic = cea_next_vic(vic);
            continue;
        }

        loop {
            // SAFETY: `to_match` is valid per the function contract; `cea_mode` is a local mode.
            if unsafe {
                crate::drm_modes_upstream::drm_mode_match(to_match, &cea_mode, match_flags)
            } {
                return vic;
            }
            // SAFETY: `cea_mode` is a local, writable mode.
            if !unsafe { cea_mode_alternate_timings(vic, &mut cea_mode) } {
                break;
            }
        }
        vic = cea_next_vic(vic);
    }

    0
}

/// Absolute difference of two clocks, as C `abs(a - b)` on the int value.
#[inline]
fn abs_diff(a: u32, b: u32) -> u32 {
    (a as i64 - b as i64).unsigned_abs() as u32
}

/// Look for a CEA mode matching given mode.
///
/// Return: The CEA Video ID (VIC) of the mode or 0 if it isn't a CEA-861 mode.
///
/// # Safety
///
/// `to_match` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_match_cea_mode()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_match_cea_mode(to_match: *const DrmDisplayMode) -> u8 {
    let mut match_flags = DRM_MODE_MATCH_TIMINGS | DRM_MODE_MATCH_FLAGS;

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).clock } == 0 {
        return 0;
    }

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).picture_aspect_ratio } != 0 {
        match_flags |= DRM_MODE_MATCH_ASPECT_RATIO;
    }

    let mut vic: u8 = 1;
    while vic < cea_num_vics() {
        let Some(mut cea_mode) = cea_mode_for_vic(vic) else {
            vic = cea_next_vic(vic);
            continue;
        };

        // Check both 60Hz and 59.94Hz.
        let clock1 = cea_mode.clock as u32;
        // SAFETY: `cea_mode` is a local valid mode returned by cea_mode_for_vic.
        let clock2 = unsafe { cea_mode_alternate_clock(&cea_mode) };

        // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
        if unsafe {
            khz2picos((*to_match).clock as u32) != khz2picos(clock1)
                && khz2picos((*to_match).clock as u32) != khz2picos(clock2)
        } {
            vic = cea_next_vic(vic);
            continue;
        }

        loop {
            // SAFETY: `to_match` is valid per the function contract; `cea_mode` is a local mode.
            if unsafe {
                crate::drm_modes_upstream::drm_mode_match(to_match, &cea_mode, match_flags)
            } {
                return vic;
            }
            // SAFETY: `cea_mode` is a local, writable mode.
            if !unsafe { cea_mode_alternate_timings(vic, &mut cea_mode) } {
                break;
            }
        }
        vic = cea_next_vic(vic);
    }

    0
}

// upstream: drm_edid.c drm_valid_cea_vic()
fn drm_valid_cea_vic(vic: u8) -> bool {
    cea_mode_for_vic(vic).is_some()
}

// upstream: drm_edid.c drm_get_cea_aspect_ratio()
fn drm_get_cea_aspect_ratio(video_code: u8) -> HdmiPictureAspect {
    match cea_mode_for_vic(video_code) {
        Some(mode) => mode.picture_aspect_ratio,
        None => HDMI_PICTURE_ASPECT_NONE,
    }
}

// upstream: drm_edid.c drm_get_hdmi_aspect_ratio()
fn drm_get_hdmi_aspect_ratio(video_code: u8) -> HdmiPictureAspect {
    EDID_4K_MODES[video_code as usize].picture_aspect_ratio
}

/// Compute the alternate clock for an HDMI mode.
///
/// # Safety
///
/// `hdmi_mode` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c hdmi_mode_alternate_clock()
unsafe fn hdmi_mode_alternate_clock(hdmi_mode: *const DrmDisplayMode) -> u32 {
    // SAFETY: `hdmi_mode` is a valid DrmDisplayMode per the function contract.
    unsafe { cea_mode_alternate_clock(hdmi_mode) }
}

/// Match a display mode against HDMI modes with clock tolerance.
///
/// # Safety
///
/// `to_match` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_match_hdmi_mode_clock_tolerance()
unsafe fn drm_match_hdmi_mode_clock_tolerance(
    to_match: *const DrmDisplayMode,
    clock_tolerance: u32,
) -> u8 {
    let mut match_flags = DRM_MODE_MATCH_TIMINGS | DRM_MODE_MATCH_FLAGS;

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).clock } == 0 {
        return 0;
    }

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).picture_aspect_ratio } != 0 {
        match_flags |= DRM_MODE_MATCH_ASPECT_RATIO;
    }

    for (vic, mode_template) in EDID_4K_MODES.iter().enumerate().skip(1) {
        let hdmi_mode = mode_from_tpl(mode_template);

        // Make sure to also match alternate clocks.
        let clock1 = hdmi_mode.clock as u32;
        // SAFETY: `hdmi_mode` is a local valid mode.
        let clock2 = unsafe { hdmi_mode_alternate_clock(&hdmi_mode) };

        // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
        if unsafe {
            abs_diff((*to_match).clock as u32, clock1) > clock_tolerance
                && abs_diff((*to_match).clock as u32, clock2) > clock_tolerance
        } {
            continue;
        }

        // SAFETY: `to_match` is valid per the function contract; `hdmi_mode` is a local mode.
        if unsafe { crate::drm_modes_upstream::drm_mode_match(to_match, &hdmi_mode, match_flags) } {
            return vic as u8;
        }
    }

    0
}

/// Look for a HDMI mode matching given mode. An HDMI mode is one defined in the
/// HDMI vendor specific block.
///
/// Returns the HDMI Video ID (VIC) of the mode or 0 if it isn't one.
///
/// # Safety
///
/// `to_match` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_match_hdmi_mode()
unsafe fn drm_match_hdmi_mode(to_match: *const DrmDisplayMode) -> u8 {
    let mut match_flags = DRM_MODE_MATCH_TIMINGS | DRM_MODE_MATCH_FLAGS;

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).clock } == 0 {
        return 0;
    }

    // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract.
    if unsafe { (*to_match).picture_aspect_ratio } != 0 {
        match_flags |= DRM_MODE_MATCH_ASPECT_RATIO;
    }

    for (vic, mode_template) in EDID_4K_MODES.iter().enumerate().skip(1) {
        let hdmi_mode = mode_from_tpl(mode_template);

        // Make sure to also match alternate clocks.
        let clock1 = hdmi_mode.clock as u32;
        // SAFETY: `hdmi_mode` is a local valid mode.
        let clock2 = unsafe { hdmi_mode_alternate_clock(&hdmi_mode) };

        // SAFETY: `to_match` is a valid DrmDisplayMode per the function contract; `hdmi_mode` is a local mode.
        if unsafe {
            (khz2picos((*to_match).clock as u32) == khz2picos(clock1)
                || khz2picos((*to_match).clock as u32) == khz2picos(clock2))
                && crate::drm_modes_upstream::drm_mode_match(to_match, &hdmi_mode, match_flags)
        } {
            return vic as u8;
        }
    }
    0
}

// upstream: drm_edid.c drm_valid_hdmi_vic()
fn drm_valid_hdmi_vic(vic: u8) -> bool {
    vic > 0 && (vic as usize) < EDID_4K_MODES.len()
}

/// Add alternate clock variants of matching CEA modes.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_alternate_cea_modes()
unsafe fn add_alternate_cea_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    // SAFETY: `connector` is a valid DrmConnector per the function contract.
    let dev = unsafe { (*connector).dev };
    let mut modes = 0;

    // Don't add CTA modes if the CTA extension block is missing.
    // SAFETY: `drm_edid` is valid per the function contract.
    if !unsafe { drm_edid_has_cta_extension(drm_edid) } {
        return 0;
    }

    // Go through all probed modes and create a new mode with the alternate
    // clock for certain CEA modes.
    // SAFETY: ListHead is plain data for which the all-zero pattern is valid; init_list_head initializes it on the next line.
    let mut list: ListHead = unsafe { zeroed() };
    // SAFETY: `list` is a local ListHead whose address is passed for initialization.
    unsafe { drm_kapi::list::init_list_head(core::ptr::addr_of_mut!(list)) };

    // SAFETY: `connector` is a valid DrmConnector per the function contract.
    let head = unsafe { core::ptr::addr_of_mut!((*connector).probed_modes) };
    // SAFETY: `head` is the initialized probed_modes list head.
    let mut cursor = unsafe { (*head).next };
    while cursor != head {
        // SAFETY: `cursor` is a node of the initialized list.
        let mode = unsafe { mode_entry(cursor) };
        // SAFETY: `cursor` is a node of the initialized list.
        cursor = unsafe { (*cursor).next };

        // SAFETY: `mode` is a list node, i.e. a valid DrmDisplayMode.
        let mut vic = unsafe { drm_match_cea_mode(mode) };
        let mut cea_mode: Option<DrmDisplayMode> = None;
        let mut clock2: u32 = 0;

        if drm_valid_cea_vic(vic) {
            let m = cea_mode_for_vic(vic).unwrap();
            // SAFETY: `m` is a local valid mode.
            clock2 = unsafe { cea_mode_alternate_clock(&m) };
            cea_mode = Some(m);
        } else {
            // SAFETY: `mode` is a list node, i.e. a valid DrmDisplayMode.
            vic = unsafe { drm_match_hdmi_mode(mode) };
            if drm_valid_hdmi_vic(vic) {
                let m = mode_from_tpl(&EDID_4K_MODES[vic as usize]);
                // SAFETY: `m` is a local valid mode.
                clock2 = unsafe { hdmi_mode_alternate_clock(&m) };
                cea_mode = Some(m);
            }
        }

        let Some(cea_mode) = cea_mode else {
            continue;
        };

        let clock1 = cea_mode.clock as u32;

        if clock1 == clock2 {
            continue;
        }

        // SAFETY: `mode` is a valid list node.
        if unsafe { (*mode).clock as u32 != clock1 && (*mode).clock as u32 != clock2 } {
            continue;
        }

        // SAFETY: `dev` is valid per the function contract; `cea_mode` is a local mode.
        let newmode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &cea_mode) };
        if newmode.is_null() {
            continue;
        }

        // Carry over the stereo flags.
        // SAFETY: `newmode` is non-null (checked above) and `mode` is a valid list node.
        unsafe { (*newmode).flags |= (*mode).flags & DRM_MODE_FLAG_3D_MASK };

        // The current mode could be either variant. Make sure to pick the
        // "other" clock for the new mode.
        // SAFETY: `mode` is a valid list node.
        if unsafe { (*mode).clock } as u32 != clock1 {
            // SAFETY: `newmode` is non-null (checked above).
            unsafe { (*newmode).clock = clock1 as i32 };
        } else {
            // SAFETY: `newmode` is non-null (checked above).
            unsafe { (*newmode).clock = clock2 as i32 };
        }

        // SAFETY: `newmode` is non-null (checked above) and `list` is a local initialized list head.
        unsafe {
            drm_kapi::list::list_add_tail(
                core::ptr::addr_of_mut!((*newmode).head),
                core::ptr::addr_of_mut!(list),
            );
        }
    }

    while !drm_kapi::list::list_empty(&list) {
        // SAFETY: `list.next` is a node of the local list initialized and filled above, embedded in a DrmDisplayMode.
        let mode = unsafe { mode_entry(list.next) };
        // SAFETY: `mode` is a live node of the local list (see above).
        unsafe { drm_kapi::list::list_del(core::ptr::addr_of_mut!((*mode).head)) };
        // SAFETY: `connector` is valid per the function contract; `mode` was just unlinked from the local list.
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, mode) };
        modes += 1;
    }

    modes
}

// upstream: drm_edid.c svd_to_vic()
fn svd_to_vic(svd: u8) -> u8 {
    // 0-6 bit vic, 7th bit native mode indicator.
    if (1..=64).contains(&svd) || (129..=192).contains(&svd) {
        return svd & 127;
    }

    svd
}

/// Return a display mode for the 0-based vic_index'th VIC across all CTA VDBs in
/// the EDID, or NULL on errors.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` with an initialized `dev`.
/// `display_info.vics`, if non-null, must hold `display_info.vics_len` entries.
/// Caller assumes ownership of returned mode.
// upstream: drm_edid.c drm_display_mode_from_vic_index()
unsafe fn drm_display_mode_from_vic_index(
    connector: *mut DrmConnector,
    vic_index: i32,
) -> *mut DrmDisplayMode {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &(*connector).display_info };
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let dev = unsafe { (*connector).dev };

    if info.vics.is_null()
        || vic_index < 0
        || vic_index >= info.vics_len
        // SAFETY: `info.vics` is non-null and holds `vics_len` entries, and `vic_index` is
        // within `0..vics_len` (checked above).
        || unsafe { (*info.vics.add(vic_index as usize)) == 0 }
    {
        return core::ptr::null_mut();
    }

    // SAFETY: `dev` comes from the live connector; `vics` is non-null and `vic_index` is
    // within `0..vics_len` (checked above).
    unsafe { drm_display_mode_from_cea_vic(dev, *info.vics.add(vic_index as usize)) }
}

/// Add modes from a YCBCR 4:2:0 Video Data Block.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `svds` must point to at
/// least `svds_len` readable bytes.
// upstream: drm_edid.c do_y420vdb_modes(): parse YCBCR 420 only modes from the
// CEA-861-F YCBCR 420 Video Data Block.
unsafe fn do_y420vdb_modes(connector: *mut DrmConnector, svds: *const u8, svds_len: u8) -> i32 {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let dev = unsafe { (*connector).dev };
    let mut modes = 0;

    for i in 0..svds_len as usize {
        // SAFETY: `svds` has at least `svds_len` readable bytes per this function's contract, and
        // `i < svds_len` by the loop range.
        let vic = svd_to_vic(unsafe { *svds.add(i) });

        if !drm_valid_cea_vic(vic) {
            continue;
        }

        let Some(cea) = cea_mode_for_vic(vic) else {
            continue;
        };
        // SAFETY: `dev` is the live device of `connector` and `cea` is a valid local mode.
        let newmode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &cea) };
        if newmode.is_null() {
            break;
        }
        // SAFETY: `connector` is live and `newmode` is non-null (checked above).
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
        modes += 1;
    }

    modes
}

/// Creates a new mode matching the specified CEA VIC.
///
/// Returns: A new drm_display_mode on success or NULL on failure
///
/// # Safety
///
/// `dev` must be non-null, aligned, and point to a valid `DrmDevice`. Caller
/// assumes ownership of returned mode.
// upstream: drm_edid.c drm_display_mode_from_cea_vic()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_display_mode_from_cea_vic(
    dev: *mut DrmDevice,
    video_code: u8,
) -> *mut DrmDisplayMode {
    let Some(cea_mode) = cea_mode_for_vic(video_code) else {
        return core::ptr::null_mut();
    };

    // SAFETY: `dev` is a valid DrmDevice per this function's safety contract; `cea_mode` is a
    // local.
    unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &cea_mode) }
}

/// Parse Video Data Blocks in connector display info and add matching modes.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c add_cta_vdb_modes(): add modes based on VICs parsed in parse_cta_vdb()
unsafe fn add_cta_vdb_modes(connector: *mut DrmConnector) -> i32 {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &(*connector).display_info };
    let mut modes = 0;

    if info.vics.is_null() {
        return 0;
    }

    for i in 0..info.vics_len {
        // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
        let mode = unsafe { drm_display_mode_from_vic_index(connector, i) };
        if !mode.is_null() {
            // SAFETY: `connector` is live and `mode` is non-null (checked above).
            unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, mode) };
            modes += 1;
        }
    }

    modes
}

/// Check whether a mode matches mandatory HDMI 3D stereo requirements.
///
/// # Safety
///
/// `mode` must point to a valid `DrmDisplayMode`. `stereo_mode` must point to
/// a valid `StereoMandatoryMode`.
// upstream: drm_edid.c stereo_match_mandatory()
unsafe fn stereo_match_mandatory(
    mode: *const DrmDisplayMode,
    stereo_mode: &StereoMandatoryMode,
) -> bool {
    // SAFETY: `mode` is a valid DrmDisplayMode per this function's safety contract.
    let interlaced = unsafe { (*mode).flags } & DRM_MODE_FLAG_INTERLACE;

    // SAFETY: `mode` is a valid DrmDisplayMode per this function's safety contract; it is only read
    // here, and `drm_mode_vrefresh` takes it by pointer.
    unsafe {
        (*mode).hdisplay as i32 == stereo_mode.width
            && (*mode).vdisplay as i32 == stereo_mode.height
            && interlaced == (stereo_mode.flags & DRM_MODE_FLAG_INTERLACE)
            && crate::drm_modes_upstream::drm_mode_vrefresh(mode) == stereo_mode.vrefresh
    }
}

/// Add mandatory HDMI 3D stereo modes to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c add_hdmi_mandatory_stereo_modes()
unsafe fn add_hdmi_mandatory_stereo_modes(connector: *mut DrmConnector) -> i32 {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let dev = unsafe { (*connector).dev };
    let mut modes = 0;
    // SAFETY: `ListHead` is two raw link pointers, so the all-zero bit pattern is a valid value; it
    // is re-initialized by init_list_head below.
    let mut stereo_modes: ListHead = unsafe { zeroed() };

    // SAFETY: `stereo_modes` is a live local initialized by zeroed() above; the pointer is valid
    // for the call.
    unsafe { drm_kapi::list::init_list_head(core::ptr::addr_of_mut!(stereo_modes)) };

    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let head = unsafe { core::ptr::addr_of_mut!((*connector).probed_modes) };
    // SAFETY: `head` points to the live probed_modes list head of `connector`.
    let mut cursor = unsafe { (*head).next };
    while cursor != head {
        // SAFETY: `cursor` is a live node of the connector's probed_modes list.
        let mode = unsafe { mode_entry(cursor) };
        // SAFETY: `cursor` is a live list node (see above).
        cursor = unsafe { (*cursor).next };

        for stereo in STEREO_MANDATORY_MODES.iter() {
            // SAFETY: `mode` is a live probed mode and `stereo` is a valid reference.
            if !unsafe { stereo_match_mandatory(mode, stereo) } {
                continue;
            }

            // SAFETY: `dev` is the live device and `mode` is a live probed mode.
            let new_mode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, mode) };
            if new_mode.is_null() {
                continue;
            }

            // SAFETY: `new_mode` is non-null (checked above) and was just returned by
            // drm_mode_duplicate.
            unsafe { (*new_mode).flags |= stereo.flags };
            // SAFETY: `new_mode` is non-null and live (checked above); `stereo_modes` is the
            // initialized local list head.
            unsafe {
                drm_kapi::list::list_add_tail(
                    core::ptr::addr_of_mut!((*new_mode).head),
                    core::ptr::addr_of_mut!(stereo_modes),
                );
            }
            modes += 1;
        }
    }

    // SAFETY: `stereo_modes` is initialized and `head` is the live probed_modes list head.
    unsafe { drm_kapi::list::list_splice_tail(core::ptr::addr_of_mut!(stereo_modes), head) };

    modes
}

/// Add an HDMI mode corresponding to an HDMI VIC to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c add_hdmi_mode()
unsafe fn add_hdmi_mode(connector: *mut DrmConnector, vic: u8) -> i32 {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let dev = unsafe { (*connector).dev };

    if !drm_valid_hdmi_vic(vic) {
        // SAFETY: `connector` is a valid DrmConnector per this function's safety contract (used in
        // the arguments below).
        drm_err_msg(&format!(
            "{} Unknown HDMI VIC: {}",
            unsafe { connector_tag(connector) },
            vic
        ));
        return 0;
    }

    let m = mode_from_tpl(&EDID_4K_MODES[vic as usize]);
    // SAFETY: `dev` is the live device of `connector` and `m` is a local mode.
    let newmode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &m) };
    if newmode.is_null() {
        return 0;
    }
    // SAFETY: `connector` is live and `newmode` is non-null (checked above).
    unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
    1
}

// upstream: drm_edid.c drm_err() (connector-scoped message)
fn drm_err_msg(msg: &str) {
    drm_log_at(
        DrmLogLevel::Error,
        "drm_edid",
        file!(),
        line!(),
        &format!("*ERROR* {}", msg),
    );
}

/// Add 3D structure modes defined by HDMI VSDB to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c add_3d_struct_modes()
unsafe fn add_3d_struct_modes(connector: *mut DrmConnector, structure: u16, vic_index: i32) -> i32 {
    let mut modes = 0;

    if structure & (1 << 0) != 0 {
        // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
        let newmode = unsafe { drm_display_mode_from_vic_index(connector, vic_index) };
        if !newmode.is_null() {
            // SAFETY: `newmode` is non-null and live (checked above); `connector` is valid per this
            // function's contract.
            unsafe {
                (*newmode).flags |= DRM_MODE_FLAG_3D_FRAME_PACKING;
                crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode);
            }
            modes += 1;
        }
    }
    if structure & (1 << 6) != 0 {
        // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
        let newmode = unsafe { drm_display_mode_from_vic_index(connector, vic_index) };
        if !newmode.is_null() {
            // SAFETY: `newmode` is non-null and live (checked above); `connector` is valid per this
            // function's contract.
            unsafe {
                (*newmode).flags |= DRM_MODE_FLAG_3D_TOP_AND_BOTTOM;
                crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode);
            }
            modes += 1;
        }
    }
    if structure & (1 << 8) != 0 {
        // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
        let newmode = unsafe { drm_display_mode_from_vic_index(connector, vic_index) };
        if !newmode.is_null() {
            // SAFETY: `newmode` is non-null and live (checked above); `connector` is valid per this
            // function's contract.
            unsafe {
                (*newmode).flags |= DRM_MODE_FLAG_3D_SIDE_BY_SIDE_HALF;
                crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode);
            }
            modes += 1;
        }
    }

    modes
}

/// Check whether latency fields are present in an HDMI VSDB block.
///
/// # Safety
///
/// `db` must point to a CTA data block whose payload is at least 8 bytes, so
/// `db[8]` is readable.
// upstream: drm_edid.c hdmi_vsdb_latency_present()
unsafe fn hdmi_vsdb_latency_present(db: *const u8) -> bool {
    // SAFETY: `db[8]` is readable per the function's safety contract.
    unsafe { *db.add(8) & (1 << 7) != 0 }
}

/// Check whether interlaced latency fields are present in an HDMI VSDB block.
///
/// # Safety
///
/// `db` must point to a CTA data block whose payload is at least 8 bytes, so
/// `db[8]` is readable.
// upstream: drm_edid.c hdmi_vsdb_i_latency_present()
unsafe fn hdmi_vsdb_i_latency_present(db: *const u8) -> bool {
    // SAFETY: `db[8]` is readable per the function's safety contract.
    unsafe { hdmi_vsdb_latency_present(db) && *db.add(8) & (1 << 6) != 0 }
}

/// Calculate the total latency field length in an HDMI VSDB block.
///
/// # Safety
///
/// `db` must point to a CTA data block whose payload is at least 8 bytes, so
/// `db[8]` is readable.
// upstream: drm_edid.c hdmi_vsdb_latency_length()
unsafe fn hdmi_vsdb_latency_length(db: *const u8) -> i32 {
    // SAFETY: `db[8]` is readable per the function's safety contract.
    if unsafe { hdmi_vsdb_i_latency_present(db) } {
        4
    // SAFETY: `db[8]` is readable per the function's safety contract.
    } else if unsafe { hdmi_vsdb_latency_present(db) } {
        2
    } else {
        0
    }
}

/// Parses the HDMI VSDB looking for modes to add to @connector. This function
/// also adds the stereo 3d modes when applicable.
///
/// `db` is the start of the CEA vendor specific block; `len` is the length of
/// the CEA block payload, i.e. one can access up to `db[len]`.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a
/// valid CTA data block of at least `len as usize + 1` readable bytes.
// upstream: drm_edid.c do_hdmi_vsdb_modes()
unsafe fn do_hdmi_vsdb_modes(connector: *mut DrmConnector, db: *const u8, len: u8) -> i32 {
    let len = len as i32;
    let mut modes = 0;
    let mut offset: i32 = 0;
    let mut multi_present = 0;
    let hdmi_3d_len: u8;
    // SAFETY: `db` is valid for `len + 1` readable bytes per this function's contract; every call
    // site of `d` keeps the index within `len` (see the length checks above it).
    let d = |i: i32| unsafe { *db.add(i as usize) as i32 };

    'out: {
        if len < 8 {
            break 'out;
        }

        // no HDMI_Video_Present
        if d(8) & (1 << 5) == 0 {
            break 'out;
        }

        // SAFETY: `db` is a valid CTA data block per this function's contract, and `len >= 8` was
        // checked above.
        offset += unsafe { hdmi_vsdb_latency_length(db) };

        // the declared length is not long enough for the 2 first bytes of
        // additional video format capabilities
        if len < 8 + offset + 2 {
            break 'out;
        }

        // 3D_Present
        offset += 1;
        if d(8 + offset) & (1 << 7) != 0 {
            // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
            modes += unsafe { add_hdmi_mandatory_stereo_modes(connector) };

            // 3D_Multi_present
            multi_present = (d(8 + offset) & 0x60) >> 5;
        }

        offset += 1;
        let vic_len = d(8 + offset) >> 5;
        hdmi_3d_len = (d(8 + offset) & 0x1f) as u8;

        let mut i = 0;
        while i < vic_len && len >= 9 + offset + i {
            let vic = d(9 + offset + i) as u8;
            // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
            modes += unsafe { add_hdmi_mode(connector, vic) };
            i += 1;
        }
        offset += 1 + vic_len;

        let multi_len: i32 = if multi_present == 1 {
            2
        } else if multi_present == 2 {
            4
        } else {
            0
        };

        if len < 8 + offset + hdmi_3d_len as i32 - 1 {
            break 'out;
        }

        if (hdmi_3d_len as i32) < multi_len {
            break 'out;
        }

        if multi_present == 1 || multi_present == 2 {
            // 3D_Structure_ALL
            let structure_all = ((d(8 + offset) << 8) | d(9 + offset)) as u16;

            // check if 3D_MASK is present
            let mask: u16 = if multi_present == 2 {
                ((d(10 + offset) << 8) | d(11 + offset)) as u16
            } else {
                0xffff
            };

            for i in 0..16 {
                if mask & (1 << i) != 0 {
                    // SAFETY: `connector` is a valid DrmConnector per this function's safety
                    // contract.
                    modes += unsafe { add_3d_struct_modes(connector, structure_all, i) };
                }
            }
        }

        offset += multi_len;

        let mut i: i32 = 0;
        while i < hdmi_3d_len as i32 - multi_len {
            let mut newflag: u32 = 0;

            let detail_present = (d(8 + offset + i) & 0x0f) > 7;

            if detail_present && (i + 1 == hdmi_3d_len as i32 - multi_len) {
                break;
            }

            // 2D_VIC_order_X
            let vic_index = d(8 + offset + i) >> 4;

            // 3D_Structure_X
            match d(8 + offset + i) & 0x0f {
                0 => newflag = DRM_MODE_FLAG_3D_FRAME_PACKING,
                6 => newflag = DRM_MODE_FLAG_3D_TOP_AND_BOTTOM,
                8
                    // 3D_Detail_X
                    if (d(9 + offset + i) >> 4) == 1 => {
                        newflag = DRM_MODE_FLAG_3D_SIDE_BY_SIDE_HALF;
                    }
                _ => {}
            }

            if newflag != 0 {
                // SAFETY: `connector` is a valid DrmConnector per the function's safety contract.
                let newmode = unsafe { drm_display_mode_from_vic_index(connector, vic_index) };

                if !newmode.is_null() {
                    // SAFETY: `newmode` is non-null (checked above) and live; `connector` is valid
                    // per the function's contract.
                    unsafe {
                        (*newmode).flags |= newflag;
                        crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode);
                    }
                    modes += 1;
                }
            }

            if detail_present {
                i += 1;
            }
            i += 1;
        }
    }

    modes
}

// upstream: include/linux/hdmi.h
/// 24-bit HDMI Licensing IEEE organizationally unique identifier.
pub const HDMI_IEEE_OUI: i32 = 0x000c03;
/// 24-bit HDMI Forum IEEE organizationally unique identifier.
pub const HDMI_FORUM_IEEE_OUI: i32 = 0xc45dd8;

/// Get the revision byte of a CEA extension block.
///
/// # Safety
///
/// `cea` must point to at least 2 readable bytes of a CEA extension block.
// upstream: drm_edid.c cea_revision(): FIXME is this correct for the DispID variant?
#[inline]
unsafe fn cea_revision(cea: *const u8) -> u8 {
    // SAFETY: `cea` is valid for at least 2 readable bytes per this function's contract.
    unsafe { *cea.add(1) }
}

// upstream: drm_edid.c struct cea_db_iter (the CTA Data Block iterator state).
#[repr(C)]
/// Iterator state over CTA data blocks in EDID and DisplayID blocks.
pub struct CeaDbIter {
    /// EDID block iterator supplying CEA extension blocks.
    pub edid_iter: DrmEdidIter,
    /// DisplayID block iterator supplying CTA data blocks.
    pub displayid_iter: DisplayidIter,
    /// Current Data Block Collection.
    pub collection: *const u8,
    /// Current Data Block index in current collection.
    pub index: i32,
    /// End index in current collection.
    pub end: i32,
}

/// Read the block tag from a CTA data block header.
///
/// # Safety
///
/// `db` must point to at least 1 readable byte.
// upstream: drm_edid.c cea_db_tag()
#[inline]
unsafe fn cea_db_tag(db: *const u8) -> i32 {
    // SAFETY: `db` is valid for at least 1 readable byte per this function's contract.
    unsafe { (*db >> 5) as i32 }
}

/// Read the payload length from a CTA data block header.
///
/// # Safety
///
/// `db` must point to at least 1 readable byte.
// upstream: drm_edid.c cea_db_payload_len()
#[inline]
unsafe fn cea_db_payload_len(db: *const u8) -> i32 {
    // SAFETY: `db` is valid for at least 1 readable byte per this function's contract.
    unsafe { (*db & 0x1f) as i32 }
}

/// Get a pointer to the payload of a CTA data block.
///
/// # Safety
///
/// `db` must point to at least 1 readable byte.
// upstream: drm_edid.c cea_db_data()
#[inline]
unsafe fn cea_db_data(db: *const u8) -> *const u8 {
    // SAFETY: `db` is valid for at least 1 readable byte per this function's contract, so
    // `db.add(1)` is at most one past the readable region.
    unsafe { db.add(1) }
}

/// Check whether a CTA data block matches an extended tag code.
///
/// # Safety
///
/// `db` must point to at least 2 readable bytes.
// upstream: drm_edid.c cea_db_is_extended_tag()
unsafe fn cea_db_is_extended_tag(db: *const u8, tag: u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 2 readable bytes per this function's
    // contract.
    unsafe {
        cea_db_tag(db) == CTA_DB_EXTENDED_TAG as i32
            && cea_db_payload_len(db) >= 1
            && *cea_db_data(db) == tag
    }
}

/// Check whether a CTA data block is a vendor-specific block with the given IEEE OUI.
///
/// # Safety
///
/// `db` must point to at least 4 readable bytes.
// upstream: drm_edid.c cea_db_is_vendor()
unsafe fn cea_db_is_vendor(db: *const u8, vendor_oui: i32) -> bool {
    // SAFETY: `db` is valid for at least 4 readable bytes per this function's contract.
    let data = unsafe { cea_db_data(db) };

    // SAFETY: `db` is valid for at least 4 readable bytes per this function's contract, and `data`
    // is derived from it; indices 0..=2 are read only after the payload-length check.
    unsafe {
        cea_db_tag(db) == CTA_DB_VENDOR as i32
            && cea_db_payload_len(db) >= 3
            && oui(*data.add(2), *data.add(1), *data.add(0)) == vendor_oui
    }
}

/// Initialize a CTA data block iterator over an EDID.
///
/// # Safety
///
/// `iter` must point to unaliased writable memory for `CeaDbIter`. `drm_edid`
/// must point to a valid `DrmEdid` that outlives the iterator.
// upstream: drm_edid.c cea_db_iter_edid_begin()
unsafe fn cea_db_iter_edid_begin(drm_edid: *const DrmEdid, iter: *mut CeaDbIter) {
    // SAFETY: `iter` is writable memory for one CeaDbIter per this function's contract, and
    // `drm_edid` is a valid DrmEdid that outlives the iterator; `addr_of_mut!` forms field pointers
    // without references.
    unsafe {
        core::ptr::write_bytes(iter, 0, 1);

        drm_edid_iter_begin(drm_edid, core::ptr::addr_of_mut!((*iter).edid_iter));
        crate::drm_displayid_upstream::displayid_iter_edid_begin(
            drm_edid as *const c_void,
            core::ptr::addr_of_mut!((*iter).displayid_iter),
        );
    }
}

/// Get the current block pointer for a CTA iterator.
///
/// # Safety
///
/// `iter` must point to an initialized `CeaDbIter`.
// upstream: drm_edid.c __cea_db_iter_current_block()
unsafe fn __cea_db_iter_current_block(iter: *const CeaDbIter) -> *const u8 {
    // SAFETY: `iter` is an initialized CeaDbIter per this function's contract.
    if unsafe { (*iter).collection.is_null() } {
        return core::ptr::null();
    }

    // SAFETY: `iter` is an initialized CeaDbIter per the function's contract. The candidate is
    // formed with `wrapping_add` and only dereferenced after the `index < end` check below.
    let db = unsafe { (*iter).collection.wrapping_add((*iter).index as usize) };

    // SAFETY: `iter` is an initialized CeaDbIter per this function's contract, and `db` is the non-
    // null current block from above.
    if unsafe {
        (*iter).index < (*iter).end && (*iter).index + 1 + cea_db_payload_len(db) <= (*iter).end
    } {
        return db;
    }

    core::ptr::null()
}

/// Calculate the total size of CTA data blocks in a CEA extension block.
///
/// # Safety
///
/// `cta` must point to at least 3 readable bytes of a CEA extension block.
// References:
// - CTA-861-H section 7.3.3 CTA Extension Version 3
// upstream: drm_edid.c cea_db_collection_size()
unsafe fn cea_db_collection_size(cta: *const u8) -> i32 {
    // SAFETY: `cta` is valid for at least 3 readable bytes per this function's contract.
    let d = unsafe { *cta.add(2) };

    if !(4..=127).contains(&d) {
        return 0;
    }

    d as i32 - 4
}

/// Advance CTA data block iterator over EDID CEA extensions.
///
/// # Safety
///
/// `iter` must point to a valid initialized `CeaDbIter` whose underlying EDID
/// blocks remain allocated and unaliased.
// upstream: drm_edid.c __cea_db_iter_edid_next()
unsafe fn __cea_db_iter_edid_next(iter: *mut CeaDbIter) -> *const u8 {
    loop {
        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
        let ext = unsafe { __drm_edid_iter_next(core::ptr::addr_of_mut!((*iter).edid_iter)) };
        if ext.is_null() {
            return core::ptr::null();
        }

        // Only support CTA Extension revision 3+.
        // SAFETY: `ext` is non-null (checked above) and points to a live EDID extension block from
        // the iterator.
        if unsafe { *ext != CEA_EXT || cea_revision(ext) < 3 } {
            continue;
        }

        // SAFETY: `ext` is a live CEA extension block (see above).
        let size = unsafe { cea_db_collection_size(ext) };
        if size == 0 {
            continue;
        }

        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
        unsafe {
            (*iter).index = 4;
            (*iter).end = (*iter).index + size;
        }

        return ext;
    }
}

/// Advance CTA data block iterator over DisplayID CTA blocks.
///
/// # Safety
///
/// `iter` must point to a valid initialized `CeaDbIter` whose underlying
/// DisplayID memory remains allocated and valid.
// References:
// - DisplayID v1.3 Appendix C: CEA Data Block within a DisplayID Data Block
// - DisplayID v2.0 section 4.10 CTA DisplayID Data Block
// upstream: drm_edid.c __cea_db_iter_displayid_next()
unsafe fn __cea_db_iter_displayid_next(iter: *mut CeaDbIter) -> *const u8 {
    loop {
        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract; the
        // displayid iterator field pointer is formed with addr_of_mut!.
        let block = unsafe {
            crate::drm_displayid_upstream::__displayid_iter_next(core::ptr::addr_of_mut!(
                (*iter).displayid_iter
            ))
        };
        if block.is_null() {
            return core::ptr::null();
        }
        // SAFETY: `block` is non-null (checked above) and points to a live DisplayID block from the
        // iterator.
        if unsafe { (*block).tag != DATA_BLOCK_CTA } {
            continue;
        }

        // The displayid iterator has already verified the block bounds.
        // SAFETY: `iter` is a valid initialized CeaDbIter, and `block` is non-null and live
        // (checked above).
        unsafe {
            (*iter).index = core::mem::size_of::<DisplayidBlock>() as i32;
            (*iter).end = (*iter).index + (*block).num_bytes as i32;
        }

        return block as *const u8;
    }
}

/// Advance the CTA data block iterator to the next block.
///
/// # Safety
///
/// `iter` must point to a valid initialized `CeaDbIter`.
// upstream: drm_edid.c __cea_db_iter_next()
unsafe fn __cea_db_iter_next(iter: *mut CeaDbIter) -> *const u8 {
    // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
    if !unsafe { (*iter).collection.is_null() } {
        // Current collection should always be valid.
        // SAFETY: `iter` is valid per this function's contract; its collection was checked non-null
        // above.
        let db = unsafe { __cea_db_iter_current_block(iter) };
        if db.is_null() {
            edid_warn!("WARN_ON(!db)");
            // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
            unsafe { (*iter).collection = core::ptr::null() };
            return core::ptr::null();
        }

        // Next block in CTA Data Block Collection.
        // SAFETY: `iter` is valid and `db` is the non-null current block (checked above), so its
        // header is readable.
        unsafe { (*iter).index += 1 + cea_db_payload_len(db) };

        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
        let db = unsafe { __cea_db_iter_current_block(iter) };
        if !db.is_null() {
            return db;
        }
    }

    loop {
        // Find the next CTA Data Block Collection. First iterate all the EDID
        // CTA Extensions, then all the DisplayID CTA blocks.
        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract, which the
        // callee also requires.
        unsafe { (*iter).collection = __cea_db_iter_edid_next(iter) };
        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
        if unsafe { (*iter).collection.is_null() } {
            // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract, which
            // the callee also requires.
            unsafe { (*iter).collection = __cea_db_iter_displayid_next(iter) };
        }

        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
        if unsafe { (*iter).collection.is_null() } {
            return core::ptr::null();
        }

        // SAFETY: `iter` is a valid initialized CeaDbIter per this function's contract.
        let db = unsafe { __cea_db_iter_current_block(iter) };
        if !db.is_null() {
            return db;
        }
    }
}

/// Finalize and clear a CTA data block iterator.
///
/// # Safety
///
/// `iter` must point to valid writable `CeaDbIter` memory.
// upstream: drm_edid.c cea_db_iter_end()
unsafe fn cea_db_iter_end(iter: *mut CeaDbIter) {
    // SAFETY: `iter` is valid writable CeaDbIter memory per this function's contract; its iterators
    // are finalized before the memory is cleared.
    unsafe {
        crate::drm_displayid_upstream::displayid_iter_end(core::ptr::addr_of_mut!(
            (*iter).displayid_iter
        ));
        drm_edid_iter_end(core::ptr::addr_of_mut!((*iter).edid_iter));

        core::ptr::write_bytes(iter, 0, 1);
    }
}

/// Check whether a CTA data block is an HDMI 1.4 Vendor-Specific Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 4 readable bytes.
// upstream: drm_edid.c cea_db_is_hdmi_vsdb()
unsafe fn cea_db_is_hdmi_vsdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 4 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_vendor(db, HDMI_IEEE_OUI) && cea_db_payload_len(db) >= 5 }
}

/// Check whether a CTA data block is an HDMI Forum VSDB.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 4 readable bytes.
// upstream: drm_edid.c cea_db_is_hdmi_forum_vsdb()
unsafe fn cea_db_is_hdmi_forum_vsdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 4 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_vendor(db, HDMI_FORUM_IEEE_OUI) && cea_db_payload_len(db) >= 7 }
}

/// Check whether a CTA data block is an HDMI Forum EEODB.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 4 readable bytes.
// upstream: drm_edid.c cea_db_is_hdmi_forum_eeodb()
unsafe fn cea_db_is_hdmi_forum_eeodb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 4 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_extended_tag(db, CTA_EXT_DB_HF_EEODB) && cea_db_payload_len(db) >= 2 }
}

/// Check whether a CTA data block is a Microsoft Vendor-Specific Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 4 readable bytes.
// upstream: drm_edid.c cea_db_is_microsoft_vsdb()
unsafe fn cea_db_is_microsoft_vsdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 4 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_vendor(db, MICROSOFT_IEEE_OUI) && cea_db_payload_len(db) == 21 }
}

/// Check whether a CTA data block is an AMD Vendor-Specific Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 4 readable bytes.
// upstream: drm_edid.c cea_db_is_amd_vsdb()
unsafe fn cea_db_is_amd_vsdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 4 readable bytes per this function's
    // contract.
    unsafe {
        cea_db_is_vendor(db, AMD_IEEE_OUI)
            && cea_db_payload_len(db) >= AMD_VSDB_V3_PAYLOAD_MIN_LEN as i32
            && cea_db_payload_len(db) <= AMD_VSDB_V3_PAYLOAD_MAX_LEN as i32
    }
}

/// Check whether a CTA data block is a Video Capability Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 2 readable bytes.
// upstream: drm_edid.c cea_db_is_vcdb()
unsafe fn cea_db_is_vcdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 2 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_extended_tag(db, CTA_EXT_DB_VIDEO_CAP) && cea_db_payload_len(db) == 2 }
}

/// Check whether a CTA data block is an HDMI Forum SCDB.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 2 readable bytes.
// upstream: drm_edid.c cea_db_is_hdmi_forum_scdb()
unsafe fn cea_db_is_hdmi_forum_scdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 2 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_extended_tag(db, CTA_EXT_DB_HF_SCDB) && cea_db_payload_len(db) >= 7 }
}

/// Check whether a CTA data block is a YCBCR 4:2:0 Capability Map Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 2 readable bytes.
// upstream: drm_edid.c cea_db_is_y420cmdb()
unsafe fn cea_db_is_y420cmdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 2 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_extended_tag(db, CTA_EXT_DB_420_VIDEO_CAP_MAP) }
}

/// Check whether a CTA data block is a YCBCR 4:2:0 Video Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 2 readable bytes.
// upstream: drm_edid.c cea_db_is_y420vdb()
unsafe fn cea_db_is_y420vdb(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 2 readable bytes per this function's
    // contract.
    unsafe { cea_db_is_extended_tag(db, CTA_EXT_DB_420_VIDEO_DATA) }
}

/// Check whether a CTA data block is an HDR Static Metadata Data Block.
///
/// # Safety
///
/// `db` must point to a valid CTA data block of at least 2 readable bytes.
// upstream: drm_edid.c cea_db_is_hdmi_hdr_metadata_block()
unsafe fn cea_db_is_hdmi_hdr_metadata_block(db: *const u8) -> bool {
    // SAFETY: `db` is a valid CTA data block of at least 2 readable bytes per this function's
    // contract.
    unsafe {
        cea_db_is_extended_tag(db, CTA_EXT_DB_HDR_STATIC_METADATA) && cea_db_payload_len(db) >= 3
    }
}

/// Determine the extension block count indicated by an HF-EEODB block.
///
/// # Safety
///
/// `edid` must be non-null, aligned, and point to at least 128 bytes of initialized
/// EDID base block memory plus any extensions indicated in the base block.
// Get the HF-EEODB override extension block count from EDID.
//
// The passed in EDID may be partially read, as long as it has at least two
// blocks (base block and one extension block) if EDID extension count is > 0.
// upstream: drm_edid.c edid_hfeeodb_extension_block_count()
unsafe fn edid_hfeeodb_extension_block_count(edid: *const Edid) -> i32 {
    // No extensions according to base block, no HF-EEODB.
    // SAFETY: `edid` is valid per this function's contract (base block, plus extension blocks if
    // indicated).
    if unsafe { edid_extension_block_count(edid) } == 0 {
        return 0;
    }

    // HF-EEODB is always in the first EDID extension block only.
    // SAFETY: `edid` is valid per this function's contract, and extension block 0 exists because
    // the count above is non-zero.
    let cta = unsafe { edid_extension_block_data(edid, 0) };
    // SAFETY: `cta` is the extension block returned above, which the function's contract requires
    // to be readable.
    if unsafe { edid_block_tag(cta) != CEA_EXT as i32 || cea_revision(cta) < 3 } {
        return 0;
    }

    // Need to have the data block collection, and at least 3 bytes.
    // SAFETY: `cta` is the extension block returned above (see the function contract).
    if unsafe { cea_db_collection_size(cta) } < 3 {
        return 0;
    }

    // Sinks that include the HF-EEODB in their E-EDID shall include one and only
    // one instance of the HF-EEODB in the E-EDID, occupying bytes 4 through 6 of
    // Block 1 of the E-EDID.
    // SAFETY: `cta` is a 128-byte CEA extension block per the function contract, so offset 4 and
    // the EEODB bytes 4..=6 are inside it.
    if !unsafe { cea_db_is_hdmi_forum_eeodb(cta.add(4)) } {
        return 0;
    }

    // SAFETY: as above, offset 6 is inside the 128-byte extension block.
    unsafe { *cta.add(4 + 2) as i32 }
}

/// Parse a Y420CMDB block and update the VIC capability bitmap.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// CTA data block for which `cea_db_is_y420cmdb(db)` holds, so its payload is at
/// least one byte. `y420cmdb_map` must point to writable `u64` storage.
// CTA-861 YCbCr 4:2:0 Capability Map Data Block (CTA Y420CMDB): a bitmap of the
// CTA VDB modes which can also be sent as YCBCR 420.
// upstream: drm_edid.c parse_cta_y420cmdb()
unsafe fn parse_cta_y420cmdb(connector: *mut DrmConnector, db: *const u8, y420cmdb_map: *mut u64) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `db` is a valid CTA data block per this function's safety contract.
    let mut map_len = unsafe { cea_db_payload_len(db) } - 1;
    // SAFETY: `db` is a Y420CMDB block per the function's safety contract, so its payload holds
    // at least the extended tag and `.add(1)` stays inside the block.
    let data = unsafe { cea_db_data(db).add(1) };
    let mut map: u64 = 0;

    if map_len == 0 {
        // All CEA modes support ycbcr420 sampling also.
        map = u64::MAX;
    } else {
        // Clamping max bitmap block size at 8 bytes.
        if map_len > 8 {
            edid_warn!("WARN_ON_ONCE(map_len > 8)");
            map_len = 8;
        }

        for i in 0..map_len as usize {
            // SAFETY: `data` addresses the Y420CMDB map bytes; `i < map_len` by the loop range (see
            // the note above).
            map |= (unsafe { *data.add(i) } as u64) << (8 * i);
        }
    }

    if map != 0 {
        info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR420);
    }

    // SAFETY: `y420cmdb_map` points to writable u64 storage per this function's safety contract.
    unsafe { *y420cmdb_map = map };
}

// upstream: include/drm/drm_eld.h
/// Byte index in the ELD header holding SAD count and connection type.
pub const DRM_ELD_SAD_COUNT_CONN_TYPE: usize = 5;
/// ELD flag bit advertising audio-info SAD support.
pub const DRM_ELD_SUPPORTS_AI: u8 = 1 << 1;
/// ELD flag bit advertising HDCP support.
pub const DRM_ELD_SUPPORTS_HDCP: u8 = 1 << 0;
/// ELD connection-type field value for HDMI.
pub const DRM_ELD_CONN_TYPE_HDMI: u8 = 0 << 2;
/// ELD connection-type field value for DisplayPort.
pub const DRM_ELD_CONN_TYPE_DP: u8 = 1 << 2;

/// Add modes from CTA/CEA extension blocks to the connector probed modes list.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_cea_modes()
unsafe fn add_cea_modes(connector: *mut DrmConnector, drm_edid: *const DrmEdid) -> i32 {
    // CTA VDB block VICs parsed earlier.
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let mut modes = unsafe { add_cta_vdb_modes(connector) };

    // SAFETY: all fields of CeaDbIter (raw pointers and integers, including DrmEdidIter and
    // DisplayidIter) are valid when all-zero; cea_db_iter_edid_begin initializes it below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `iter` is a live local that
    // outlives the iterator.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by cea_db_iter_edid_begin above.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // SAFETY: `db` is non-null (checked above) and was returned by the iterator, so it is a
        // valid CTA data block.
        if unsafe { cea_db_is_hdmi_vsdb(db) } {
            // SAFETY: `db` is a valid CTA data block from the iterator (non-null, checked above)
            // and `connector` is valid per the contract.
            modes += unsafe { do_hdmi_vsdb_modes(connector, db, cea_db_payload_len(db) as u8) };
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        } else if unsafe { cea_db_is_y420vdb(db) } {
            // SAFETY: `db` is a valid CTA data block from the iterator; `.add(1)` is at most one
            // past the block.
            let vdb420 = unsafe { cea_db_data(db).add(1) };

            // Add 4:2:0(only) modes present in EDID.
            // SAFETY: `db` and `vdb420` come from the valid CTA block above (the Y420VDB tag check
            // requires a payload of at least 1), and `connector` is valid per the contract.
            modes +=
                unsafe { do_y420vdb_modes(connector, vdb420, (cea_db_payload_len(db) - 1) as u8) };
        }
    }
    // SAFETY: `iter` is the live iterator initialized above.
    unsafe { cea_db_iter_end(&mut iter) };

    modes
}

/// Fix up pixel clocks for detailed timings that match standard CEA modes.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `mode` must point to a
/// valid, writable `DrmDisplayMode`.
// upstream: drm_edid.c fixup_detailed_cea_mode_clock()
unsafe fn fixup_detailed_cea_mode_clock(connector: *mut DrmConnector, mode: *mut DrmDisplayMode) {
    // Allow 5kHz clock difference either way to account for the 10kHz clock
    // resolution limit of detailed timings.
    // SAFETY: `mode` is a valid, writable DrmDisplayMode per this function's safety contract.
    let mut vic = unsafe { drm_match_cea_mode_clock_tolerance(mode, 5) };
    let ty: &str;
    let clock1: u32;
    let clock2: u32;
    if drm_valid_cea_vic(vic) {
        ty = "CEA";
        let m = cea_mode_for_vic(vic).unwrap();
        clock1 = m.clock as u32;
        // SAFETY: `m` is a live local CEA mode.
        clock2 = unsafe { cea_mode_alternate_clock(&m) };
    } else {
        // SAFETY: `mode` is a valid DrmDisplayMode per this function's safety contract.
        vic = unsafe { drm_match_hdmi_mode_clock_tolerance(mode, 5) };
        if drm_valid_hdmi_vic(vic) {
            ty = "HDMI";
            let m = mode_from_tpl(&EDID_4K_MODES[vic as usize]);
            clock1 = m.clock as u32;
            // SAFETY: `m` is a live local mode.
            clock2 = unsafe { hdmi_mode_alternate_clock(&m) };
        } else {
            return;
        }
    }

    // SAFETY: `mode` is a valid DrmDisplayMode per this function's safety contract.
    let mclock = unsafe { (*mode).clock } as u32;
    // Pick whichever is closest.
    let clock = if abs_diff(mclock, clock1) < abs_diff(mclock, clock2) {
        clock1
    } else {
        clock2
    };

    if mclock == clock {
        return;
    }

    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract; the macro
    // reads it only via connector_tag.
    unsafe {
        edid_dbg!(
            "{} detailed mode matches {} VIC {}, adjusting clock {} -> {}",
            connector_tag(connector),
            ty,
            vic,
            mclock,
            clock
        );
    }
    // SAFETY: `mode` is valid and writable per this function's safety contract.
    unsafe { (*mode).clock = clock as i32 };
}

/// Calculate HDR luminance parameters from connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c drm_calculate_luminance_range()
unsafe fn drm_calculate_luminance_range(connector: *mut DrmConnector) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `info` is live (derived from `connector`); `hdmi_type1` is the only member of
    // the `_anon_4` union and is plain data.
    let hdr_metadata = unsafe { &*info.hdr_sink_metadata._anon_4.hdmi_type1 };
    let luminance_range = &mut info.luminance_range;
    const PRE_COMPUTED_VALUES: [u8; 32] = [
        50, 51, 52, 53, 55, 56, 57, 58, 59, 61, 62, 63, 65, 66, 68, 69, 71, 72, 74, 75, 77, 79, 81,
        82, 84, 86, 88, 90, 92, 94, 96, 98,
    ];

    if hdr_metadata.metadata_type & (1 << HDMI_STATIC_METADATA_TYPE1) == 0 {
        return;
    }

    let max_avg = hdr_metadata.max_fall as u32;
    let min_cll = hdr_metadata.min_cll as u32;

    // From the specification (CTA-861-G), the maximum luminance is
    // Luminance = 50*2**(CV/32), where CV is a one-byte value. Writing
    // CV = 32*q + r gives 50*(2**q)*(2**(r/32)), so only r/32 is pre-computed.
    let q = max_avg >> 5;
    let r = max_avg % 32;
    let max = (1u32 << q).wrapping_mul(PRE_COMPUTED_VALUES[r as usize] as u32);

    // min luminance: maxLum * (CV/255)^2 / 100
    let q = (min_cll + 255 / 2) / 255;
    let min = max.wrapping_mul((q * q + 50) / 100);

    luminance_range.min_luminance = min;
    luminance_range.max_luminance = max;
}

// upstream: drm_edid.c eotf_supported()
/// # Safety
/// `edid_ext` must point to an extended-tag CTA data block whose payload length
/// (header byte bits 0..5) is at least 2, so that byte 2 is inside the block.
unsafe fn eotf_supported(edid_ext: *const u8) -> u8 {
    // SAFETY: the caller guarantees byte 2 lies inside this data block.
    unsafe {
        *edid_ext.add(2)
            & ((1 << HDMI_EOTF_TRADITIONAL_GAMMA_SDR)
                | (1 << HDMI_EOTF_TRADITIONAL_GAMMA_HDR)
                | (1 << HDMI_EOTF_SMPTE_ST2084)
                | (1 << HDMI_EOTF_BT_2100_HLG)) as u8
    }
}

// upstream: drm_edid.c hdr_metadata_type()
/// # Safety
/// `edid_ext` must point to an extended-tag CTA data block whose payload length
/// is at least 3, so that byte 3 is inside the block.
unsafe fn hdr_metadata_type(edid_ext: *const u8) -> u8 {
    // SAFETY: the caller guarantees byte 3 lies inside this data block.
    unsafe { *edid_ext.add(3) & (1 << HDMI_STATIC_METADATA_TYPE1) as u8 }
}

/// Parse CTA HDR static metadata and populate connector HDR capabilities.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// CTA HDR metadata block of sufficient payload length.
// upstream: drm_edid.c drm_parse_hdr_metadata_block()
unsafe fn drm_parse_hdr_metadata_block(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `db` is a valid CTA HDR metadata block per this function's safety contract.
    let len = unsafe { cea_db_payload_len(db) };

    // SAFETY: `connector` is valid per this function's contract; `hdmi_type1` is the only
    // member of the `_anon_4` union and is plain data.
    let hdr = unsafe {
        &mut *(*connector)
            .display_info
            .hdr_sink_metadata
            ._anon_4
            .hdmi_type1
    };
    // Unlike Linux, stay inside short blocks: a missing byte reads as "none".
    // SAFETY: `len >= 2` is checked by the `if` here, which is eotf_supported's payload-length
    // contract for `db`.
    hdr.eotf = if len >= 2 {
        unsafe { eotf_supported(db) }
    } else {
        0
    };
    // SAFETY: `len >= 3` is checked by the `if` here, which is hdr_metadata_type's payload-length
    // contract for `db`.
    hdr.metadata_type = if len >= 3 {
        unsafe { hdr_metadata_type(db) }
    } else {
        0
    };

    if len >= 4 {
        // SAFETY: `len >= 4` is checked above, so byte 4 is inside the block `db`.
        hdr.max_cll = unsafe { *db.add(4) as u16 };
    }
    if len >= 5 {
        // SAFETY: `len >= 5` is checked above, so byte 5 is inside the block `db`.
        hdr.max_fall = unsafe { *db.add(5) as u16 };
    }
    if len >= 6 {
        // SAFETY: `len >= 6` is checked above, so byte 6 is inside the block `db`.
        hdr.min_cll = unsafe { *db.add(6) as u16 };

        // Calculate only when all values are available.
        // SAFETY: `connector` is valid per this function's safety contract.
        unsafe { drm_calculate_luminance_range(connector) };
    }
}

/// Parse audio features from an HDMI 1.4 Vendor-Specific Data Block.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// HDMI VSDB block.
// HDMI Vendor-Specific Data Block (HDMI VSDB, H14b-VSDB).
// upstream: drm_edid.c drm_parse_hdmi_vsdb_audio()
unsafe fn drm_parse_hdmi_vsdb_audio(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `db` is a valid HDMI VSDB block per this function's safety contract.
    let len = unsafe { cea_db_payload_len(db) };

    // SAFETY: `len >= 6` is checked above, so byte 6 is inside the block `db`.
    if len >= 6 && unsafe { (*db.add(6) & (1 << 7)) != 0 } {
        // SAFETY: `connector` is valid per this function's safety contract; the eld index is a
        // constant and array-bounds checked.
        unsafe { (*connector).eld[DRM_ELD_SAD_COUNT_CONN_TYPE] |= DRM_ELD_SUPPORTS_AI };
    }

    // SAFETY: `db` is a valid HDMI VSDB block per this function's contract (see the byte-8 note on
    // hdmi_vsdb_latency_present).
    if len >= 10 && unsafe { hdmi_vsdb_latency_present(db) } {
        // SAFETY: `connector` is valid per this function's safety contract; `len >= 10` is checked
        // above, so bytes 9 and 10 are inside the block `db`.
        unsafe {
            (*connector).latency_present[0] = true;
            (*connector).video_latency[0] = *db.add(9) as i32;
            (*connector).audio_latency[0] = *db.add(10) as i32;
        }
    }

    // SAFETY: `db` is a valid HDMI VSDB block per this function's contract (see the byte-8 note on
    // hdmi_vsdb_latency_present).
    if len >= 12 && unsafe { hdmi_vsdb_i_latency_present(db) } {
        // SAFETY: `connector` is valid per this function's safety contract; `len >= 12` is checked
        // above, so bytes 11 and 12 are inside the block `db`.
        unsafe {
            (*connector).latency_present[1] = true;
            (*connector).video_latency[1] = *db.add(11) as i32;
            (*connector).audio_latency[1] = *db.add(12) as i32;
        }
    }

    // SAFETY: `connector` is valid per this function's safety contract; the macro reads its latency
    // fields and calls connector_tag.
    unsafe {
        edid_dbg!(
            "{} HDMI: latency present {} {}, video latency {} {}, audio latency {} {}",
            connector_tag(connector),
            (*connector).latency_present[0] as i32,
            (*connector).latency_present[1] as i32,
            (*connector).video_latency[0],
            (*connector).video_latency[1],
            (*connector).audio_latency[0],
            (*connector).audio_latency[1]
        );
    }
}

/// Callback to match monitor serial/name descriptors against an identity.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `data` must point to a valid
/// `DrmEdidMatchClosure`.
// upstream: drm_edid.c match_identity()
unsafe fn match_identity(timing: *const DetailedTiming, data: *mut c_void) {
    // SAFETY: `data` points to a valid DrmEdidMatchClosure per this function's safety contract.
    let closure = unsafe { &mut *(data as *mut DrmEdidMatchClosure) };
    // SAFETY: `closure.ident` is the valid DrmEdidIdent that drm_edid_match stored in the closure.
    let ident = unsafe { &*closure.ident };
    // SAFETY: `ident.name` is non-null (checked by drm_edid_match) and NUL-terminated per
    // drm_edid_match's safety contract.
    let name = unsafe { core::ffi::CStr::from_ptr(ident.name) }.to_bytes();
    let name_len = name.len();
    // SAFETY: `timing` is a valid DetailedTiming per this function's safety contract; every
    // member of the descriptor data union is plain bytes, so the `str` view is valid.
    let desc: &[u8; 13] = unsafe { &(*(*timing).data.other_data).data.str.str };
    let desc_len = desc.len();

    if name_len > desc_len
        // SAFETY: `timing` is a valid DetailedTiming per this function's safety contract.
        || !(unsafe { is_display_descriptor(timing, EDID_DETAIL_MONITOR_NAME) }
            // SAFETY: `timing` is a valid DetailedTiming per this function's safety contract.
            || unsafe { is_display_descriptor(timing, EDID_DETAIL_MONITOR_STRING) })
    {
        return;
    }

    if &desc[..name_len] != name {
        return;
    }

    for &c in &desc[name_len..] {
        if c == b'\n' {
            break;
        }
        // Allow white space before EDID string terminator.
        if !(c as char).is_ascii_whitespace() && c != 0x0b {
            return;
        }
    }

    closure.matched = true;
}

/// Check if the EDID matches with the given identity.
///
/// Return: True if the given identity matched with EDID, false otherwise.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`. If `ident`
/// is non-null, it must point to a valid `DrmEdidIdent` whose `name`, if
/// non-null, is a NUL-terminated string.
// upstream: drm_edid.c drm_edid_match()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_match(
    drm_edid: *const DrmEdid,
    ident: *const DrmEdidIdent,
) -> bool {
    // SAFETY: `drm_edid` is non-null (checked above) and `ident` is valid per this function's
    // safety contract.
    if drm_edid.is_null() || unsafe { drm_edid_get_panel_id(drm_edid) != (*ident).panel_id } {
        return false;
    }

    // Match with name only if it's not NULL.
    // SAFETY: `ident` is valid per this function's safety contract.
    if !unsafe { (*ident).name.is_null() } {
        let mut closure = DrmEdidMatchClosure {
            ident,
            matched: false,
        };

        // SAFETY: `drm_edid` is non-null (checked above) and valid per this function's contract;
        // `closure` is a live local that outlives the call and is passed as the callback's data
        // pointer.
        unsafe {
            drm_for_each_detailed_block(
                drm_edid,
                match_identity,
                &mut closure as *mut _ as *mut c_void,
            );
        }

        return closure.matched;
    }

    true
}

/// Callback to extract the ASCII monitor name string from detailed timing blocks.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `data` must point to at least
/// 13 writable bytes.
// upstream: drm_edid.c monitor_name()
unsafe fn monitor_name(timing: *const DetailedTiming, data: *mut c_void) {
    let res = data as *mut *const u8;

    // SAFETY: `timing` is a valid DetailedTiming per this function's safety contract.
    if !unsafe { is_display_descriptor(timing, EDID_DETAIL_MONITOR_NAME) } {
        return;
    }

    // SAFETY: `res` is writable and `timing` is valid per this function's contract; the
    // descriptor type was checked above, and `addr_of!` forms the pointer without a reference.
    unsafe { *res = core::ptr::addr_of!((*(*timing).data.other_data).data.str.str) as *const u8 };
}

/// Extract the monitor name string from an EDID.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`. `name` must
/// point to at least 13 writable bytes.
// upstream: drm_edid.c get_monitor_name()
unsafe fn get_monitor_name(drm_edid: *const DrmEdid, name: *mut u8) -> i32 {
    let mut edid_name: *const u8 = core::ptr::null();
    let mut mnl = 0;

    if drm_edid.is_null() || name.is_null() {
        return 0;
    }

    // SAFETY: `drm_edid` is non-null (checked at the top of get_monitor_name) and valid per its
    // contract; `edid_name` is a live local passed as the callback's data pointer.
    unsafe {
        drm_for_each_detailed_block(
            drm_edid,
            monitor_name,
            core::ptr::addr_of_mut!(edid_name) as *mut c_void,
        );
    }
    while !edid_name.is_null() && mnl < 13 {
        // SAFETY: `edid_name` is non-null (while condition) and `mnl < 13`, so the read stays
        // within the 13-byte monitor name.
        if unsafe { *edid_name.add(mnl) == 0x0a } {
            break;
        }

        // SAFETY: `name` has at least 13 writable bytes per the function contract and `mnl < 13`;
        // `edid_name` is non-null with `mnl` readable bytes.
        unsafe { *name.add(mnl) = *edid_name.add(mnl) };
        mnl += 1;
    }

    mnl as i32
}

/// Fetch the monitor name from the edid.
///
/// `name` receives the monitor name (`bufsize` should be at least 14 chars).
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least 128 bytes of initialized
/// EDID base block memory. `name` must point to at least `bufsize` writable bytes.
// upstream: drm_edid.c drm_edid_get_monitor_name()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_get_monitor_name(
    edid: *const Edid,
    name: *mut c_char,
    bufsize: i32,
) {
    let mut name_length: i32 = 0;

    if bufsize <= 0 {
        return;
    }

    if !edid.is_null() {
        let mut buf = [0u8; 13];
        let drm_edid = DrmEdid {
            // SAFETY: `edid` is non-null (checked above) and valid per the function's contract.
            size: unsafe { edid_size(edid) } as usize,
            edid,
        };

        // SAFETY: `buf` is a live 13-byte local, the size get_monitor_name writes, and `drm_edid`
        // is a live local.
        name_length = core::cmp::min(
            unsafe { get_monitor_name(&drm_edid, buf.as_mut_ptr()) },
            bufsize - 1,
        );
        // SAFETY: `buf` holds at least `name_length` bytes (at most 13), `name` has `bufsize`
        // writable bytes so `name_length <= bufsize - 1`, and `buf` is a local that cannot overlap
        // `name`.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), name.cast::<u8>(), name_length as usize)
        };
    }

    // SAFETY: `name` has `bufsize` writable bytes and `name_length <= bufsize - 1` (see above), so
    // this index is in bounds.
    unsafe { *name.add(name_length as usize) = 0 };
}

/// Zero out ELD buffer in connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` whose `eld_mutex` the caller
/// does not hold; this function takes it.
// upstream: drm_edid.c clear_eld()
unsafe fn clear_eld(connector: *mut DrmConnector) {
    // SAFETY: `connector` is valid per this function's contract, and its eld_mutex is locked around
    // the ELD write.
    unsafe {
        drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!((*connector).eld_mutex));
        core::ptr::write_bytes((*connector).eld.as_mut_ptr(), 0, (*connector).eld.len());
        drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!((*connector).eld_mutex));
    }

    // SAFETY: `connector` is valid per this function's contract (exclusive ownership of its display
    // state).
    unsafe {
        (*connector).latency_present[0] = false;
        (*connector).latency_present[1] = false;
        (*connector).video_latency[0] = 0;
        (*connector).audio_latency[0] = 0;
        (*connector).video_latency[1] = 0;
        (*connector).audio_latency[1] = 0;
    }
}

/// Get 3-byte SAD buffer from struct cea_sad.
///
/// # Safety
///
/// `cta_sad` must point to a valid initialized `CeaSad`. `sad` must point to
/// at least 3 writable bytes.
// upstream: drm_edid.c drm_edid_cta_sad_get()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_cta_sad_get(cta_sad: *const CeaSad, sad: *mut u8) {
    // SAFETY: `cta_sad` is a valid initialized CeaSad and `sad` has 3 writable bytes, per this
    // function's contract.
    unsafe {
        *sad.add(0) = (*cta_sad).format << 3 | (*cta_sad).channels;
        *sad.add(1) = (*cta_sad).freq;
        *sad.add(2) = (*cta_sad).byte2;
    }
}

/// Set struct cea_sad from 3-byte SAD buffer.
///
/// # Safety
///
/// `cta_sad` must point to unaliased writable `CeaSad` memory. `sad` must
/// point to at least 3 readable bytes.
// upstream: drm_edid.c drm_edid_cta_sad_set()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_cta_sad_set(cta_sad: *mut CeaSad, sad: *const u8) {
    // SAFETY: `cta_sad` is unaliased writable CeaSad memory and `sad` has 3 readable bytes, per
    // this function's contract.
    unsafe {
        (*cta_sad).format = (*sad.add(0) & 0x78) >> 3;
        (*cta_sad).channels = *sad.add(0) & 0x07;
        (*cta_sad).freq = *sad.add(1) & 0x7f;
        (*cta_sad).byte2 = *sad.add(2);
    }
}

// upstream: include/drm/drm_eld.h
const DRM_ELD_VER: usize = 0;
const DRM_ELD_VER_CEA861D: u8 = 2 << 3;
const DRM_ELD_CEA_EDID_VER_MNL: usize = 4;
const DRM_ELD_CEA_EDID_VER_SHIFT: u32 = 5;
const DRM_ELD_MNL_MASK: u8 = 0x1f;
const DRM_ELD_SAD_COUNT_SHIFT: u32 = 4;
const DRM_ELD_BASELINE_ELD_LEN: usize = 2;
const DRM_ELD_HEADER_BLOCK_SIZE: i32 = 4;
const DRM_ELD_SPEAKER: usize = 7;
const DRM_ELD_MANUFACTURER_NAME0: usize = 16;
const DRM_ELD_MANUFACTURER_NAME1: usize = 17;
const DRM_ELD_PRODUCT_CODE0: usize = 18;
const DRM_ELD_PRODUCT_CODE1: usize = 19;
const DRM_ELD_MONITOR_NAME_STRING: usize = 20;

// upstream: include/drm/drm_eld.h DRM_ELD_CEA_SAD(mnl, sad)
const fn drm_eld_cea_sad(mnl: usize, sad: usize) -> usize {
    20 + mnl + 3 * sad
}

/// Get monitor name length from ELD baseline header.
///
/// # Safety
///
/// `eld` must point to at least `DRM_ELD_HEADER_BLOCK_SIZE_VALUE` readable bytes.
// upstream: include/drm/drm_eld.h drm_eld_mnl()
#[inline]
unsafe fn drm_eld_mnl(eld: *const u8) -> i32 {
    // SAFETY: `eld` points to the baseline ELD header per this function's contract; the offset is a
    // constant inside it.
    unsafe { (*eld.add(DRM_ELD_CEA_EDID_VER_MNL) & DRM_ELD_MNL_MASK) as i32 }
}

/// Get Short Audio Descriptor count from ELD baseline header.
///
/// # Safety
///
/// `eld` must point to at least `DRM_ELD_HEADER_BLOCK_SIZE_VALUE` readable bytes.
// upstream: include/drm/drm_eld.h drm_eld_sad_count()
#[inline]
unsafe fn drm_eld_sad_count(eld: *const u8) -> i32 {
    // SAFETY: `eld` points to the baseline ELD header per this function's contract; the offset is a
    // constant inside it.
    unsafe { ((*eld.add(DRM_ELD_SAD_COUNT_CONN_TYPE) & 0xf0) >> 4) as i32 }
}

/// Calculate the baseline ELD block size.
///
/// # Safety
///
/// `eld` must point to at least `DRM_ELD_HEADER_BLOCK_SIZE_VALUE` readable bytes.
// upstream: include/drm/drm_eld.h drm_eld_calc_baseline_block_size()
#[inline]
unsafe fn drm_eld_calc_baseline_block_size(eld: *const u8) -> i32 {
    // SAFETY: `eld` points to the baseline ELD header per this function's contract; both callees
    // read header bytes of it.
    unsafe {
        DRM_ELD_MONITOR_NAME_STRING as i32 - DRM_ELD_HEADER_BLOCK_SIZE
            + drm_eld_mnl(eld)
            + drm_eld_sad_count(eld) * 3
    }
}

/// Calculate total ELD buffer size in bytes.
///
/// # Safety
///
/// `eld` must point to at least `DRM_ELD_HEADER_BLOCK_SIZE_VALUE` readable bytes.
// upstream: include/drm/drm_eld.h drm_eld_size()
#[inline]
unsafe fn drm_eld_size(eld: *const u8) -> i32 {
    // SAFETY: `eld` points to the baseline ELD header per this function's contract; the offset is a
    // constant inside it.
    unsafe { DRM_ELD_HEADER_BLOCK_SIZE + *eld.add(DRM_ELD_BASELINE_ELD_LEN) as i32 * 4 }
}

/// Fill the ELD (EDID-Like Data) buffer for passing to the audio driver. The
/// HDCP and Port_ID ELD fields are left for the graphics driver to fill in.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` whose `eld_mutex` the caller
/// does not hold; this function takes it. If `drm_edid` is non-null, it must
/// point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_edid_to_eld()
unsafe fn drm_edid_to_eld(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    // SAFETY: `connector` is a valid DrmConnector per this function's contract.
    let info = unsafe { &(*connector).display_info };
    // SAFETY: `connector` is a valid DrmConnector per this function's contract; `eld` is an inline
    // 128-byte array.
    let eld: *mut u8 = unsafe { (*connector).eld.as_mut_ptr() };
    let mut total_sad_count: i32 = 0;

    if drm_edid.is_null() {
        return;
    }

    // SAFETY: `connector` is valid per this function's contract; `addr_of_mut!` forms the mutex
    // pointer without a reference.
    unsafe { drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!((*connector).eld_mutex)) };

    // SAFETY: `drm_edid` is valid per this function's contract; the offset is a constant inside the
    // 128-byte ELD array.
    let mnl = unsafe { get_monitor_name(drm_edid, eld.add(DRM_ELD_MONITOR_NAME_STRING)) };
    // SAFETY: `connector` is valid per this function's contract. `clear_eld` zeroed the ELD
    // before this update and the monitor name is at most 13 bytes, so a NUL follows it inside
    // the 128-byte array.
    unsafe {
        edid_dbg!(
            "{} ELD monitor {}",
            connector_tag(connector),
            core::ffi::CStr::from_ptr(eld.add(DRM_ELD_MONITOR_NAME_STRING) as *const c_char)
                .to_string_lossy()
        );
    }

    // SAFETY: `eld` is the 128-byte ELD array inside `connector` (valid per this function's
    // contract), and every offset written here is a constant inside it.
    unsafe {
        *eld.add(DRM_ELD_CEA_EDID_VER_MNL) = info.cea_rev << DRM_ELD_CEA_EDID_VER_SHIFT;
        *eld.add(DRM_ELD_CEA_EDID_VER_MNL) |= mnl as u8;

        *eld.add(DRM_ELD_VER) = DRM_ELD_VER_CEA861D;
    }

    // SAFETY: `drm_edid` is non-null (checked above) and valid per this function's contract.
    let edid = unsafe { (*drm_edid).edid };
    // SAFETY: `edid` is valid per this function's contract; the accessors read fixed header bytes
    // of it, and the destination offsets are constants inside the ELD array.
    unsafe {
        *eld.add(DRM_ELD_MANUFACTURER_NAME0) = edid_mfg_id(edid)[0];
        *eld.add(DRM_ELD_MANUFACTURER_NAME1) = edid_mfg_id(edid)[1];
        *eld.add(DRM_ELD_PRODUCT_CODE0) = edid_prod_code(edid)[0];
        *eld.add(DRM_ELD_PRODUCT_CODE1) = edid_prod_code(edid)[1];
    }

    // SAFETY: all fields of CeaDbIter (raw pointers and integers, including DrmEdidIter and
    // DisplayidIter) are valid when all-zero, and cea_db_iter_edid_begin initializes it below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `iter` is a live local that
    // outlives the iterator.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by cea_db_iter_edid_begin above.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        let data = unsafe { cea_db_data(db) };
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        let len = unsafe { cea_db_payload_len(db) };
        let sad_count: i32;

        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        match unsafe { cea_db_tag(db) } {
            t if t == CTA_DB_AUDIO as i32 => {
                // Audio Data Block, contains SADs.
                sad_count = core::cmp::min(len / 3, 15 - total_sad_count);
                if sad_count >= 1 {
                    // SAFETY: `data` holds `len` payload bytes and `sad_count * 3 <= len`; the
                    // destination stays inside the ELD array because `total_sad_count` is capped at
                    // 15 SADs (45 bytes).
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            data,
                            eld.add(drm_eld_cea_sad(mnl as usize, total_sad_count as usize)),
                            (sad_count * 3) as usize,
                        );
                    }
                }
                total_sad_count += sad_count;
            }
            t if t == CTA_DB_SPEAKER as i32 => {
                // Speaker Allocation Data Block.
                if len >= 1 {
                    // SAFETY: `len >= 1` is checked above so `data` is readable; the destination
                    // offset is a constant inside the ELD array.
                    unsafe { *eld.add(DRM_ELD_SPEAKER) = *data };
                }
            }
            t if t == CTA_DB_VENDOR as i32
                // HDMI Vendor-Specific Data Block.
                // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA
                // data block.
                && unsafe { cea_db_is_hdmi_vsdb(db) } =>
            {
                // SAFETY: `connector` is valid per this function's contract, and `db` is an HDMI
                // VSDB block (checked by the guard above).
                unsafe { drm_parse_hdmi_vsdb_audio(connector, db) };
            }
            _ => {}
        }
    }
    // SAFETY: `iter` is the live iterator initialized above.
    unsafe { cea_db_iter_end(&mut iter) };

    // SAFETY: `eld` is the ELD array inside `connector` (valid per this function's contract); the
    // index is a constant.
    unsafe {
        *eld.add(DRM_ELD_SAD_COUNT_CONN_TYPE) |= (total_sad_count << DRM_ELD_SAD_COUNT_SHIFT) as u8
    };

    // SAFETY: `connector` is valid per this function's safety contract.
    if unsafe { (*connector).connector_type == DRM_MODE_CONNECTOR_DISPLAYPORT as i32 }
        // SAFETY: `connector` is valid per this function's safety contract.
        || unsafe { (*connector).connector_type == DRM_MODE_CONNECTOR_EDP as i32 }
    {
        // SAFETY: `eld` is the ELD array inside `connector` (valid per this function's contract);
        // the index is a constant.
        unsafe { *eld.add(DRM_ELD_SAD_COUNT_CONN_TYPE) |= DRM_ELD_CONN_TYPE_DP };
    } else {
        // SAFETY: `eld` is the ELD array inside `connector` (valid per this function's contract);
        // the index is a constant.
        unsafe { *eld.add(DRM_ELD_SAD_COUNT_CONN_TYPE) |= DRM_ELD_CONN_TYPE_HDMI };
    }

    // SAFETY: `eld` is the ELD array whose header was written above; the index is a constant inside
    // it.
    unsafe {
        *eld.add(DRM_ELD_BASELINE_ELD_LEN) = ((drm_eld_calc_baseline_block_size(eld) + 3) / 4) as u8
    };

    // SAFETY: `connector` is valid per this function's contract; `drm_eld_size` reads the baseline
    // length byte of `eld`, which was written above.
    unsafe {
        edid_dbg!(
            "{} ELD size {}, SAD count {}",
            connector_tag(connector),
            drm_eld_size(eld),
            total_sad_count
        );
    }

    // SAFETY: `connector` is valid per this function's contract and its eld_mutex was locked above.
    unsafe { drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!((*connector).eld_mutex)) };
}

/// Extract Short Audio Descriptors from an EDID into an allocated array.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`. `psads` must
/// point to writable `*mut CeaSad` pointer storage. Caller assumes ownership
/// of the allocated array and must free it via `kfree`.
// upstream: drm_edid.c _drm_edid_to_sad()
unsafe fn _drm_edid_to_sad(drm_edid: *const DrmEdid, psads: *mut *mut CeaSad) -> i32 {
    let mut count: i32 = 0;

    // SAFETY: all fields of CeaDbIter (raw pointers and integers, including DrmEdidIter and
    // DisplayidIter) are valid when all-zero, and cea_db_iter_edid_begin initializes it below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `iter` is a live local that
    // outlives the iterator.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by cea_db_iter_edid_begin above.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        if unsafe { cea_db_tag(db) == CTA_DB_AUDIO as i32 } {
            // SAFETY: `db` is a valid CTA data block from the iterator (tag checked above).
            count = unsafe { cea_db_payload_len(db) / 3 }; // SAD is 3B
            let sads = drm_kapi::memory::kzalloc(
                count as usize * core::mem::size_of::<CeaSad>(),
                GFP_KERNEL,
            ) as *mut CeaSad;
            // SAFETY: `psads` is writable `*mut CeaSad` storage per this function's contract.
            unsafe { *psads = sads };
            if sads.is_null() {
                // SAFETY: `iter` is the live iterator initialized above.
                unsafe { cea_db_iter_end(&mut iter) };
                return -ENOMEM;
            }
            for i in 0..count as usize {
                // SAFETY: `sads` was allocated with `count` entries and `i < count`; `count =
                // payload_len / 3`, so the 3-byte read at `i * 3` stays inside the payload of `db`.
                unsafe { drm_edid_cta_sad_set(sads.add(i), cea_db_data(db).add(i * 3)) };
            }
            break;
        }
    }
    // SAFETY: `iter` is the live iterator initialized above.
    unsafe { cea_db_iter_end(&mut iter) };

    edid_dbg!("Found {} Short Audio Descriptors", count);

    count
}

/// Looks for CEA EDID block and extracts SADs (Short Audio Descriptors) from it.
///
/// Note: The returned pointer needs to be freed using kfree().
///
/// Return: The number of found SADs or negative number on error.
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least 128 bytes of initialized
/// EDID base block memory. `sads` must point to writable `*mut CeaSad` pointer
/// storage. Caller assumes ownership of the allocated array and must free it via `kfree`.
// upstream: drm_edid.c drm_edid_to_sad()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_to_sad(edid: *const Edid, sads: *mut *mut CeaSad) -> i32 {
    // SAFETY: DrmEdid is a size and an edid pointer, so all-zero bytes are a valid value; it is set
    // up by drm_edid_legacy_init below.
    let mut drm_edid: DrmEdid = unsafe { zeroed() };

    // SAFETY: `edid` is valid per this function's contract, `drm_edid` is the live local
    // initialized above, and `sads` is writable per the contract.
    unsafe { _drm_edid_to_sad(drm_edid_legacy_init(&mut drm_edid, edid), sads) }
}

/// Extract speaker allocation data from an EDID into an allocated buffer.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`. `sadb` must
/// point to writable `*mut u8` pointer storage. Caller assumes ownership of
/// the allocated buffer and must free it via `kfree`.
// upstream: drm_edid.c _drm_edid_to_speaker_allocation()
unsafe fn _drm_edid_to_speaker_allocation(drm_edid: *const DrmEdid, sadb: *mut *mut u8) -> i32 {
    let mut count: i32 = 0;

    // SAFETY: all fields of CeaDbIter (raw pointers and integers, including DrmEdidIter and
    // DisplayidIter) are valid when all-zero, and cea_db_iter_edid_begin initializes it below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `iter` is a live local that
    // outlives the iterator.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by cea_db_iter_edid_begin above.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        if unsafe { cea_db_tag(db) == CTA_DB_SPEAKER as i32 && cea_db_payload_len(db) == 3 } {
            // SAFETY: `sadb` is writable pointer storage per this function's contract; the callee
            // copies `payload_len` bytes from the valid payload of `db`. The result is null-checked
            // below.
            unsafe {
                *sadb = drm_kapi::memory::kmemdup_array(
                    cea_db_data(db) as *const c_void,
                    cea_db_payload_len(db) as usize,
                    1,
                    GFP_KERNEL,
                ) as *mut u8;
            }
            // SAFETY: `sadb` is writable pointer storage per this function's contract and was just
            // assigned above.
            if unsafe { (*sadb).is_null() } {
                // SAFETY: `iter` is the live iterator initialized above.
                unsafe { cea_db_iter_end(&mut iter) };
                return -ENOMEM;
            }
            // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
            // block.
            count = unsafe { cea_db_payload_len(db) };
            break;
        }
    }
    // SAFETY: `iter` is the live iterator initialized above.
    unsafe { cea_db_iter_end(&mut iter) };

    edid_dbg!("Found {} Speaker Allocation Data Blocks", count);

    count
}

/// Looks for CEA EDID block and extracts the Speaker Allocation Data Block from it.
///
/// Return: The number of found Speaker Allocation Blocks or negative number on
/// error.
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least 128 bytes of initialized
/// EDID base block memory. `sadb` must point to writable `*mut u8` pointer
/// storage. Caller assumes ownership of the allocated buffer and must free it via `kfree`.
// upstream: drm_edid.c drm_edid_to_speaker_allocation()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_to_speaker_allocation(
    edid: *const Edid,
    sadb: *mut *mut u8,
) -> i32 {
    // SAFETY: DrmEdid is a size and an edid pointer, so all-zero bytes are a valid value; it is set
    // up by drm_edid_legacy_init below.
    let mut drm_edid: DrmEdid = unsafe { zeroed() };

    // SAFETY: `edid` is valid per this function's contract, `drm_edid` is the live local
    // initialized above, and `sadb` is writable per the contract.
    unsafe { _drm_edid_to_speaker_allocation(drm_edid_legacy_init(&mut drm_edid, edid), sadb) }
}

/// Compute the HDMI/DP sink audio-video sync delay.
///
/// Return: The HDMI/DP sink's audio-video sync delay in milliseconds or 0 if
/// the sink doesn't support audio or video.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `mode` must point to a
/// valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_av_sync_delay()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_av_sync_delay(
    connector: *mut DrmConnector,
    mode: *const DrmDisplayMode,
) -> i32 {
    // SAFETY: `mode` is a valid DrmDisplayMode per this function's safety contract.
    let mut i = (unsafe { (*mode).flags & DRM_MODE_FLAG_INTERLACE != 0 }) as usize;

    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    if !unsafe { (*connector).latency_present[0] } {
        return 0;
    }
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    if !unsafe { (*connector).latency_present[1] } {
        i = 0;
    }

    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract; `i` is 0 or
    // 1, within the two-entry latency arrays.
    let mut a = unsafe { (*connector).audio_latency[i] };
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract; `i` is 0 or
    // 1, within the two-entry latency arrays.
    let mut v = unsafe { (*connector).video_latency[i] };

    // HDMI/DP sink doesn't support audio or video?
    if a == 255 || v == 255 {
        return 0;
    }

    // Convert raw EDID values to millisecond. Treat unknown latency as 0ms.
    if a != 0 {
        a = core::cmp::min(2 * (a - 1), 500);
    }
    if v != 0 {
        v = core::cmp::min(2 * (v - 1), 500);
    }

    core::cmp::max(v - a, 0)
}

/// Check whether an EDID indicates an HDMI sink.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`.
// upstream: drm_edid.c _drm_detect_hdmi_monitor()
unsafe fn _drm_detect_hdmi_monitor(drm_edid: *const DrmEdid) -> bool {
    let mut hdmi = false;

    // Because HDMI identifier is in Vendor Specific Block, search it from all
    // data blocks of CEA extension.
    // SAFETY: all fields of CeaDbIter (raw pointers and integers, including DrmEdidIter and
    // DisplayidIter) are valid when all-zero, and cea_db_iter_edid_begin initializes it below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `iter` is a live local that
    // outlives the iterator.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by cea_db_iter_edid_begin above.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        if unsafe { cea_db_is_hdmi_vsdb(db) } {
            hdmi = true;
            break;
        }
    }
    // SAFETY: `iter` is the live iterator initialized above.
    unsafe { cea_db_iter_end(&mut iter) };

    hdmi
}

/// Parse the CEA extension according to CEA-861-B.
///
/// Return: True if the monitor is HDMI, false if not or unknown.
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least 128 bytes of initialized
/// EDID base block memory.
// upstream: drm_edid.c drm_detect_hdmi_monitor()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_detect_hdmi_monitor(edid: *const Edid) -> bool {
    // SAFETY: DrmEdid is a size and an edid pointer, so all-zero bytes are a valid value;
    // drm_edid_legacy_init sets it up below.
    let mut drm_edid: DrmEdid = unsafe { zeroed() };

    // SAFETY: `drm_edid` is the live local initialized above, and `edid` is valid per this
    // function's contract.
    unsafe { _drm_detect_hdmi_monitor(drm_edid_legacy_init(&mut drm_edid, edid)) }
}

/// Check whether an EDID indicates monitor audio support.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`.
// upstream: drm_edid.c _drm_detect_monitor_audio()
unsafe fn _drm_detect_monitor_audio(drm_edid: *const DrmEdid) -> bool {
    let mut has_audio = false;

    // SAFETY: DrmEdidIter is a raw pointer and an index, so all-zero bytes are valid;
    // drm_edid_iter_begin initializes it below.
    let mut edid_iter: DrmEdidIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `edid_iter` is a live local
    // that outlives the iterator.
    unsafe { drm_edid_iter_begin(drm_edid, &mut edid_iter) };
    loop {
        // SAFETY: `edid_iter` was initialized by drm_edid_iter_begin above.
        let edid_ext = unsafe { __drm_edid_iter_next(&mut edid_iter) };
        if edid_ext.is_null() {
            break;
        }
        // SAFETY: `edid_ext` is non-null (checked above) and points to a live EDID extension block
        // from the iterator.
        if unsafe { *edid_ext == CEA_EXT } {
            // SAFETY: an EDID extension block is 128 bytes, so byte 3 is inside it.
            has_audio = unsafe { *edid_ext.add(3) & EDID_BASIC_AUDIO != 0 };
            if has_audio {
                break;
            }
        }
    }
    // SAFETY: `edid_iter` is the live iterator initialized above.
    unsafe { drm_edid_iter_end(&mut edid_iter) };

    if has_audio {
        edid_dbg!("Monitor has basic audio support");
        return has_audio;
    }

    // SAFETY: all fields of CeaDbIter (raw pointers and integers, including DrmEdidIter and
    // DisplayidIter) are valid when all-zero, and cea_db_iter_edid_begin initializes it below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `drm_edid` is valid per this function's contract, and `iter` is a live local that
    // outlives the iterator.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by cea_db_iter_edid_begin above.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // SAFETY: `db` is non-null and was returned by the iterator, so it is a valid CTA data
        // block.
        if unsafe { cea_db_tag(db) == CTA_DB_AUDIO as i32 } {
            // SAFETY: `db` is a valid CTA data block from the iterator (tag checked above).
            let data = unsafe { cea_db_data(db) };
            let mut i = 0;
            // SAFETY: `db` is a valid CTA data block from the iterator (tag checked above).
            while i < unsafe { cea_db_payload_len(db) } {
                // SAFETY: `data` is the payload of `db`, and `i < payload_len` by the loop
                // condition, so the read is inside the block.
                unsafe {
                    edid_dbg!("CEA audio format {}", (*data.add(i as usize) >> 3) & 0xf);
                }
                i += 3;
            }
            has_audio = true;
            break;
        }
    }
    // SAFETY: `iter` is the live iterator initialized above.
    unsafe { cea_db_iter_end(&mut iter) };

    has_audio
}

/// Monitor should have CEA extension block. If monitor has 'basic audio', but
/// no CEA audio blocks, it's 'basic audio' only. If there is any audio extension
/// block and supported audio format, assume at least 'basic audio' support, even
/// if 'basic audio' is not defined in EDID.
///
/// Return: True if the monitor supports audio, false otherwise.
///
/// # Safety
///
/// If `edid` is non-null, it must point to at least 128 bytes of initialized
/// EDID base block memory.
// upstream: drm_edid.c drm_detect_monitor_audio()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_detect_monitor_audio(edid: *const Edid) -> bool {
    // SAFETY: DrmEdid is a size and an edid pointer, so all-zero bytes are a valid value;
    // drm_edid_legacy_init sets it up below.
    let mut drm_edid: DrmEdid = unsafe { zeroed() };

    // SAFETY: `edid` is valid per this function's contract, and `drm_edid` is the live local
    // initialized above.
    unsafe { _drm_detect_monitor_audio(drm_edid_legacy_init(&mut drm_edid, edid)) }
}

/// Determine the default RGB quantization range for the mode, as specified in
/// CEA-861.
///
/// Return: The default RGB quantization range for the mode
///
/// # Safety
///
/// `mode` must be non-null, aligned, and point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_default_rgb_quant_range()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_default_rgb_quant_range(
    mode: *const DrmDisplayMode,
) -> HdmiQuantizationRange {
    // All CEA modes other than VIC 1 use limited quantization range.
    // SAFETY: `mode` is a valid DrmDisplayMode per this function's safety contract.
    if unsafe { drm_match_cea_mode(mode) } > 1 {
        HDMI_QUANTIZATION_RANGE_LIMITED
    } else {
        HDMI_QUANTIZATION_RANGE_FULL
    }
}

// upstream: include/linux/bitmap.h bitmap_set() for the single-bit case
#[inline]
fn bitmap_set(map: &mut [u64], bit: usize) {
    map[bit / 64] |= 1u64 << (bit % 64);
}

/// Parse a CTA Video Data Block and record CEA VICs into connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// CTA Video Data Block of sufficient payload length.
// upstream: drm_edid.c parse_cta_vdb(): CTA-861 Video Data Block (CTA VDB)
unsafe fn parse_cta_vdb(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `db` is a valid CTA Video Data Block per this function's safety contract.
    let len = unsafe { cea_db_payload_len(db) };
    // SAFETY: `db` is a valid CTA Video Data Block per this function's safety contract.
    let svds = unsafe { cea_db_data(db) };

    if len == 0 {
        return;
    }

    // Gracefully handle multiple VDBs, however unlikely that is.
    // SAFETY: `info.vics` is null or a previous krealloc result owned by this connector, and the
    // new size covers the old entries plus `len` more.
    let vics = unsafe {
        drm_kapi::memory::krealloc(
            info.vics as *mut c_void,
            info.vics_len as usize + len as usize,
            GFP_KERNEL,
        ) as *mut u8
    };
    if vics.is_null() {
        return;
    }

    let first_vic_index = info.vics_len as usize;
    info.vics_len += len;
    info.vics = vics;

    for i in 0..len as usize {
        // SAFETY: `svds` points at the `len` payload bytes of `db` per this function's contract,
        // and `i < len` by the loop range.
        let mut vic = svd_to_vic(unsafe { *svds.add(i) });

        if !drm_valid_cea_vic(vic) {
            vic = 0;
        }

        // SAFETY: `info.vics` was reallocated above to `vics_len` (old + len) entries, and
        // `first_vic_index + i` is below that.
        unsafe { *info.vics.add(first_vic_index + i) = vic };
    }
}

/// Update YCBCR 4:2:0 capability map modes in connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// Update y420_cmdb_modes based on previously parsed CTA VDB and Y420CMDB.
//
// Translate the y420cmdb_map based on VIC indexes to y420_cmdb_modes indexed
// using the VICs themselves.
// upstream: drm_edid.c update_cta_y420cmdb()
unsafe fn update_cta_y420cmdb(connector: *mut DrmConnector, y420cmdb_map: u64) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    let len = core::cmp::min(info.vics_len, 64) as usize;

    for i in 0..len {
        // SAFETY: `i < min(vics_len, 64)` and `info.vics` holds `vics_len` entries (see
        // parse_cta_vdb).
        let vic = unsafe { *info.vics.add(i) };

        if vic != 0 && y420cmdb_map & (1u64 << i) != 0 {
            bitmap_set(&mut info.hdmi.y420_cmdb_modes, vic as usize);
        }
    }
}

/// Check whether connector display info contains a specific CEA VIC.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c cta_vdb_has_vic()
unsafe fn cta_vdb_has_vic(connector: *const DrmConnector, vic: u8) -> bool {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &(*connector).display_info };

    if vic == 0 || info.vics.is_null() {
        return false;
    }

    for i in 0..info.vics_len as usize {
        // SAFETY: `info.vics` is non-null (checked above) and `i < vics_len`.
        if unsafe { *info.vics.add(i) == vic } {
            return true;
        }
    }

    false
}

/// Parse a YCBCR 4:2:0 Video Data Block into connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// CTA Y420VDB block of sufficient payload length.
// CTA-861-H YCbCr 4:2:0 Video Data Block (CTA Y420VDB)
// upstream: drm_edid.c parse_cta_y420vdb()
unsafe fn parse_cta_y420vdb(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `db` is a valid CTA Y420VDB block per this function's contract; `.add(1)` is at most
    // one past the block.
    let svds = unsafe { cea_db_data(db).add(1) };

    // SAFETY: `db` is a valid CTA Y420VDB block per this function's safety contract.
    for i in 0..(unsafe { cea_db_payload_len(db) } - 1).max(0) as usize {
        // SAFETY: `svds` points at payload byte 1 of `db`, and `i < payload_len - 1` keeps
        // `svds.add(i)` inside the block.
        let vic = svd_to_vic(unsafe { *svds.add(i) });

        if !drm_valid_cea_vic(vic) {
            continue;
        }

        bitmap_set(&mut info.hdmi.y420_vdb_modes, vic as usize);
        info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR420);
    }
}

/// Parse a Video Capability Data Block into connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// CTA VCDB block.
// upstream: drm_edid.c drm_parse_vcdb()
unsafe fn drm_parse_vcdb(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is valid per this function's contract; `db` is a valid CTA VCDB block, so
    // byte 2 (its payload) is inside it.
    unsafe {
        edid_dbg!("{} CEA VCDB 0x{:02x}", connector_tag(connector), *db.add(2));
    }

    // SAFETY: `db` is a valid CTA VCDB block per this function's contract; byte 2 is its payload
    // byte.
    if unsafe { *db.add(2) & EDID_CEA_VCDB_QS != 0 } {
        // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
        unsafe { (*connector).display_info.rgb_quant_range_selectable = true };
    }
}

/// upstream: drm_edid.c drm_get_max_frl_rate()
///
/// # Safety
///
/// `max_lanes` and `max_rate_per_lane` must point to writable `u8` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_get_max_frl_rate(
    max_frl_rate: i32,
    max_lanes: *mut u8,
    max_rate_per_lane: *mut u8,
) {
    let (lanes, rate) = match max_frl_rate {
        1 => (3, 3),
        2 => (3, 6),
        3 => (4, 6),
        4 => (4, 8),
        5 => (4, 10),
        6 => (4, 12),
        _ => (0, 0),
    };
    // SAFETY: `max_lanes` and `max_rate_per_lane` are writable u8 storage per this function's
    // safety contract.
    unsafe {
        *max_lanes = lanes;
        *max_rate_per_lane = rate;
    }
}

// upstream: include/drm/drm_edid.h HDMI / YCbCr 4:2:0 deep colour and DSC bits
/// HF-VSDB bit advertising 48-bit HDMI deep color.
pub const DRM_EDID_HDMI_DC_48: u8 = 1 << 6;
/// HF-VSDB bit advertising 36-bit HDMI deep color.
pub const DRM_EDID_HDMI_DC_36: u8 = 1 << 5;
/// HF-VSDB bit advertising 30-bit HDMI deep color.
pub const DRM_EDID_HDMI_DC_30: u8 = 1 << 4;
/// HF-VSDB bit advertising deep color on YCbCr 4:4:4.
pub const DRM_EDID_HDMI_DC_Y444: u8 = 1 << 3;
/// HF-VSDB bit advertising 48-bit YCbCr 4:2:0 deep color.
pub const DRM_EDID_YCBCR420_DC_48: u8 = 1 << 2;
/// HF-VSDB bit advertising 36-bit YCbCr 4:2:0 deep color.
pub const DRM_EDID_YCBCR420_DC_36: u8 = 1 << 1;
/// HF-VSDB bit advertising 30-bit YCbCr 4:2:0 deep color.
pub const DRM_EDID_YCBCR420_DC_30: u8 = 1 << 0;
/// Mask covering the YCbCr 4:2:0 deep-color capability bits.
pub const DRM_EDID_YCBCR420_DC_MASK: u8 =
    DRM_EDID_YCBCR420_DC_48 | DRM_EDID_YCBCR420_DC_36 | DRM_EDID_YCBCR420_DC_30;
/// HF-SCDB bit advertising 10-bit-per-component DSC input.
pub const DRM_EDID_DSC_10BPC: u8 = 1 << 0;
/// HF-SCDB bit advertising 12-bit-per-component DSC input.
pub const DRM_EDID_DSC_12BPC: u8 = 1 << 1;
/// HF-SCDB bit advertising 16-bit-per-component DSC input.
pub const DRM_EDID_DSC_16BPC: u8 = 1 << 2;
/// HF-SCDB bit advertising support for all DSC bits-per-pixel values.
pub const DRM_EDID_DSC_ALL_BPP: u8 = 1 << 3;
/// HF-SCDB bit advertising native YCbCr 4:2:0 DSC input.
pub const DRM_EDID_DSC_NATIVE_420: u8 = 1 << 6;
/// HF-SCDB bit advertising Display Stream Compression version 1.2.
pub const DRM_EDID_DSC_1P2: u8 = 1 << 7;
/// Mask selecting the maximum DSC FRL rate.
pub const DRM_EDID_DSC_MAX_FRL_RATE_MASK: u8 = 0xf0;
/// Mask selecting the maximum number of DSC slices.
pub const DRM_EDID_DSC_MAX_SLICES: u8 = 0xf;
/// Mask selecting the total DSC chunk size in kilobytes.
pub const DRM_EDID_DSC_TOTAL_CHUNK_KBYTES: u8 = 0x3f;
/// Mask selecting the maximum HDMI FRL rate.
pub const DRM_EDID_MAX_FRL_RATE_MASK: u8 = 0xf0;

// upstream: include/linux/string_choices.h str_yes_no()
fn str_yes_no(v: bool) -> &'static str {
    if v { "yes" } else { "no" }
}

/// Parse YCBCR 4:2:0 deep color capabilities from an HF-VSDB block.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to an
/// HF-VSDB or HF-SCDB block with a payload of at least 7 bytes, so `db[7]` is
/// readable.
// upstream: drm_edid.c drm_parse_ycbcr420_deep_color_info()
unsafe fn drm_parse_ycbcr420_deep_color_info(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let hdmi = unsafe { &mut (*connector).display_info.hdmi };

    // SAFETY: `db[7]` is readable per the function's safety contract.
    let dc_mask = unsafe { *db.add(7) & DRM_EDID_YCBCR420_DC_MASK };
    hdmi.y420_dc_modes = dc_mask;
}

/// Parse VESA DSC capabilities from an HF-SCDS block.
///
/// # Safety
///
/// `hdmi_dsc` must point to unaliased writable `DrmHdmiDscCap` memory. `hf_scds`
/// must point to at least 12 readable bytes of an HF-SCDS payload.
// upstream: drm_edid.c drm_parse_dsc_info()
unsafe fn drm_parse_dsc_info(hdmi_dsc: *mut DrmHdmiDscCap, hf_scds: *const u8) {
    // SAFETY: `hf_scds` has at least 12 readable bytes per this function's safety contract.
    let b11 = unsafe { *hf_scds.add(11) };
    // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
    // contract.
    unsafe { (*hdmi_dsc).v_1p2 = b11 & DRM_EDID_DSC_1P2 != 0 };

    // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
    // contract.
    if !unsafe { (*hdmi_dsc).v_1p2 } {
        return;
    }

    // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
    // contract.
    unsafe {
        (*hdmi_dsc).native_420 = b11 & DRM_EDID_DSC_NATIVE_420 != 0;
        (*hdmi_dsc).all_bpp = b11 & DRM_EDID_DSC_ALL_BPP != 0;
    }

    if b11 & DRM_EDID_DSC_16BPC != 0 {
        // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
        // contract.
        unsafe { (*hdmi_dsc).bpc_supported = 16 };
    } else if b11 & DRM_EDID_DSC_12BPC != 0 {
        // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
        // contract.
        unsafe { (*hdmi_dsc).bpc_supported = 12 };
    } else if b11 & DRM_EDID_DSC_10BPC != 0 {
        // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
        // contract.
        unsafe { (*hdmi_dsc).bpc_supported = 10 };
    } else {
        // Supports min 8 BPC if DSC 1.2 is supported.
        // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
        // contract.
        unsafe { (*hdmi_dsc).bpc_supported = 8 };
    }

    // SAFETY: `hf_scds` is valid per this function's contract; payload length >= 12 means byte 12
    // is inside the block, and it is only read when that check passes.
    if unsafe { cea_db_payload_len(hf_scds) >= 12 && *hf_scds.add(12) != 0 } {
        // SAFETY: byte 12 is inside the block (payload length >= 12 checked in the condition
        // above).
        let dsc_max_frl_rate = unsafe { (*hf_scds.add(12) & DRM_EDID_DSC_MAX_FRL_RATE_MASK) >> 4 };
        // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
        // contract, and the two `addr_of_mut!` fields are formed without references.
        unsafe {
            drm_get_max_frl_rate(
                dsc_max_frl_rate as i32,
                core::ptr::addr_of_mut!((*hdmi_dsc).max_lanes),
                core::ptr::addr_of_mut!((*hdmi_dsc).max_frl_rate_per_lane),
            );
        }

        // SAFETY: byte 12 is inside the block (payload length >= 12 checked by the enclosing `if`).
        let dsc_max_slices = unsafe { *hf_scds.add(12) & DRM_EDID_DSC_MAX_SLICES };

        let (slices, clk) = match dsc_max_slices {
            1 => (1, 340),
            2 => (2, 340),
            3 => (4, 340),
            4 => (8, 340),
            5 => (8, 400),
            6 => (12, 400),
            7 => (16, 400),
            _ => (0, 0),
        };
        // SAFETY: `hdmi_dsc` is unaliased writable DrmHdmiDscCap memory per this function's safety
        // contract.
        unsafe {
            (*hdmi_dsc).max_slices = slices;
            (*hdmi_dsc).clk_per_slice = clk;
        }
    }

    // SAFETY: `hf_scds` is valid per this function's contract; payload length >= 13 means byte 13
    // is inside the block.
    if unsafe { cea_db_payload_len(hf_scds) >= 13 && *hf_scds.add(13) != 0 } {
        // SAFETY: `hdmi_dsc` is unaliased writable memory and byte 13 is inside the block (checked
        // above).
        unsafe {
            (*hdmi_dsc).total_chunk_kbytes = *hf_scds.add(13) & DRM_EDID_DSC_TOTAL_CHUNK_KBYTES
        };
    }
}

/// Parse SCDS capabilities from an HF-VSDB block.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `hf_scds` must point to an
/// HF-VSDB or HF-SCDB block with a payload of at least 7 bytes, so bytes up to
/// `hf_scds[7]` are readable.
// Sink Capability Data Structure.
// upstream: drm_edid.c drm_parse_hdmi_forum_scds()
unsafe fn drm_parse_hdmi_forum_scds(connector: *mut DrmConnector, hf_scds: *const u8) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    let hdmi = &mut info.hdmi as *mut DrmHdmiInfo;
    // SAFETY: `hdmi` points into the live connector's display info, so the field pointer is valid.
    let hdmi_dsc = unsafe { core::ptr::addr_of_mut!((*hdmi).dsc_cap) };
    let mut max_tmds_clock: i32 = 0;
    let mut max_frl_rate: u8 = 0;
    let mut dsc_support = false;

    info.has_hdmi_infoframe = true;

    // SAFETY: bytes up to `hf_scds[7]` are readable per the function's safety contract.
    if unsafe { *hf_scds.add(6) & 0x80 != 0 } {
        // SAFETY: `hdmi` points into the live connector's display info.
        unsafe { (*hdmi).scdc.supported = true };
        // SAFETY: byte 6 is within the 7-byte payload required by the function's safety
        // contract.
        if unsafe { *hf_scds.add(6) & 0x40 != 0 } {
            // SAFETY: `hdmi` points into the live connector's display info.
            unsafe { (*hdmi).scdc.read_request = true };
        }
    }

    // All HDMI 2.0 monitors must support scrambling at rates > 340 MHz. And as
    // per the spec, three factors confirm this: availability of a HF-VSDB block
    // in EDID, non zero Max_TMDS_Char_Rate in HF-VSDB, and SCDC support.
    // SAFETY: byte 5 is within the 7-byte payload required by the function's safety
    // contract.
    if unsafe { *hf_scds.add(5) != 0 } {
        // max clock is 5000 KHz times block value
        // SAFETY: byte 5 is within the 7-byte payload required by the function's safety
        // contract.
        max_tmds_clock = unsafe { *hf_scds.add(5) as i32 * 5000 };

        if max_tmds_clock > 340000 {
            // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
            unsafe { (*connector).display_info.max_tmds_clock = max_tmds_clock };
        }

        // SAFETY: `hdmi` points into the live connector's display info.
        if unsafe { (*hdmi).scdc.supported } {
            // SAFETY: `hdmi` points into the live connector's display info.
            unsafe { (*hdmi).scdc.scrambling.supported = true };

            // Few sinks support scrambling for clocks < 340M.
            // SAFETY: byte 6 is within the 7-byte payload required by the function's safety
            // contract.
            if unsafe { *hf_scds.add(6) & 0x8 != 0 } {
                // SAFETY: `hdmi` points into the live connector's display info.
                unsafe { (*hdmi).scdc.scrambling.low_rates = true };
            }
        }
    }

    // SAFETY: byte 7 is within the 7-byte payload required by the function's safety
    // contract.
    if unsafe { *hf_scds.add(7) != 0 } {
        // SAFETY: byte 7 is within the 7-byte payload required by the function's safety
        // contract.
        max_frl_rate = unsafe { (*hf_scds.add(7) & DRM_EDID_MAX_FRL_RATE_MASK) >> 4 };
        // SAFETY: `hdmi` points into the live connector's display info, and the two `addr_of_mut!`
        // fields are valid destinations for drm_get_max_frl_rate.
        unsafe {
            drm_get_max_frl_rate(
                max_frl_rate as i32,
                core::ptr::addr_of_mut!((*hdmi).max_lanes),
                core::ptr::addr_of_mut!((*hdmi).max_frl_rate_per_lane),
            );
        }
    }

    // SAFETY: `connector` is valid and `hf_scds` is the HF-SCDS payload, per this function's
    // contract.
    unsafe { drm_parse_ycbcr420_deep_color_info(connector, hf_scds) };

    // SAFETY: payload length >= 11 is checked first, so byte 11 is inside the block.
    if unsafe { cea_db_payload_len(hf_scds) >= 11 && *hf_scds.add(11) != 0 } {
        // SAFETY: `hdmi_dsc` points into the live connector's display info, and `hf_scds` is the
        // HF-SCDS payload.
        unsafe { drm_parse_dsc_info(hdmi_dsc, hf_scds) };
        dsc_support = true;
    }

    // SAFETY: `connector` is valid per this function's safety contract; the macro calls
    // connector_tag on it.
    unsafe {
        edid_dbg!(
            "{} HF-VSDB: max TMDS clock: {} KHz, HDMI 2.1 support: {}, DSC 1.2 support: {}",
            connector_tag(connector),
            max_tmds_clock,
            str_yes_no(max_frl_rate != 0),
            str_yes_no(dsc_support)
        );
    }
}

/// Parse HDMI deep color capabilities from an HDMI 1.4 VSDB payload.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `hdmi` must point to at
/// least 6 readable bytes of an HDMI VSDB payload.
// upstream: drm_edid.c drm_parse_hdmi_deep_color_info()
unsafe fn drm_parse_hdmi_deep_color_info(connector: *mut DrmConnector, hdmi: *const u8) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    let mut dc_bpc: u32 = 0;

    // HDMI supports at least 8 bpc.
    info.bpc = 8;

    // SAFETY: `hdmi` is a valid HDMI VSDB payload per this function's contract.
    if unsafe { cea_db_payload_len(hdmi) } < 6 {
        return;
    }

    // SAFETY: payload length >= 6 is checked above, so byte 6 is inside the block.
    if unsafe { *hdmi.add(6) & DRM_EDID_HDMI_DC_30 != 0 } {
        dc_bpc = 10;
        info.edid_hdmi_rgb444_dc_modes |= DRM_EDID_HDMI_DC_30;
        // SAFETY: `connector` is valid per this function's safety contract; the macro calls
        // connector_tag on it.
        unsafe {
            edid_dbg!("{} HDMI sink does deep color 30.", connector_tag(connector));
        }
    }

    // SAFETY: payload length >= 6 is checked above, so byte 6 is inside the block.
    if unsafe { *hdmi.add(6) & DRM_EDID_HDMI_DC_36 != 0 } {
        dc_bpc = 12;
        info.edid_hdmi_rgb444_dc_modes |= DRM_EDID_HDMI_DC_36;
        // SAFETY: `connector` is valid per this function's safety contract; the macro calls
        // connector_tag on it.
        unsafe {
            edid_dbg!("{} HDMI sink does deep color 36.", connector_tag(connector));
        }
    }

    // SAFETY: payload length >= 6 is checked above, so byte 6 is inside the block.
    if unsafe { *hdmi.add(6) & DRM_EDID_HDMI_DC_48 != 0 } {
        dc_bpc = 16;
        info.edid_hdmi_rgb444_dc_modes |= DRM_EDID_HDMI_DC_48;
        // SAFETY: `connector` is valid per this function's safety contract; the macro calls
        // connector_tag on it.
        unsafe {
            edid_dbg!("{} HDMI sink does deep color 48.", connector_tag(connector));
        }
    }

    if dc_bpc == 0 {
        // SAFETY: `connector` is valid per this function's safety contract; the macro calls
        // connector_tag on it.
        unsafe {
            edid_dbg!(
                "{} No deep color support on this HDMI sink.",
                connector_tag(connector)
            );
        }
        return;
    }

    // SAFETY: `connector` is valid per this function's safety contract; the macro calls
    // connector_tag on it.
    unsafe {
        edid_dbg!(
            "{} Assigning HDMI sink color depth as {} bpc.",
            connector_tag(connector),
            dc_bpc
        );
    }
    info.bpc = dc_bpc;

    // YCRCB444 is optional according to spec.
    // SAFETY: payload length >= 6 is checked above, so byte 6 is inside the block.
    if unsafe { *hdmi.add(6) & DRM_EDID_HDMI_DC_Y444 != 0 } {
        info.edid_hdmi_ycbcr444_dc_modes = info.edid_hdmi_rgb444_dc_modes;
        // SAFETY: `connector` is valid per this function's safety contract; the macro calls
        // connector_tag on it.
        unsafe {
            edid_dbg!(
                "{} HDMI sink does YCRCB444 in deep color.",
                connector_tag(connector)
            );
        }
    }

    // Spec says that if any deep color mode is supported at all, then deep
    // color 36 bit must be supported.
    // SAFETY: payload length >= 6 is checked above, so byte 6 is inside the block.
    if unsafe { *hdmi.add(6) & DRM_EDID_HDMI_DC_36 == 0 } {
        // SAFETY: `connector` is valid per this function's safety contract; the macro calls
        // connector_tag on it.
        unsafe {
            edid_dbg!(
                "{} HDMI sink should do DC_36, but does not!",
                connector_tag(connector)
            );
        }
    }
}

/// Parse video features from an HDMI 1.4 VSDB block.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to an
/// HDMI VSDB block for which `cea_db_is_hdmi_vsdb(db)` holds (payload of at
/// least 5 bytes).
// HDMI Vendor-Specific Data Block (HDMI VSDB, H14b-VSDB).
// upstream: drm_edid.c drm_parse_hdmi_vsdb_video()
unsafe fn drm_parse_hdmi_vsdb_video(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is a valid DrmConnector per this function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `db` is a valid HDMI VSDB block per this function's safety contract.
    let len = unsafe { cea_db_payload_len(db) };

    info.is_hdmi = true;

    // SAFETY: the HDMI VSDB payload is at least 5 bytes per the function's safety contract, so
    // bytes 4 and 5 are readable.
    info.source_physical_address = unsafe { ((*db.add(4) as u16) << 8) | *db.add(5) as u16 };

    if len >= 6 {
        // SAFETY: `len >= 6` is checked above, so byte 6 is inside the block.
        info.dvi_dual = unsafe { *db.add(6) & 1 != 0 };
    }
    if len >= 7 {
        // SAFETY: `len >= 7` is checked above, so byte 7 is inside the block.
        info.max_tmds_clock = unsafe { *db.add(7) as i32 * 5000 };
    }

    // Try to infer whether the sink supports HDMI infoframes. HDMI infoframe
    // support was first added in HDMI 1.4. Assume the sink supports infoframes if
    // HDMI_Video_present is set.
    // SAFETY: `len >= 8` is checked first (short-circuit), so byte 8 is inside the block.
    if len >= 8 && unsafe { *db.add(8) & (1 << 5) != 0 } {
        info.has_hdmi_infoframe = true;
    }

    // SAFETY: `connector` is valid per this function's safety contract; the macro calls
    // connector_tag on it.
    unsafe {
        edid_dbg!(
            "{} HDMI: DVI dual {}, max TMDS clock {} kHz",
            connector_tag(connector),
            info.dvi_dual as i32,
            info.max_tmds_clock
        );
    }

    // SAFETY: `connector` is valid and `db` is the HDMI VSDB block, per this function's safety
    // contract.
    unsafe { drm_parse_hdmi_deep_color_info(connector, db) };
}

/// Parse a Microsoft Vendor-Specific Data Block into connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// Microsoft VSDB block.
// See EDID extension for head-mounted and specialized monitors.
// upstream: drm_edid.c drm_parse_microsoft_vsdb()
unsafe fn drm_parse_microsoft_vsdb(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `db` is a valid Microsoft VSDB block per the function's safety contract.
    let version = unsafe { *db.add(4) };
    // SAFETY: `db` is a valid Microsoft VSDB block per the function's safety contract.
    let desktop_usage = unsafe { *db.add(5) } & (1 << 6) != 0;

    // Version 1 and 2 for HMDs, version 3 flags desktop usage explicitly.
    if version == 1 || version == 2 || (version == 3 && !desktop_usage) {
        info.non_desktop = true;
    }

    edid_dbg!(
        "{} HMD or specialized display VSDB version {}: 0x{:02x}",
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { connector_tag(connector) },
        version,
        // SAFETY: `db` is a valid Microsoft VSDB block per the function's safety contract.
        unsafe { *db.add(5) }
    );
}

/// Parse an AMD FreeSync Vendor-Specific Data Block into connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `db` must point to a valid
/// AMD VSDB block.
// upstream: drm_edid.c drm_parse_amd_vsdb()
unsafe fn drm_parse_amd_vsdb(connector: *mut DrmConnector, db: *const u8) {
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    let info = unsafe { &mut (*connector).display_info };
    // SAFETY: `db` is a valid AMD VSDB block per the function's safety contract.
    let data = unsafe { cea_db_data(db) };

    // SAFETY: `data` is the payload of the valid AMD VSDB block `db` (function contract).
    let p = unsafe { &*(data as *const AmdVsdbV3Payload) };

    if p.version != 0x03 {
        edid_dbg!(
            "{} Unsupported AMD VSDB version {}",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            p.version
        );
        return;
    }

    info.amd_vsdb.version = p.version;
    info.amd_vsdb.replay_mode = p.feature_caps & 0x40 != 0;
    info.amd_vsdb.panel_type = (p.cs_eotf_support & 0xC0) >> 6;
    info.amd_vsdb.luminance_range1.max_luminance = p.lum1_max as u32;
    info.amd_vsdb.luminance_range1.min_luminance = p.lum1_min as u32;
    info.amd_vsdb.luminance_range2.max_luminance = p.lum2_max as u32;
    info.amd_vsdb.luminance_range2.min_luminance = p.lum2_min as u32;
}

/// Parse CTA/CEA extensions in an EDID and populate connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `drm_edid` is non-null,
/// it must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_parse_cea_ext()
unsafe fn drm_parse_cea_ext(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    let mut y420cmdb_map: u64 = 0;

    // SAFETY: all-zero bytes are a valid `DrmEdidIter` (plain C-layout struct); initialized by
    // `drm_edid_iter_begin`.
    let mut edid_iter: DrmEdidIter = unsafe { zeroed() };
    // SAFETY: `iter` is a live local; `drm_edid` is per the function's safety contract.
    unsafe { drm_edid_iter_begin(drm_edid, &mut edid_iter) };
    loop {
        // SAFETY: `edid_iter` was initialized by `drm_edid_iter_begin` above and is still live.
        let edid_ext = unsafe { __drm_edid_iter_next(&mut edid_iter) };
        if edid_ext.is_null() {
            break;
        }
        // SAFETY: `edid_ext` is non-null (checked above) and points to an extension block.
        if unsafe { *edid_ext } != CEA_EXT {
            continue;
        }

        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        let info = unsafe { &mut (*connector).display_info };
        if info.cea_rev == 0 {
            // SAFETY: `edid_ext` is a 128-byte extension block from the iterator; offset 1 is in
            // range.
            info.cea_rev = unsafe { *edid_ext.add(1) };
        }

        // SAFETY: `edid_ext` is a 128-byte extension block from the iterator; offset 1 is in range.
        if info.cea_rev != unsafe { *edid_ext.add(1) } {
            edid_dbg!(
                "{} CEA extension version mismatch {} != {}",
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { connector_tag(connector) },
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { (*connector).display_info.cea_rev },
                // SAFETY: `edid_ext` is a 128-byte extension block from the iterator; offset 1 is
                // in range.
                unsafe { *edid_ext.add(1) }
            );
        }

        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        let info = unsafe { &mut (*connector).display_info };
        // The existence of a CTA extension should imply RGB support.
        info.color_formats = bit(DRM_OUTPUT_COLOR_FORMAT_RGB444);
        // SAFETY: `edid_ext` is a 128-byte extension block from the iterator; offset 3 is in range.
        if unsafe { *edid_ext.add(3) } & EDID_CEA_YCRCB444 != 0 {
            info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR444);
        }
        // SAFETY: `edid_ext` is a 128-byte extension block from the iterator; offset 3 is in range.
        if unsafe { *edid_ext.add(3) } & EDID_CEA_YCRCB422 != 0 {
            info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR422);
        }
        // SAFETY: `edid_ext` is a 128-byte extension block from the iterator; offset 3 is in range.
        if unsafe { *edid_ext.add(3) } & EDID_BASIC_AUDIO != 0 {
            info.has_audio = true;
        }
    }
    // SAFETY: `edid_iter` was initialized by `drm_edid_iter_begin` and is still live.
    unsafe { drm_edid_iter_end(&mut edid_iter) };

    // SAFETY: all-zero bytes are a valid `CeaDbIter` (plain C-layout struct); initialized below.
    let mut iter: CeaDbIter = unsafe { zeroed() };
    // SAFETY: `iter` is a live local; `drm_edid` is per the function's safety contract.
    unsafe { cea_db_iter_edid_begin(drm_edid, &mut iter) };
    loop {
        // SAFETY: `iter` was initialized by `cea_db_iter_edid_begin` above and is still live.
        let db = unsafe { __cea_db_iter_next(&mut iter) };
        if db.is_null() {
            break;
        }
        // FIXME: convert parsers to use struct cea_db
        let data = db;

        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        if unsafe { cea_db_is_hdmi_vsdb(db) } {
            // SAFETY: `connector` is valid per the function's contract; `data` is `db`.
            unsafe { drm_parse_hdmi_vsdb_video(connector, data) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_hdmi_forum_vsdb(db) || cea_db_is_hdmi_forum_scdb(db) } {
            // SAFETY: `connector` is valid per the function's contract; `data` is `db`.
            unsafe { drm_parse_hdmi_forum_scds(connector, data) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_microsoft_vsdb(db) } {
            // SAFETY: `connector` is valid per the function's contract; `data` is `db`.
            unsafe { drm_parse_microsoft_vsdb(connector, data) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_amd_vsdb(db) } {
            // SAFETY: `connector` is valid per the function's contract; `db` is a non-null CEA
            // block.
            unsafe { drm_parse_amd_vsdb(connector, db) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_y420cmdb(db) } {
            // SAFETY: `connector` is valid; `db` is a live CEA block; `y420cmdb_map` is a live
            // local.
            unsafe { parse_cta_y420cmdb(connector, db, &mut y420cmdb_map) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_y420vdb(db) } {
            // SAFETY: `connector` is valid per the function's contract; `db` is a non-null CEA
            // block.
            unsafe { parse_cta_y420vdb(connector, db) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_vcdb(db) } {
            // SAFETY: `connector` is valid per the function's contract; `data` is `db`.
            unsafe { drm_parse_vcdb(connector, data) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_is_hdmi_hdr_metadata_block(db) } {
            // SAFETY: `connector` is valid per the function's contract; `data` is `db`.
            unsafe { drm_parse_hdr_metadata_block(connector, data) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_tag(db) } == CTA_DB_VIDEO as i32 {
            // SAFETY: `connector` is valid per the function's contract; `db` is a non-null CEA
            // block.
            unsafe { parse_cta_vdb(connector, db) };
        // SAFETY: `db` is a non-null CEA data block returned by the live iterator.
        } else if unsafe { cea_db_tag(db) } == CTA_DB_AUDIO as i32 {
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { (*connector).display_info.has_audio = true };
        }
    }
    // SAFETY: `iter` was initialized by `cea_db_iter_edid_begin` and is still live.
    unsafe { cea_db_iter_end(&mut iter) };

    if y420cmdb_map != 0 {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { update_cta_y420cmdb(connector, y420cmdb_map) };
    }
}

// upstream: drm_displayid_internal.h
/// 24-bit VESA DisplayID IEEE organizationally unique identifier.
pub const VESA_IEEE_OUI: i32 = 0x3a0292;
/// DisplayID data-block tag for vendor-specific type 2 blocks.
pub const DATA_BLOCK_2_VENDOR_SPECIFIC: u8 = 0x7e;
const DISPLAYID_VESA_MSO_OVERLAP: u8 = 0x0f;
const DISPLAYID_VESA_MSO_MODE: u8 = 0x60;

/// Callback to extract monitor range limits into connector display info.
///
/// # Safety
///
/// `timing` must point to a valid `DetailedTiming`. `c` must point to a valid
/// `DrmConnector`.
// upstream: drm_edid.c get_monitor_range()
unsafe fn get_monitor_range(timing: *const DetailedTiming, c: *mut c_void) {
    // SAFETY: `c` is the live `DetailedModeClosure` passed in by `drm_get_monitor_range`.
    let closure = unsafe { &mut *(c as *mut DetailedModeClosure) };
    // SAFETY: `closure.connector` is the valid `DrmConnector` set by `drm_get_monitor_range`.
    let info = unsafe { &mut (*closure.connector).display_info };
    let monitor_range = &mut info.monitor_range;
    // SAFETY: `timing` is a valid `DetailedTiming` per the function's safety contract.
    let data = unsafe { &*(*timing).data.other_data };
    // SAFETY: `data` is a live reference and `data.data.range` is a field of this descriptor.
    let range = unsafe { &*data.data.range };
    // SAFETY: `closure.drm_edid` is the valid `DrmEdid` passed to `drm_get_monitor_range`.
    let edid = unsafe { (*closure.drm_edid).edid };

    // SAFETY: `timing` is a valid `DetailedTiming` per the function's safety contract.
    if !unsafe { is_display_descriptor(timing, EDID_DETAIL_MONITOR_RANGE) } {
        return;
    }

    // These limits are used to determine the VRR refresh rate range. Only the
    // "range limits only" variant of the range descriptor seems to guarantee that
    // any and all timings are accepted by the sink, so other variants are not
    // accepted here.
    if range.flags != DRM_EDID_RANGE_LIMITS_ONLY_FLAG {
        return;
    }

    monitor_range.min_vfreq = range.min_vfreq as u16;
    monitor_range.max_vfreq = range.max_vfreq as u16;

    // SAFETY: `edid` is the live EDID base block of the valid `drm_edid` (non-null).
    if unsafe { (*edid).revision } >= 4 {
        if data.pad2 & DRM_EDID_RANGE_OFFSET_MIN_VFREQ != 0 {
            monitor_range.min_vfreq += 255;
        }
        if data.pad2 & DRM_EDID_RANGE_OFFSET_MAX_VFREQ != 0 {
            monitor_range.max_vfreq += 255;
        }
    }
}

/// Parse detailed timing blocks in an EDID to extract monitor range limits.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c drm_get_monitor_range()
unsafe fn drm_get_monitor_range(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    let mut closure = DetailedModeClosure {
        connector,
        drm_edid,
        preferred: false,
        modes: 0,
    };

    // SAFETY: `drm_edid` is valid and its `edid` base block is live (function contract).
    if unsafe { (*(*drm_edid).edid).revision } < 4 {
        return;
    }

    // SAFETY: `drm_edid` is valid and its `edid` base block is live (function contract).
    if unsafe { (*(*drm_edid).edid).features } & DRM_EDID_FEATURE_CONTINUOUS_FREQ == 0 {
        return;
    }

    // SAFETY: `drm_edid` is valid per the function's contract; `closure` is a live local that
    // outlives the call.
    unsafe {
        drm_for_each_detailed_block(
            drm_edid,
            get_monitor_range,
            &mut closure as *mut _ as *mut c_void,
        );
    }

    // SAFETY: `connector` is valid per the function's contract; the field is read unaligned.
    let mr = unsafe {
        core::ptr::read_unaligned(core::ptr::addr_of!((*connector).display_info.monitor_range))
    };
    edid_dbg!(
        "{} Supported Monitor Refresh rate range is {} Hz - {} Hz",
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { connector_tag(connector) },
        mr.min_vfreq,
        mr.max_vfreq
    );
}

/// Parse VESA MSO data from a DisplayID block into connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `block` must point to a
/// valid `DisplayidBlock`.
// upstream: drm_edid.c drm_parse_vesa_mso_data()
unsafe fn drm_parse_vesa_mso_data(connector: *mut DrmConnector, block: *const DisplayidBlock) {
    let vesa = block as *const DisplayidVesaVendorSpecificBlock;
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    let info = unsafe { &mut (*connector).display_info };

    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    if unsafe { (*block).num_bytes } < 3 {
        edid_dbg!(
            "{} Unexpected vendor block size {}",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
            unsafe { (*block).num_bytes }
        );
        return;
    }

    // SAFETY: `block` is valid per the function's contract; `oui` is read after only the
    // `num_bytes` check.
    if unsafe { oui((*vesa).oui[0], (*vesa).oui[1], (*vesa).oui[2]) } != VESA_IEEE_OUI {
        return;
    }

    if core::mem::size_of::<DisplayidVesaVendorSpecificBlock>()
        // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
        != core::mem::size_of::<DisplayidBlock>() + unsafe { (*block).num_bytes as usize }
    {
        edid_dbg!(
            "{} Unexpected VESA vendor block size",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) }
        );
        return;
    }

    // SAFETY: `vesa` views the block validated by the size check above.
    let mso = unsafe { (*vesa).mso };
    match (mso & DISPLAYID_VESA_MSO_MODE) >> 5 {
        0 => info.mso_stream_count = 0,
        1 => info.mso_stream_count = 2, // 2 or 4 links
        2 => info.mso_stream_count = 4, // 4 links
        _ => {
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            edid_dbg!("{} Reserved MSO mode value", unsafe {
                connector_tag(connector)
            });
            info.mso_stream_count = 0;
        }
    }

    if info.mso_stream_count == 0 {
        info.mso_pixel_overlap = 0;
        return;
    }

    info.mso_pixel_overlap = mso & DISPLAYID_VESA_MSO_OVERLAP;
    if info.mso_pixel_overlap > 8 {
        edid_dbg!(
            "{} Reserved MSO pixel overlap value {}",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            info.mso_pixel_overlap
        );
        info.mso_pixel_overlap = 8;
    }

    edid_dbg!(
        "{} MSO stream count {}, pixel overlap {}",
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { connector_tag(connector) },
        info.mso_stream_count,
        info.mso_pixel_overlap
    );
}

/// Search an EDID for DisplayID MSO blocks and update connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c drm_update_mso()
unsafe fn drm_update_mso(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    // SAFETY: all-zero bytes are a valid `DisplayidIter` (plain C-layout struct); initialized
    // below.
    let mut iter: DisplayidIter = unsafe { zeroed() };
    // SAFETY: `iter` is a live local; `drm_edid` is per the function's safety contract.
    unsafe {
        crate::drm_displayid_upstream::displayid_iter_edid_begin(
            drm_edid as *const c_void,
            &mut iter,
        );
    }
    loop {
        // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` above and is still live.
        let block = unsafe { crate::drm_displayid_upstream::__displayid_iter_next(&mut iter) };
        if block.is_null() {
            break;
        }
        // SAFETY: `block` is non-null (checked above) and valid per the function's contract.
        if unsafe { (*block).tag } == DATA_BLOCK_2_VENDOR_SPECIFIC {
            // SAFETY: `connector` is valid and `block` is non-null and valid (see above).
            unsafe { drm_parse_vesa_mso_data(connector, block) };
        }
    }
    // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` and is still live.
    unsafe { crate::drm_displayid_upstream::displayid_iter_end(&mut iter) };
}

// upstream: include/drm/drm_edid.h EDID input / feature bits used by update_display_info()
/// Digital-input bit indicating DFP 1.x compatibility.
pub const DRM_EDID_DIGITAL_DFP_1_X: u8 = 1 << 0;
/// Mask selecting the digital display color depth.
pub const DRM_EDID_DIGITAL_DEPTH_MASK: u8 = 7 << 4;
/// Digital color-depth field value for an undefined depth.
pub const DRM_EDID_DIGITAL_DEPTH_UNDEF: u8 = 0 << 4;
/// Digital color-depth field value for 6 bits per component.
pub const DRM_EDID_DIGITAL_DEPTH_6: u8 = 1 << 4;
/// Digital color-depth field value for 8 bits per component.
pub const DRM_EDID_DIGITAL_DEPTH_8: u8 = 2 << 4;
/// Digital color-depth field value for 10 bits per component.
pub const DRM_EDID_DIGITAL_DEPTH_10: u8 = 3 << 4;
/// Digital color-depth field value for 12 bits per component.
pub const DRM_EDID_DIGITAL_DEPTH_12: u8 = 4 << 4;
/// Digital color-depth field value for 14 bits per component.
pub const DRM_EDID_DIGITAL_DEPTH_14: u8 = 5 << 4;
/// Digital color-depth field value for 16 bits per component.
pub const DRM_EDID_DIGITAL_DEPTH_16: u8 = 6 << 4;
/// Feature bit advertising continuous-frequency timings.
pub const DRM_EDID_FEATURE_CONTINUOUS_FREQ: u8 = 1 << 0;
/// Feature bit advertising a preferred timing mode.
pub const DRM_EDID_FEATURE_PREFERRED_TIMING: u8 = 1 << 1;
/// Feature bit advertising RGB and YCbCr 4:4:4 support.
pub const DRM_EDID_FEATURE_RGB_YCRCB444: u8 = 1 << 3;
/// Feature bit advertising RGB and YCbCr 4:2:2 support.
pub const DRM_EDID_FEATURE_RGB_YCRCB422: u8 = 2 << 3;
/// Range-descriptor bit adding 255 Hz to the minimum vertical frequency.
pub const DRM_EDID_RANGE_OFFSET_MIN_VFREQ: u8 = 1 << 0;
/// Range-descriptor bit adding 255 Hz to the maximum vertical frequency.
pub const DRM_EDID_RANGE_OFFSET_MAX_VFREQ: u8 = 1 << 1;
/// Monitor-range flag selecting default GTF timings.
pub const DRM_EDID_DEFAULT_GTF_SUPPORT_FLAG: u8 = 0x00;
/// Monitor-range flag selecting range-limits-only operation.
pub const DRM_EDID_RANGE_LIMITS_ONLY_FLAG: u8 = 0x01;
/// Monitor-range flag selecting secondary GTF support.
pub const DRM_EDID_SECONDARY_GTF_SUPPORT_FLAG: u8 = 0x02;
/// Monitor-range flag selecting CVT support.
pub const DRM_EDID_CVT_SUPPORT_FLAG: u8 = 0x04;
/// CVT support bit advertising reduced-blanking timings.
pub const DRM_EDID_CVT_FLAGS_REDUCED_BLANKING: u8 = 1 << 4;

// upstream: include/uapi/linux/cec.h CEC_PHYS_ADDR_INVALID
const CEC_PHYS_ADDR_INVALID: u16 = 0xffff;

/// Reset connector display info fields to initial default values.
///
/// # Safety
///
/// `connector` must point to a valid initialized `DrmConnector`.
// upstream: drm_edid.c drm_reset_display_info(): a connector has no EDID, so reset all values set from EDID.
unsafe fn drm_reset_display_info(connector: *mut DrmConnector) {
    // SAFETY: `connector` is a valid initialized `DrmConnector` per the function's safety contract.
    let info = unsafe { &mut (*connector).display_info };

    info.width_mm = 0;
    info.height_mm = 0;

    info.bpc = 0;
    info.color_formats = 0;
    info.cea_rev = 0;
    info.max_tmds_clock = 0;
    info.dvi_dual = false;
    info.is_hdmi = false;
    info.has_audio = false;
    info.has_hdmi_infoframe = false;
    info.rgb_quant_range_selectable = false;
    // SAFETY: `info.hdmi` is a field of the live `display_info`; zeroing its own size stays in
    // bounds.
    unsafe { core::ptr::write_bytes(core::ptr::addr_of_mut!(info.hdmi), 0, 1) };
    // SAFETY: `info.hdr_sink_metadata` is a field of the live `display_info`; zeroing its own size
    // stays in bounds.
    unsafe { core::ptr::write_bytes(core::ptr::addr_of_mut!(info.hdr_sink_metadata), 0, 1) };

    info.edid_hdmi_rgb444_dc_modes = 0;
    info.edid_hdmi_ycbcr444_dc_modes = 0;

    info.non_desktop = false;
    // SAFETY: `info.monitor_range` is a field of the live `display_info`; zeroing its own size
    // stays in bounds.
    unsafe { core::ptr::write_bytes(core::ptr::addr_of_mut!(info.monitor_range), 0, 1) };
    // SAFETY: `info.luminance_range` is a field of the live `display_info`; zeroing its own size
    // stays in bounds.
    unsafe { core::ptr::write_bytes(core::ptr::addr_of_mut!(info.luminance_range), 0, 1) };

    info.mso_stream_count = 0;
    info.mso_pixel_overlap = 0;
    info.max_dsc_bpp = 0;

    // SAFETY: `info.vics` is null or the allocation owned by this display_info; it is reset to null
    // below.
    unsafe { drm_kapi::memory::kfree(info.vics) };
    info.vics = core::ptr::null_mut();
    info.vics_len = 0;

    info.quirks = 0;

    info.source_physical_address = CEC_PHYS_ADDR_INVALID;
    // SAFETY: `info.amd_vsdb` is a field of the live `display_info`; zeroing its own size stays in
    // bounds.
    unsafe { core::ptr::write_bytes(core::ptr::addr_of_mut!(info.amd_vsdb), 0, 1) };
}

/// Parse DisplayID blocks in an EDID and update connector display info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c update_displayid_info()
unsafe fn update_displayid_info(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    // SAFETY: all-zero bytes are a valid `DisplayidIter` (plain C-layout struct); initialized
    // below.
    let mut iter: DisplayidIter = unsafe { zeroed() };
    // SAFETY: `iter` is a live local; `drm_edid` is per the function's safety contract.
    unsafe {
        crate::drm_displayid_upstream::displayid_iter_edid_begin(
            drm_edid as *const c_void,
            &mut iter,
        );
    }
    // Only the base section is of interest here: the first block is inspected.
    {
        // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` above and is still live.
        let block = unsafe { crate::drm_displayid_upstream::__displayid_iter_next(&mut iter) };
        if !block.is_null() {
            // SAFETY: `iter` is live and was initialized above; `block` is non-null.
            let version = unsafe { crate::drm_displayid_upstream::displayid_version(&iter) };
            // SAFETY: `iter` is live and was initialized above; `block` is non-null.
            let primary_use =
                unsafe { crate::drm_displayid_upstream::displayid_primary_use(&iter) };
            edid_dbg!(
                "{} DisplayID extension version 0x{:02x}, primary use 0x{:02x}",
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { connector_tag(connector) },
                version,
                primary_use
            );
            if version == DISPLAY_ID_STRUCTURE_VER_20
                && (primary_use == PRIMARY_USE_HEAD_MOUNTED_VR
                    || primary_use == PRIMARY_USE_HEAD_MOUNTED_AR)
            {
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { (*connector).display_info.non_desktop = true };
            }
        }
    }
    // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` and is still live.
    unsafe { crate::drm_displayid_upstream::displayid_iter_end(&mut iter) };
}

// upstream: drm_edid.c drm_displayid DISPLAY_ID_STRUCTURE_VER_20 / PRIMARY_USE_* (drm_displayid_internal.h)
const DISPLAY_ID_STRUCTURE_VER_20: u8 = 0x20;
const PRIMARY_USE_HEAD_MOUNTED_VR: u8 = 7;
const PRIMARY_USE_HEAD_MOUNTED_AR: u8 = 8;

/// Parse all EDID extension blocks and update connector display info and ELD.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `drm_edid` is non-null,
/// it must point to a valid `DrmEdid`. Caller must ensure connector mutexes
/// are initialized and held where necessary (e.g. `eld_mutex`).
// upstream: drm_edid.c update_display_info()
unsafe fn update_display_info(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    unsafe { drm_reset_display_info(connector) };
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    unsafe { clear_eld(connector) };

    if drm_edid.is_null() {
        return;
    }

    // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's contract.
    let edid = unsafe { (*drm_edid).edid };

    // SAFETY: `connector` is valid and `drm_edid` is valid and non-null (checked above).
    unsafe { (*connector).display_info.quirks = edid_get_quirks(drm_edid) };

    // SAFETY: `connector` is valid; `edid` is the live base block of the valid `drm_edid`.
    unsafe {
        (*connector).display_info.width_mm = (*edid).width_cm as u32 * 10;
        (*connector).display_info.height_mm = (*edid).height_cm as u32 * 10;
    }

    // SAFETY: `connector` is valid and `drm_edid` is valid and non-null (checked above).
    unsafe { drm_get_monitor_range(connector, drm_edid) };

    'out: {
        // SAFETY: `edid` is the live EDID base block of the valid `drm_edid` (non-null).
        if unsafe { (*edid).revision } < 3 {
            break 'out;
        }

        // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's contract.
        if !unsafe { drm_edid_is_digital(drm_edid) } {
            break 'out;
        }

        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_RGB444) };
        // SAFETY: `connector` is valid; `drm_edid` is valid and non-null (checked above).
        unsafe { drm_parse_cea_ext(connector, drm_edid) };

        // SAFETY: `connector` is valid; `drm_edid` is valid and non-null (checked above).
        unsafe { update_displayid_info(connector, drm_edid) };

        // Digital sink with "DFP 1.x compliant TMDS" according to EDID 1.3? For
        // such displays, the DFP spec 1.0, section 3.10 "EDID support" tells us to
        // assume 8 bpc color depth if the EDID doesn't have extensions which tell
        // otherwise.
        // SAFETY: `connector` is valid and `edid` is the live EDID base block of `drm_edid`.
        if unsafe {
            (*connector).display_info.bpc == 0
                && (*edid).revision == 3
                && (*edid).input & DRM_EDID_DIGITAL_DFP_1_X != 0
        } {
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { (*connector).display_info.bpc = 8 };
            edid_dbg!(
                "{} Assigning DFP sink color depth as {} bpc.",
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { connector_tag(connector) },
                8
            );
        }

        // Only defined for 1.4 with digital displays.
        // SAFETY: `edid` is the live EDID base block of the valid `drm_edid` (non-null).
        if unsafe { (*edid).revision } < 4 {
            break 'out;
        }

        // SAFETY: `edid` is the live EDID base block of the valid `drm_edid` (non-null).
        let bpc = match unsafe { (*edid).input & DRM_EDID_DIGITAL_DEPTH_MASK } {
            DRM_EDID_DIGITAL_DEPTH_6 => 6,
            DRM_EDID_DIGITAL_DEPTH_8 => 8,
            DRM_EDID_DIGITAL_DEPTH_10 => 10,
            DRM_EDID_DIGITAL_DEPTH_12 => 12,
            DRM_EDID_DIGITAL_DEPTH_14 => 14,
            DRM_EDID_DIGITAL_DEPTH_16 => 16,
            DRM_EDID_DIGITAL_DEPTH_UNDEF => 0,
            _ => 0,
        };
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.bpc = bpc };

        edid_dbg!(
            "{} Assigning EDID-1.4 digital sink color depth as {} bpc.",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            bpc
        );

        // SAFETY: `edid` is the live EDID base block of the valid `drm_edid` (non-null).
        if unsafe { (*edid).features } & DRM_EDID_FEATURE_RGB_YCRCB444 != 0 {
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe {
                (*connector).display_info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR444)
            };
        }
        // SAFETY: `edid` is the live EDID base block of the valid `drm_edid` (non-null).
        if unsafe { (*edid).features } & DRM_EDID_FEATURE_RGB_YCRCB422 != 0 {
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe {
                (*connector).display_info.color_formats |= bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR422)
            };
        }

        // SAFETY: `connector` is valid; `drm_edid` is valid and non-null (checked above).
        unsafe { drm_update_mso(connector, drm_edid) };
    }

    // out:
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_NON_DESKTOP) } {
        edid_dbg!(
            "{} Non-desktop display{}",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            if unsafe { (*connector).display_info.non_desktop } {
                " (redundant quirk)"
            } else {
                ""
            }
        );
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.non_desktop = true };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_CAP_DSC_15BPP) } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.max_dsc_bpp = 15 };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_FORCE_6BPC) } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.bpc = 6 };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_FORCE_8BPC) } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.bpc = 8 };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_FORCE_10BPC) } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.bpc = 10 };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { drm_edid_has_internal_quirk(connector, EDID_QUIRK_FORCE_12BPC) } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).display_info.bpc = 12 };
    }

    // Depends on info->cea_rev set by drm_parse_cea_ext() above.
    // SAFETY: `connector` is valid; `drm_edid` is valid and non-null (checked above).
    unsafe { drm_edid_to_eld(connector, drm_edid) };
}

// upstream: drm_displayid_internal.h DATA_BLOCK_* tags used by the DisplayID mode paths
const DATA_BLOCK_TYPE_1_DETAILED_TIMING: u8 = 0x03;
const DATA_BLOCK_2_TYPE_7_DETAILED_TIMING: u8 = 0x22;
const DATA_BLOCK_2_TYPE_9_FORMULA_TIMING: u8 = 0x24;
const DATA_BLOCK_2_TYPE_10_FORMULA_TIMING: u8 = 0x2a;

/// Synthesize a DRM display mode from DisplayID detailed timing type 1 data.
///
/// # Safety
///
/// `dev` must point to a valid `DrmDevice`. `timings` must point to a valid
/// `DisplayidDetailedTimings1` struct. Caller assumes ownership of returned mode.
// upstream: drm_edid.c drm_mode_displayid_detailed()
unsafe fn drm_mode_displayid_detailed(
    dev: *mut DrmDevice,
    timings: *const DisplayidDetailedTimings1,
    type_7: bool,
) -> *mut DrmDisplayMode {
    // SAFETY: `timings` is a valid `DisplayidDetailedTimings1` per the function's safety contract.
    let t: DisplayidDetailedTimings1 = unsafe { core::ptr::read_unaligned(timings) };
    let pc = t.pixel_clock;
    let pixel_clock = (pc[0] as u32 | ((pc[1] as u32) << 8) | ((pc[2] as u32) << 16)) + 1;
    let hactive = u16::from_le(t.hactive) as u32 + 1;
    let hblank = u16::from_le(t.hblank) as u32 + 1;
    let hsync = (u16::from_le(t.hsync) as u32 & 0x7fff) + 1;
    let hsync_width = u16::from_le(t.hsw) as u32 + 1;
    let vactive = u16::from_le(t.vactive) as u32 + 1;
    let vblank = u16::from_le(t.vblank) as u32 + 1;
    let vsync = (u16::from_le(t.vsync) as u32 & 0x7fff) + 1;
    let vsync_width = u16::from_le(t.vsw) as u32 + 1;
    let hsync_positive = u16::from_le(t.hsync) & (1 << 15) != 0;
    let vsync_positive = u16::from_le(t.vsync) & (1 << 15) != 0;

    // SAFETY: `dev` is a valid `DrmDevice` per the function's safety contract.
    let mode = unsafe { crate::drm_modes_upstream::drm_mode_create(dev) };
    if mode.is_null() {
        return core::ptr::null_mut();
    }

    // resolution is kHz for type VII, and 10 kHz for type I
    // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
    unsafe {
        (*mode).clock = if type_7 {
            pixel_clock as i32
        } else {
            pixel_clock as i32 * 10
        };
    }
    // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
    unsafe {
        (*mode).hdisplay = hactive as u16;
        (*mode).hsync_start = ((*mode).hdisplay as u32 + hsync) as u16;
        (*mode).hsync_end = ((*mode).hsync_start as u32 + hsync_width) as u16;
        (*mode).htotal = ((*mode).hdisplay as u32 + hblank) as u16;
    }

    // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
    unsafe {
        (*mode).vdisplay = vactive as u16;
        (*mode).vsync_start = ((*mode).vdisplay as u32 + vsync) as u16;
        (*mode).vsync_end = ((*mode).vsync_start as u32 + vsync_width) as u16;
        (*mode).vtotal = ((*mode).vdisplay as u32 + vblank) as u16;
    }

    // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
    unsafe {
        (*mode).flags = 0;
        (*mode).flags |= if hsync_positive {
            DRM_MODE_FLAG_PHSYNC
        } else {
            DRM_MODE_FLAG_NHSYNC
        };
        (*mode).flags |= if vsync_positive {
            DRM_MODE_FLAG_PVSYNC
        } else {
            DRM_MODE_FLAG_NVSYNC
        };
        (*mode).r#type = DRM_MODE_TYPE_DRIVER as u8;
    }

    if t.flags & 0x80 != 0 {
        // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
        unsafe { (*mode).r#type |= DRM_MODE_TYPE_PREFERRED as u8 };
    }
    // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
    unsafe { crate::drm_modes_upstream::drm_mode_set_name(mode) };

    mode
}

/// Add modes from a DisplayID detailed timing (type 1) block to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `block` must point to a
/// valid `DisplayidBlock`.
// upstream: drm_edid.c add_displayid_detailed_1_modes()
unsafe fn add_displayid_detailed_1_modes(
    connector: *mut DrmConnector,
    block: *const DisplayidBlock,
) -> i32 {
    let det = block as *const DisplayidDetailedTimingBlock;
    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    let type_7 = unsafe { (*block).tag } == DATA_BLOCK_2_TYPE_7_DETAILED_TIMING;
    let mut num_modes = 0;

    // blocks must be multiple of 20 bytes length
    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    if !unsafe { (*block).num_bytes.is_multiple_of(20) } {
        return 0;
    }

    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    let num_timings = unsafe { (*block).num_bytes as i32 } / 20;
    // SAFETY: `det` is `block` reinterpreted; `addr_of!` only computes the address of `timings`.
    let timings =
        unsafe { core::ptr::addr_of!((*det).timings) as *const DisplayidDetailedTimings1 };
    for i in 0..num_timings as usize {
        // SAFETY: `connector` is valid; `i < num_timings` entries of this block are addressed.
        let newmode =
            unsafe { drm_mode_displayid_detailed((*connector).dev, timings.add(i), type_7) };
        if newmode.is_null() {
            continue;
        }

        // SAFETY: `connector` is valid and `newmode` is non-null (checked above).
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
        num_modes += 1;
    }
    num_modes
}

/// Synthesize a DRM display mode from DisplayID formula timing type 9 data.
///
/// # Safety
///
/// `dev` must point to a valid `DrmDevice`. `timings` must point to a valid
/// `DisplayidFormulaTimings9` struct. Caller assumes ownership of returned mode.
// upstream: drm_edid.c drm_mode_displayid_formula()
unsafe fn drm_mode_displayid_formula(
    dev: *mut DrmDevice,
    timings: *const DisplayidFormulaTimings9,
    type_10: bool,
) -> *mut DrmDisplayMode {
    let _ = type_10;
    // SAFETY: `timings` is a valid `DisplayidFormulaTimings9` per the function's safety contract.
    let t: DisplayidFormulaTimings9 = unsafe { core::ptr::read_unaligned(timings) };
    let hactive = u16::from_le(t.hactive).wrapping_add(1);
    let vactive = u16::from_le(t.vactive).wrapping_add(1);
    let timing_formula = t.flags & 0x7;

    // TODO: support RB-v2 & RB-v3
    if timing_formula > 1 {
        return core::ptr::null_mut();
    }

    // TODO: support video-optimized refresh rate
    if t.flags & (1 << 4) != 0 {
        edid_dbg!(
            "Fractional vrefresh is not implemented, proceeding with non-video-optimized refresh \
             rate"
        );
    }

    // SAFETY: `dev` is a valid `DrmDevice` per the function's safety contract.
    let mode = unsafe {
        crate::drm_modes_upstream::drm_cvt_mode(
            dev,
            hactive as i32,
            vactive as i32,
            t.vrefresh as i32 + 1,
            timing_formula == 1,
            false,
            false,
        )
    };
    if mode.is_null() {
        return core::ptr::null_mut();
    }

    // TODO: interpret S3D flags
    // SAFETY: `mode` is non-null (checked above) and was returned by `drm_mode_create`.
    unsafe {
        (*mode).r#type = DRM_MODE_TYPE_DRIVER as u8;
        crate::drm_modes_upstream::drm_mode_set_name(mode);
    }

    mode
}

/// Add modes from a DisplayID formula timing block to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `block` must point to a
/// valid `DisplayidBlock`.
// upstream: drm_edid.c add_displayid_formula_modes()
unsafe fn add_displayid_formula_modes(
    connector: *mut DrmConnector,
    block: *const DisplayidBlock,
) -> i32 {
    let formula_block = block as *const DisplayidFormulaTimingBlock;
    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    let type_10 = unsafe { (*block).tag } == DATA_BLOCK_2_TYPE_10_FORMULA_TIMING;
    let mut num_modes = 0;
    // SAFETY: `formula_block` is `block` reinterpreted; the `base.rev` byte is read from the block.
    let timing_size = unsafe { 6 + (((*formula_block).base.rev & 0x70) >> 4) as i32 };

    // extended blocks are not supported yet
    if timing_size != 6 {
        return 0;
    }

    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    if unsafe { (*block).num_bytes as i32 } % timing_size != 0 {
        return 0;
    }

    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    let num_timings = unsafe { (*block).num_bytes as i32 } / timing_size;
    // SAFETY: `formula_block` is `block` reinterpreted; `addr_of!` only computes the `timings`
    // address.
    let timings =
        unsafe { core::ptr::addr_of!((*formula_block).timings) as *const DisplayidFormulaTimings9 };
    for i in 0..num_timings as usize {
        // SAFETY: `connector` is valid; `i < num_timings` entries of this block are addressed.
        let newmode =
            unsafe { drm_mode_displayid_formula((*connector).dev, timings.add(i), type_10) };
        if newmode.is_null() {
            continue;
        }

        // SAFETY: `connector` is valid and `newmode` is non-null (checked above).
        unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, newmode) };
        num_modes += 1;
    }
    num_modes
}

/// Add all DisplayID detailed and formula modes from an EDID to the connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c add_displayid_detailed_modes()
unsafe fn add_displayid_detailed_modes(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
) -> i32 {
    let mut num_modes = 0;

    // SAFETY: all-zero bytes are a valid `DisplayidIter` (plain C-layout struct); initialized
    // below.
    let mut iter: DisplayidIter = unsafe { zeroed() };
    // SAFETY: `iter` is a live local; `drm_edid` is per the function's safety contract.
    unsafe {
        crate::drm_displayid_upstream::displayid_iter_edid_begin(
            drm_edid as *const c_void,
            &mut iter,
        );
    }
    loop {
        // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` above and is still live.
        let block = unsafe { crate::drm_displayid_upstream::__displayid_iter_next(&mut iter) };
        if block.is_null() {
            break;
        }
        // SAFETY: `block` is non-null (checked above) and valid per the function's contract.
        let tag = unsafe { (*block).tag };
        if tag == DATA_BLOCK_TYPE_1_DETAILED_TIMING || tag == DATA_BLOCK_2_TYPE_7_DETAILED_TIMING {
            // SAFETY: `connector` is valid per the function's contract; `block` is non-null and
            // valid.
            num_modes += unsafe { add_displayid_detailed_1_modes(connector, block) };
        } else if tag == DATA_BLOCK_2_TYPE_9_FORMULA_TIMING
            || tag == DATA_BLOCK_2_TYPE_10_FORMULA_TIMING
        {
            // SAFETY: `connector` is valid per the function's contract; `block` is non-null and
            // valid.
            num_modes += unsafe { add_displayid_formula_modes(connector, block) };
        }
    }
    // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` and is still live.
    unsafe { crate::drm_displayid_upstream::displayid_iter_end(&mut iter) };

    num_modes
}

/// Add all supported modes from a `DrmEdid` container to a connector.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `drm_edid` is non-null,
/// it must point to a valid `DrmEdid`.
// upstream: drm_edid.c _drm_edid_connector_add_modes()
unsafe fn _drm_edid_connector_add_modes(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
) -> i32 {
    let mut num_modes = 0;

    if drm_edid.is_null() {
        return 0;
    }

    // EDID spec says modes should be preferred in this order: preferred detailed
    // mode, other detailed modes from base block, detailed modes from extension
    // blocks, CVT 3-byte code modes, standard timing codes, established timing
    // codes, modes inferred from GTF or CVT range information.
    // SAFETY: `connector` is valid and `drm_edid` is non-null and valid (checked above).
    unsafe {
        num_modes += add_detailed_modes(connector, drm_edid);
        num_modes += add_cvt_modes(connector, drm_edid);
        num_modes += add_standard_modes(connector, drm_edid);
        num_modes += add_established_modes(connector, drm_edid);
        num_modes += add_cea_modes(connector, drm_edid);
        num_modes += add_alternate_cea_modes(connector, drm_edid);
        num_modes += add_displayid_detailed_modes(connector, drm_edid);
    }
    // SAFETY: `drm_edid` is non-null (checked above) and its `edid` base block is live.
    if unsafe { (*(*drm_edid).edid).features } & DRM_EDID_FEATURE_CONTINUOUS_FREQ != 0 {
        // SAFETY: `connector` and `drm_edid` are valid (see above).
        num_modes += unsafe { add_inferred_modes(connector, drm_edid) };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe {
        drm_edid_has_internal_quirk(connector, EDID_QUIRK_PREFER_LARGE_60)
            || drm_edid_has_internal_quirk(connector, EDID_QUIRK_PREFER_LARGE_75)
    } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { edid_fixup_preferred(connector) };
    }

    num_modes
}

/// Update connector properties and display info from a `DrmEdid`.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `drm_edid` is non-null,
/// it must point to a valid `DrmEdid`.
// upstream: drm_edid.c _drm_edid_connector_property_update()
unsafe fn _drm_edid_connector_property_update(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
) -> i32 {
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    let dev = unsafe { (*connector).dev };
    let mut ret: i32;

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if !unsafe { (*connector).edid_blob_ptr.is_null() } {
        // SAFETY: `edid_blob_ptr` is non-null (checked above) and points to a live property blob.
        let old_edid = unsafe { (*(*connector).edid_blob_ptr).data as *const u8 };
        // SAFETY: `edid_blob_ptr` is non-null (checked above) and points to a live property blob.
        let old_edid_size = unsafe { (*(*connector).edid_blob_ptr).length };

        // SAFETY: `drm_edid` is valid per the function's contract; `old_edid` is non-null by the
        // short-circuit.
        if !old_edid.is_null()
            && !unsafe { drm_edid_eq(drm_edid, old_edid as *const c_void, old_edid_size) }
        {
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { (*connector).epoch_counter += 1 };
            edid_dbg!(
                "{} EDID changed, epoch counter {}",
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { connector_tag(connector) },
                // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
                unsafe { (*connector).epoch_counter }
            );
        }
    }

    let (size, data) = if drm_edid.is_null() {
        (0, core::ptr::null())
    } else {
        // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's contract.
        unsafe { ((*drm_edid).size, (*drm_edid).edid as *const c_void) }
    };
    // SAFETY: `connector` is valid per the function's contract; `dev` is its device field.
    ret = unsafe {
        crate::drm_property_upstream::drm_property_replace_global_blob(
            dev,
            core::ptr::addr_of_mut!((*connector).edid_blob_ptr),
            size,
            data,
            core::ptr::addr_of_mut!((*connector).base),
            (*dev).mode_config.edid_property,
        )
    };
    if ret != 0 {
        edid_dbg!(
            "{} EDID property update failed ({})",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            ret
        );
        return ret;
    }

    // SAFETY: `connector` is valid per the function's contract; `dev` is its device field.
    ret = unsafe {
        crate::drm_mode_object_upstream::drm_object_property_set_value(
            core::ptr::addr_of_mut!((*connector).base),
            (*dev).mode_config.non_desktop_property,
            (*connector).display_info.non_desktop as u64,
        )
    };
    if ret != 0 {
        edid_dbg!(
            "{} Non-desktop property update failed ({})",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            ret
        );
        return ret;
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    ret = unsafe { crate::drm_connector_upstream::drm_connector_set_tile_property(connector) };
    if ret != 0 {
        edid_dbg!(
            "{} Tile property update failed ({})",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            ret
        );
        return ret;
    }

    ret
}

/// For sysfs edid show implementation.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `buf` must point to at
/// least `count` writable bytes.
// upstream: drm_edid.c drm_edid_connector_property_show()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_connector_property_show(
    connector: *mut DrmConnector,
    buf: *mut c_char,
    off: i64,
    count: usize,
) -> isize {
    let mut ret: isize = 0;

    // SAFETY: `connector` is valid per the function's contract; `connector.dev` is its owning
    // device.
    unsafe {
        drm_kapi::mutex::mutex_lock(core::ptr::addr_of_mut!(
            (*(*connector).dev).mode_config.mutex
        ));
    }

    'unlock: {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        if unsafe { (*connector).edid_blob_ptr.is_null() } {
            break 'unlock;
        }

        // SAFETY: `edid_blob_ptr` is non-null (checked above) and points to a live property blob.
        let edid = unsafe { (*(*connector).edid_blob_ptr).data as *const u8 };
        // SAFETY: `edid_blob_ptr` is non-null (checked above) and points to a live property blob.
        let size = unsafe { (*(*connector).edid_blob_ptr).length as i64 };
        if edid.is_null() {
            break 'unlock;
        }

        if off < 0 || off >= size {
            break 'unlock;
        }

        let mut count = count as i64;
        if off + count > size {
            count = size - off;
        }

        // SAFETY: `buf` is valid for `count` writable bytes (function contract), and `count` is
        // clamped so `0 <= off < off + count <= size` keeps the source range inside the blob.
        unsafe {
            core::ptr::copy_nonoverlapping(
                edid.add(off as usize),
                buf.cast::<u8>(),
                count as usize,
            );
        }

        ret = count as isize;
    }

    // SAFETY: `connector` is valid per the function's contract; `connector.dev` is its owning
    // device.
    unsafe {
        drm_kapi::mutex::mutex_unlock(core::ptr::addr_of_mut!(
            (*(*connector).dev).mode_config.mutex
        ));
    }

    ret
}

/// Add modes from the EDID property into the connector probed modes list,
/// after drm_edid_connector_update() has refreshed the EDID property.
///
/// Return: The number of modes added, or 0 if we couldn't find any.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` whose `probed_modes`
/// list is initialized and ready for mode insertion.
// upstream: drm_edid.c drm_edid_connector_add_modes()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_connector_add_modes(connector: *mut DrmConnector) -> i32 {
    let mut drm_edid: *const DrmEdid = core::ptr::null();

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if !unsafe { (*connector).edid_blob_ptr.is_null() } {
        // SAFETY: `edid_blob_ptr` is non-null (checked above) and points to a live property blob.
        drm_edid = unsafe {
            drm_edid_alloc(
                (*(*connector).edid_blob_ptr).data as *const c_void,
                (*(*connector).edid_blob_ptr).length,
            )
        };
    }

    // SAFETY: `connector` is valid; `drm_edid` is null or the allocation made above.
    let count = unsafe { _drm_edid_connector_add_modes(connector, drm_edid) };

    // SAFETY: `drm_edid` is null or the allocation from `drm_edid_alloc` above, freed exactly once
    // here.
    unsafe { drm_edid_free(drm_edid) };

    count
}

/// Update the connector display info, ELD, HDR metadata, relevant properties,
/// etc. from the passed in EDID. If EDID is NULL, reset the information.
///
/// Must be called before calling drm_edid_connector_add_modes().
///
/// Return: 0 on success, negative error on errors.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `drm_edid` is non-null,
/// it must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_edid_connector_update()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_connector_update(
    connector: *mut DrmConnector,
    drm_edid: *const DrmEdid,
) -> i32 {
    // SAFETY: `connector` is valid and `drm_edid` is per the function's safety contract.
    unsafe { update_display_info(connector, drm_edid) };

    // SAFETY: `connector` is valid and `drm_edid` is per the function's safety contract.
    unsafe { _drm_update_tile_info(connector, drm_edid) };

    // SAFETY: `connector` is valid and `drm_edid` is per the function's safety contract.
    unsafe { _drm_edid_connector_property_update(connector, drm_edid) }
}

/// Deprecated: use drm_edid_connector_update() instead.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `edid` is non-null,
/// it must point to at least 128 bytes of initialized EDID base block memory.
// upstream: drm_edid.c drm_connector_update_edid_property()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_connector_update_edid_property(
    connector: *mut DrmConnector,
    edid: *const Edid,
) -> i32 {
    // SAFETY: all-zero bytes are a valid `DrmEdid` (plain C-layout struct); initialized by
    // `drm_edid_legacy_init`.
    let mut drm_edid: DrmEdid = unsafe { zeroed() };

    // SAFETY: `connector` is valid; `edid` is per the function's contract (may be null).
    unsafe { drm_edid_connector_update(connector, drm_edid_legacy_init(&mut drm_edid, edid)) }
}

/// Deprecated: use drm_edid_connector_add_modes() instead.
///
/// Add the specified modes to the connector's mode list. Also fills out the
/// &drm_display_info structure and ELD in @connector with any information which
/// can be derived from the edid.
///
/// Return: The number of modes added or 0 if we couldn't find any.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. If `edid` is non-null,
/// it must point to at least 128 bytes of initialized EDID base block memory.
// upstream: drm_edid.c drm_add_edid_modes()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_add_edid_modes(
    connector: *mut DrmConnector,
    mut edid: *mut Edid,
) -> i32 {
    // SAFETY: all-zero bytes are a valid `DrmEdid`; `drm_edid_legacy_init` initializes it.
    let mut _drm_edid: DrmEdid = unsafe { zeroed() };

    // SAFETY: `edid` is valid per the function's contract when non-null (short-circuit above).
    if !edid.is_null() && !unsafe { drm_edid_is_valid(edid) } {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        edid_warn!("{} EDID invalid.", unsafe { connector_tag(connector) });
        edid = core::ptr::null_mut();
    }

    // SAFETY: `_drm_edid` is a live local; `edid` is per the function's contract.
    let drm_edid = unsafe { drm_edid_legacy_init(&mut _drm_edid, edid) };

    // SAFETY: `connector` is valid and `drm_edid` is per the function's safety contract.
    unsafe { update_display_info(connector, drm_edid) };

    // SAFETY: `connector` is valid and `drm_edid` is per the function's safety contract.
    unsafe { _drm_edid_connector_add_modes(connector, drm_edid) }
}

/// Add the specified modes to the connector's mode list. Only when the
/// hdisplay/vdisplay is not beyond the given limit, it will be added.
///
/// Return: The number of modes added or 0 if we couldn't find any.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector` with an initialized `dev`.
// upstream: drm_edid.c drm_add_modes_noedid()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_add_modes_noedid(
    connector: *mut DrmConnector,
    hdisplay: u32,
    vdisplay: u32,
) -> i32 {
    let mut num_modes = 0;
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    let dev = unsafe { (*connector).dev };

    for t in DRM_DMT_MODES.iter() {
        let ptr = mode_from_tpl(t);

        if hdisplay != 0 && vdisplay != 0 {
            // Only when two are valid, they will be used to check whether the mode
            // should be added to the mode list of the connector.
            if ptr.hdisplay as u32 > hdisplay || ptr.vdisplay as u32 > vdisplay {
                continue;
            }
        }
        // SAFETY: `&ptr` is a live local display mode.
        if unsafe { crate::drm_modes_upstream::drm_mode_vrefresh(&ptr) } > 61 {
            continue;
        }
        // SAFETY: `dev` is the connector's device and `&ptr` is a live local mode.
        let mode = unsafe { crate::drm_modes_upstream::drm_mode_duplicate(dev, &ptr) };
        if !mode.is_null() {
            // SAFETY: `connector` is valid and `mode` is non-null (checked above).
            unsafe { crate::drm_modes_upstream::drm_mode_probed_add(connector, mode) };
            num_modes += 1;
        }
    }
    num_modes
}

/// Check whether connector display info indicates an HDMI 2.0+ sink.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// upstream: drm_edid.c is_hdmi2_sink()
unsafe fn is_hdmi2_sink(connector: *const DrmConnector) -> bool {
    // FIXME: sil-sii8620 doesn't have a connector around when we need one, so we
    // have to be prepared for a NULL connector.
    if connector.is_null() {
        return true;
    }

    // SAFETY: `connector` is non-null (checked above) and valid per the function's contract.
    unsafe {
        (*connector).display_info.hdmi.scdc.supported
            || (*connector).display_info.color_formats & bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR420) != 0
    }
}

/// Determine the HDMI VIC for a display mode.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `mode` must point to a
/// valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_mode_hdmi_vic()
unsafe fn drm_mode_hdmi_vic(connector: *const DrmConnector, mode: *const DrmDisplayMode) -> u8 {
    let has_hdmi_infoframe = if connector.is_null() {
        false
    } else {
        // SAFETY: `connector` is non-null in this branch and valid per the function's contract.
        unsafe { (*connector).display_info.has_hdmi_infoframe }
    };

    if !has_hdmi_infoframe {
        return 0;
    }

    // No HDMI VIC when signalling 3D video format.
    // SAFETY: `mode` is valid per the function's safety contract.
    if unsafe { (*mode).flags } & DRM_MODE_FLAG_3D_MASK != 0 {
        return 0;
    }

    // SAFETY: `mode` is valid per the function's safety contract.
    unsafe { drm_match_hdmi_mode(mode) }
}

/// Determine the CEA VIC for a display mode.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `mode` must point to a
/// valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_mode_cea_vic()
unsafe fn drm_mode_cea_vic(connector: *const DrmConnector, mode: *const DrmDisplayMode) -> u8 {
    // HDMI spec says if a mode is found in HDMI 1.4b 4K modes we should send its
    // VIC in vendor infoframes, else send the VIC in AVI infoframes.
    // SAFETY: `connector` and `mode` are per the function's safety contract.
    if unsafe { drm_mode_hdmi_vic(connector, mode) } != 0 {
        return 0;
    }

    // SAFETY: `mode` is valid per the function's safety contract.
    unsafe { drm_match_cea_mode(mode) }
}

/// Select the appropriate VIC for an HDMI AVI infoframe.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`.
// Avoid sending VICs defined in HDMI 2.0 in AVI infoframes to sinks that conform
// to HDMI 1.4. HDMI 1.4 (CTA-861-D) VIC range: [1..64]; HDMI 2.0 (CTA-861-F) VIC
// range: [1..107]. If the sink lists the VIC in CTA VDB, assume it's fine.
// upstream: drm_edid.c vic_for_avi_infoframe()
unsafe fn vic_for_avi_infoframe(connector: *const DrmConnector, vic: u8) -> u8 {
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { !is_hdmi2_sink(connector) && vic > 64 && !cta_vdb_has_vic(connector, vic) } {
        return 0;
    }

    vic
}

// upstream: drivers/video/hdmi.c (implemented by the sibling HDMI-infoframe module)
// SAFETY: Foreign symbols declared here match the C ABI and prototypes in Linux
// drivers/video/hdmi.c. Pointers passed to these functions are validated by callers.
unsafe extern "C" {
    fn hdmi_avi_infoframe_init(frame: *mut HdmiAviInfoframe);
    fn hdmi_vendor_infoframe_init(frame: *mut HdmiVendorInfoframe) -> i32;
}

/// Fill an HDMI AVI infoframe with data from a DRM display mode.
///
/// Return: 0 on success or a negative error code on failure.
///
/// # Safety
///
/// `frame` must point to unaliased writable `HdmiAviInfoframe` storage.
/// `mode` must point to a valid `DrmDisplayMode`. If `connector` is non-null,
/// it must point to a valid `DrmConnector`.
// upstream: drm_edid.c drm_hdmi_avi_infoframe_from_display_mode()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_hdmi_avi_infoframe_from_display_mode(
    frame: *mut HdmiAviInfoframe,
    connector: *const DrmConnector,
    mode: *const DrmDisplayMode,
) -> i32 {
    if frame.is_null() || mode.is_null() {
        return -EINVAL;
    }

    // SAFETY: `frame` is non-null (checked above) and unaliased writable per the function's
    // contract.
    unsafe { hdmi_avi_infoframe_init(frame) };

    // SAFETY: `mode` is non-null (checked above) and valid per the function's contract.
    if unsafe { (*mode).flags } & DRM_MODE_FLAG_DBLCLK != 0 {
        // SAFETY: `frame` is non-null (checked above) and writable per the function's contract.
        unsafe { (*frame).pixel_repeat = 1 };
    }

    // SAFETY: `connector` and `mode` are per the function's safety contract.
    let vic = unsafe { drm_mode_cea_vic(connector, mode) };
    // SAFETY: `connector` and `mode` are per the function's safety contract.
    let hdmi_vic = unsafe { drm_mode_hdmi_vic(connector, mode) };

    // SAFETY: `frame` is non-null (checked above) and writable per the function's contract.
    unsafe { (*frame).picture_aspect = HDMI_PICTURE_ASPECT_NONE };

    // As some drivers don't support atomic, we can't use connector state. So
    // just initialize the frame with default values, as the other properties do.
    // SAFETY: `frame` is non-null (checked above) and writable per the function's contract.
    unsafe {
        (*frame).content_type = HDMI_CONTENT_TYPE_GRAPHICS;
        (*frame).itc = false;
    }

    // Populate picture aspect ratio from either user input (if specified) or
    // from the CEA/HDMI mode lists.
    // SAFETY: `mode` is valid per the function's safety contract.
    let mut picture_aspect = unsafe { (*mode).picture_aspect_ratio };
    if picture_aspect == HDMI_PICTURE_ASPECT_NONE {
        if vic != 0 {
            picture_aspect = drm_get_cea_aspect_ratio(vic);
        } else if hdmi_vic != 0 {
            picture_aspect = drm_get_hdmi_aspect_ratio(hdmi_vic);
        }
    }

    // The infoframe can't convey anything but none, 4:3 and 16:9, so if the user
    // has asked for anything else we can only satisfy it by specifying the right VIC.
    if picture_aspect > HDMI_PICTURE_ASPECT_16_9 {
        if vic != 0 {
            if picture_aspect != drm_get_cea_aspect_ratio(vic) {
                return -EINVAL;
            }
        } else if hdmi_vic != 0 {
            if picture_aspect != drm_get_hdmi_aspect_ratio(hdmi_vic) {
                return -EINVAL;
            }
        } else {
            return -EINVAL;
        }

        picture_aspect = HDMI_PICTURE_ASPECT_NONE;
    }

    // SAFETY: `frame` is non-null (checked above) and writable per the function's contract.
    unsafe {
        (*frame).video_code = vic_for_avi_infoframe(connector, vic);
        (*frame).picture_aspect = picture_aspect;
        (*frame).active_aspect = HDMI_ACTIVE_ASPECT_PICTURE;
        (*frame).scan_mode = HDMI_SCAN_MODE_UNDERSCAN;
    }

    0
}

/// Fill the HDMI AVI infoframe quantization range information.
///
/// # Safety
///
/// `frame` must point to an initialized `HdmiAviInfoframe`. `mode` must
/// point to a valid `DrmDisplayMode`. `connector` must point to a valid
/// `DrmConnector`.
// upstream: drm_edid.c drm_hdmi_avi_infoframe_quant_range()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_hdmi_avi_infoframe_quant_range(
    frame: *mut HdmiAviInfoframe,
    connector: *const DrmConnector,
    mode: *const DrmDisplayMode,
    rgb_quant_range: HdmiQuantizationRange,
) {
    // SAFETY: `connector` is a valid DrmConnector per the function's safety contract.
    let info = unsafe { &(*connector).display_info };

    // CEA-861: a Source shall not send a non-zero Q value that does not correspond
    // to the default RGB Quantization Range for the transmitted Picture unless the
    // Sink indicates support for the Q bit in a Video Capabilities Data Block.
    // HDMI 2.0 recommends sending non-zero Q when it does match the default RGB
    // quantization range for the mode, even when QS=0.
    // SAFETY: `mode` is valid per the function's safety contract.
    if info.rgb_quant_range_selectable
        || rgb_quant_range == unsafe { drm_default_rgb_quant_range(mode) }
    {
        // SAFETY: `frame` is writable per the function's safety contract.
        unsafe { (*frame).quantization_range = rgb_quant_range };
    } else {
        // SAFETY: `frame` is writable per the function's safety contract.
        unsafe { (*frame).quantization_range = HDMI_QUANTIZATION_RANGE_DEFAULT };
    }

    // CEA-861-F: the YQ-field is set to match the RGB quantization range being
    // transmitted. Some sinks get confused by a non-zero YQ with RGB, so non-zero
    // YQ is limited to HDMI 2.0 sinks only, as HDMI 2.0 is based on CEA-861-F.
    // SAFETY: `connector` may be null; `is_hdmi2_sink` handles that case.
    if unsafe { !is_hdmi2_sink(connector) } || rgb_quant_range == HDMI_QUANTIZATION_RANGE_LIMITED {
        // SAFETY: `frame` is writable per the function's safety contract.
        unsafe { (*frame).ycc_quantization_range = HDMI_YCC_QUANTIZATION_RANGE_LIMITED };
    } else {
        // SAFETY: `frame` is writable per the function's safety contract.
        unsafe { (*frame).ycc_quantization_range = HDMI_YCC_QUANTIZATION_RANGE_FULL };
    }
}

/// Determine the HDMI 3D structure for a stereo display mode.
///
/// # Safety
///
/// `mode` must point to a valid `DrmDisplayMode`.
// upstream: drm_edid.c s3d_structure_from_display_mode()
unsafe fn s3d_structure_from_display_mode(mode: *const DrmDisplayMode) -> Hdmi3dStructure {
    // SAFETY: `mode` is valid per the function's safety contract.
    let layout = unsafe { (*mode).flags } & DRM_MODE_FLAG_3D_MASK;

    match layout {
        DRM_MODE_FLAG_3D_FRAME_PACKING => HDMI_3D_STRUCTURE_FRAME_PACKING,
        DRM_MODE_FLAG_3D_FIELD_ALTERNATIVE => HDMI_3D_STRUCTURE_FIELD_ALTERNATIVE,
        DRM_MODE_FLAG_3D_LINE_ALTERNATIVE => HDMI_3D_STRUCTURE_LINE_ALTERNATIVE,
        DRM_MODE_FLAG_3D_SIDE_BY_SIDE_FULL => HDMI_3D_STRUCTURE_SIDE_BY_SIDE_FULL,
        DRM_MODE_FLAG_3D_L_DEPTH => HDMI_3D_STRUCTURE_L_DEPTH,
        DRM_MODE_FLAG_3D_L_DEPTH_GFX_GFX_DEPTH => HDMI_3D_STRUCTURE_L_DEPTH_GFX_GFX_DEPTH,
        DRM_MODE_FLAG_3D_TOP_AND_BOTTOM => HDMI_3D_STRUCTURE_TOP_AND_BOTTOM,
        DRM_MODE_FLAG_3D_SIDE_BY_SIDE_HALF => HDMI_3D_STRUCTURE_SIDE_BY_SIDE_HALF,
        _ => HDMI_3D_STRUCTURE_INVALID,
    }
}

/// Fill an HDMI infoframe with data from a DRM display mode. Only 4k or
/// stereoscopic 3D modes need a vendor infoframe, so other modes return -EINVAL,
/// which can be safely ignored.
///
/// Return: 0 on success or a negative error code on failure.
///
/// # Safety
///
/// `frame` must point to unaliased writable `HdmiVendorInfoframe` storage.
/// `connector` must point to a valid `DrmConnector`. `mode` must point to a
/// valid `DrmDisplayMode`.
// upstream: drm_edid.c drm_hdmi_vendor_infoframe_from_display_mode()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_hdmi_vendor_infoframe_from_display_mode(
    frame: *mut HdmiVendorInfoframe,
    connector: *const DrmConnector,
    mode: *const DrmDisplayMode,
) -> i32 {
    // FIXME: sil-sii8620 doesn't have a connector around when we need one, so we
    // have to be prepared for a NULL connector.
    let has_hdmi_infoframe = if connector.is_null() {
        false
    } else {
        // SAFETY: `connector` is non-null in this branch and valid per the function's contract.
        unsafe { (*connector).display_info.has_hdmi_infoframe }
    };

    if frame.is_null() || mode.is_null() {
        return -EINVAL;
    }

    if !has_hdmi_infoframe {
        return -EINVAL;
    }

    // SAFETY: `frame` is non-null (checked above) and writable per the function's contract.
    let err = unsafe { hdmi_vendor_infoframe_init(frame) };
    if err < 0 {
        return err;
    }

    // Even if it's not absolutely necessary to send the infoframe (vic==0 and
    // s3d_struct==0) we still send it if the sink can handle it, as suggested by
    // HDMI 2.0 Appendix F: some sinks don't switch from 3D to 2D on a stop.
    // SAFETY: `frame` is non-null (checked above); `mode` and `connector` are per the function's contract.
    unsafe {
        (*frame).vic = drm_mode_hdmi_vic(connector, mode);
        (*frame).s3d_struct = s3d_structure_from_display_mode(mode);
    }

    0
}

// upstream: drm_displayid_internal.h DATA_BLOCK_TILED_DISPLAY / DATA_BLOCK_2_TILED_DISPLAY_TOPOLOGY
const DATA_BLOCK_TILED_DISPLAY: u8 = 0x12;
const DATA_BLOCK_2_TILED_DISPLAY_TOPOLOGY: u8 = 0x28;

/// Parse a DisplayID tiled display topology block into connector tile info.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `block` must point to a
/// valid DisplayID tiled display block.
// upstream: drm_edid.c drm_parse_tiled_block()
unsafe fn drm_parse_tiled_block(connector: *mut DrmConnector, block: *const DisplayidBlock) {
    let tile = block as *const DisplayidTiledBlock;

    // tiled block payload per spec: cap 1 + topo 3 + size 4 + bezel 5 + id 9 = 22
    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    if unsafe { (*block).num_bytes } < 22 {
        edid_dbg!(
            "{} Unexpected tiled block size {}",
            // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
            unsafe { connector_tag(connector) },
            // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
            unsafe { (*block).num_bytes }
        );
        return;
    }

    // SAFETY: `tile` is `block` reinterpreted; the block length was checked above (>= 22).
    let ts = unsafe { (*tile).tile_size };
    // SAFETY: `tile` is `block` reinterpreted; the block length was checked above (>= 22).
    let topo = unsafe { (*tile).topo };
    let w = ts[0] as u16 | ((ts[1] as u16) << 8);
    let h = ts[2] as u16 | ((ts[3] as u16) << 8);

    let num_v_tile = (topo[0] & 0xf) | (topo[2] & 0x30);
    let num_h_tile = (topo[0] >> 4) | ((topo[2] >> 2) & 0x30);
    let tile_v_loc = (topo[1] & 0xf) | ((topo[2] & 0x3) << 4);
    let tile_h_loc = (topo[1] >> 4) | (((topo[2] >> 2) & 0x3) << 4);

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    unsafe { (*connector).has_tile = true };
    // SAFETY: `tile` is `block` reinterpreted; the block length was checked above (>= 22).
    if unsafe { (*tile).tile_cap } & 0x80 != 0 {
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_is_single_monitor = true };
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    unsafe {
        (*connector).num_h_tile = num_h_tile + 1;
        (*connector).num_v_tile = num_v_tile + 1;
        (*connector).tile_h_loc = tile_h_loc;
        (*connector).tile_v_loc = tile_v_loc;
        (*connector).tile_h_size = w + 1;
        (*connector).tile_v_size = h + 1;
    }

    // SAFETY: `tile` is `block` reinterpreted; the block length was checked above (>= 22).
    let tid = unsafe { (*tile).topology_id };
    edid_dbg!(
        "{} tile cap 0x{:x}, size {}x{}, num tiles {}x{}, location {}x{}, vend {}{}{}",
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { connector_tag(connector) },
        // SAFETY: `tile` is `block` reinterpreted; the block length was checked above (>= 22).
        unsafe { (*tile).tile_cap },
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_h_size },
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_v_size },
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).num_h_tile },
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).num_v_tile },
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_h_loc },
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_v_loc },
        tid[0] as char,
        tid[1] as char,
        tid[2] as char
    );

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    let dev = unsafe { (*connector).dev };
    // SAFETY: `dev` is the connector's device and `tid` is a live local ID array.
    let mut tg =
        unsafe { crate::drm_connector_upstream::drm_mode_get_tile_group(dev, tid.as_ptr()) };
    if tg.is_null() {
        // SAFETY: `dev` is the connector's device and `tid` is a live local ID array.
        tg =
            unsafe { crate::drm_connector_upstream::drm_mode_create_tile_group(dev, tid.as_ptr()) };
    }
    if tg.is_null() {
        return;
    }

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { (*connector).tile_group } != tg {
        // If we haven't got a pointer, take the reference, drop ref to old tile group.
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        if !unsafe { (*connector).tile_group.is_null() } {
            // SAFETY: `connector` is valid and its `tile_group` is non-null (checked above).
            unsafe {
                crate::drm_connector_upstream::drm_mode_put_tile_group(
                    dev,
                    (*connector).tile_group,
                );
            }
        }
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_group = tg };
    } else {
        // If same tile group, then release the ref we just took.
        // SAFETY: `dev` is the connector's device and `tg` is the live tile group taken above.
        unsafe { crate::drm_connector_upstream::drm_mode_put_tile_group(dev, tg) };
    }
}

/// Check whether a DisplayID block is a tiled display topology block.
///
/// # Safety
///
/// `iter` must point to a valid `DisplayidIter`. `block` must point to a
/// valid `DisplayidBlock`.
// upstream: drm_edid.c displayid_is_tiled_block()
unsafe fn displayid_is_tiled_block(
    iter: *const DisplayidIter,
    block: *const DisplayidBlock,
) -> bool {
    // SAFETY: `iter` is a valid `DisplayidIter` per the function's safety contract.
    let version = unsafe { crate::drm_displayid_upstream::displayid_version(iter) };
    // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
    (version < DISPLAY_ID_STRUCTURE_VER_20 && unsafe { (*block).tag } == DATA_BLOCK_TILED_DISPLAY)
        || (version == DISPLAY_ID_STRUCTURE_VER_20
            // SAFETY: `block` is a valid `DisplayidBlock` per the function's safety contract.
            && unsafe { (*block).tag } == DATA_BLOCK_2_TILED_DISPLAY_TOPOLOGY)
}

/// Update connector display tile info from DisplayID blocks in an EDID.
///
/// # Safety
///
/// `connector` must point to a valid `DrmConnector`. `drm_edid` must point to
/// a valid `DrmEdid`.
// upstream: drm_edid.c _drm_update_tile_info()
unsafe fn _drm_update_tile_info(connector: *mut DrmConnector, drm_edid: *const DrmEdid) {
    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    unsafe { (*connector).has_tile = false };

    // SAFETY: all-zero bytes are a valid `DisplayidIter` (plain C-layout struct); initialized below.
    let mut iter: DisplayidIter = unsafe { zeroed() };
    // SAFETY: `iter` is a live local; `drm_edid` is per the function's safety contract.
    unsafe {
        crate::drm_displayid_upstream::displayid_iter_edid_begin(
            drm_edid as *const c_void,
            &mut iter,
        );
    }
    loop {
        // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` above and is still live.
        let block = unsafe { crate::drm_displayid_upstream::__displayid_iter_next(&mut iter) };
        if block.is_null() {
            break;
        }
        // SAFETY: `block` is non-null (checked above) and valid per the function's contract.
        if unsafe { displayid_is_tiled_block(&iter, block) } {
            // SAFETY: `connector` is valid and `block` is a non-null tiled block (checked above).
            unsafe { drm_parse_tiled_block(connector, block) };
        }
    }
    // SAFETY: `iter` was initialized by `displayid_iter_edid_begin` and is still live.
    unsafe { crate::drm_displayid_upstream::displayid_iter_end(&mut iter) };

    // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
    if unsafe { !(*connector).has_tile && !(*connector).tile_group.is_null() } {
        // SAFETY: `connector` is valid and its `tile_group` is non-null (checked above).
        unsafe {
            crate::drm_connector_upstream::drm_mode_put_tile_group(
                (*connector).dev,
                (*connector).tile_group,
            );
        }
        // SAFETY: `connector` is a valid `DrmConnector` per the function's safety contract.
        unsafe { (*connector).tile_group = core::ptr::null_mut() };
    }
}

/// Return true if input is digital.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_edid_is_digital()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_is_digital(drm_edid: *const DrmEdid) -> bool {
    !drm_edid.is_null()
        // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's contract.
        && !unsafe { (*drm_edid).edid.is_null() }
        // SAFETY: `drm_edid` is valid and its `edid` is non-null (checked just above).
        && unsafe { (*(*drm_edid).edid).input } & DRM_EDID_INPUT_DIGITAL != 0
}

/// Sanity check an EDID record: cross check block count against allocated size
/// and checksum the blocks.
///
/// Return: True if the EDID data is valid, false otherwise.
///
/// # Safety
///
/// If `drm_edid` is non-null, it must point to a valid `DrmEdid`.
// upstream: drm_edid.c drm_edid_valid()
#[unsafe(no_mangle)]
pub unsafe extern "C" fn drm_edid_valid(drm_edid: *const DrmEdid) -> bool {
    if drm_edid.is_null() {
        return false;
    }

    // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's contract.
    if unsafe { edid_size_by_blocks(__drm_edid_block_count(drm_edid)) as usize != (*drm_edid).size }
    {
        return false;
    }

    // SAFETY: `drm_edid` is non-null (checked above) and valid per the function's contract.
    for i in 0..unsafe { drm_edid_block_count(drm_edid) } {
        // SAFETY: `drm_edid` is valid and `i` is below the count from `drm_edid_block_count`.
        let block = unsafe { drm_edid_block_data(drm_edid, i) };

        // SAFETY: `block` is the block `drm_edid_block_data` returned for index `i`.
        if !unsafe { edid_block_valid(block, i == 0) } {
            return false;
        }
    }

    true
}

// upstream: include/drm/drm_edid.h detailed-timing / EDID descriptor tags
/// Descriptor tag for established timings III.
pub const EDID_DETAIL_EST_TIMINGS: u8 = 0xf7;
/// Descriptor tag for CVT 3-byte timing codes.
pub const EDID_DETAIL_CVT_3BYTE: u8 = 0xf8;
/// Descriptor tag for color management data.
pub const EDID_DETAIL_COLOR_MGMT_DATA: u8 = 0xf9;
/// Descriptor tag for standard timing identifiers.
pub const EDID_DETAIL_STD_MODES: u8 = 0xfa;
/// Descriptor tag for color point data.
pub const EDID_DETAIL_MONITOR_CPDATA: u8 = 0xfb;
/// Descriptor tag for the monitor name string.
pub const EDID_DETAIL_MONITOR_NAME: u8 = 0xfc;
/// Descriptor tag for monitor range limits.
pub const EDID_DETAIL_MONITOR_RANGE: u8 = 0xfd;
/// Descriptor tag for an ASCII monitor string.
pub const EDID_DETAIL_MONITOR_STRING: u8 = 0xfe;
/// Descriptor tag for the monitor serial number string.
pub const EDID_DETAIL_MONITOR_SERIAL: u8 = 0xff;
/// Detailed-timing flag bit indicating positive horizontal sync.
pub const DRM_EDID_PT_HSYNC_POSITIVE: u8 = 1 << 1;
/// Detailed-timing flag bit indicating positive vertical sync.
pub const DRM_EDID_PT_VSYNC_POSITIVE: u8 = 1 << 2;
/// Detailed-timing flag bits indicating separate sync.
pub const DRM_EDID_PT_SEPARATE_SYNC: u8 = 3 << 3;
/// Detailed-timing flag bit indicating stereo mode.
pub const DRM_EDID_PT_STEREO: u8 = 1 << 5;
/// Detailed-timing flag bit indicating an interlaced mode.
pub const DRM_EDID_PT_INTERLACED: u8 = 1 << 7;
/// Bit shift of the standard-timing aspect-ratio field.
pub const EDID_TIMING_ASPECT_SHIFT: u32 = 6;
/// Mask selecting the standard-timing aspect-ratio field.
pub const EDID_TIMING_ASPECT_MASK: u32 = 0x3 << 6;
/// Bit shift of the standard-timing vertical-refresh field.
pub const EDID_TIMING_VFREQ_SHIFT: u32 = 0;
/// Mask selecting the standard-timing vertical-refresh field.
pub const EDID_TIMING_VFREQ_MASK: u32 = 0x3f;
/// EDID input-byte bit indicating a digital display input.
pub const DRM_EDID_INPUT_DIGITAL: u8 = 1 << 7;

// ---------------------------------------------------------------------------
// Host unit tests (B1d). Every EDID fixture is built in code by the helpers in
// this module from explicit timing and data-block values, so the test data is
// original to this repository.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::{boxed::Box, vec::Vec};
    use core::{
        ffi::c_void,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use drm_kapi::{
        i2c::{I2C_FUNC_I2C, I2cAdapter, I2cAlgorithm, I2cMsg},
        list::init_list_head,
        mutex::mutex_init,
    };

    use super::*;
    use crate::test_support::TestDrm;

    /// CEA-861 1920x1080@60 detailed timing (VIC 16), from its timing values:
    /// clock in kHz, [hact, hblank, hso, hsw, vact, vblank, vso, vsw], flags.
    fn dtd(clock_khz: u32, t: [u16; 8], flags: u8) -> [u8; 18] {
        let [hact, hblank, hso, hsw, vact, vblank, vso, vsw] = t;
        let pc = (clock_khz / 10) as u16;
        let mut d = [0u8; 18];
        d[0] = pc as u8;
        d[1] = (pc >> 8) as u8;
        d[2] = hact as u8;
        d[3] = hblank as u8;
        d[4] = (((hact >> 8) as u8) << 4) | ((hblank >> 8) as u8 & 0xf);
        d[5] = vact as u8;
        d[6] = vblank as u8;
        d[7] = (((vact >> 8) as u8) << 4) | ((vblank >> 8) as u8 & 0xf);
        d[8] = hso as u8;
        d[9] = hsw as u8;
        d[10] = (((vso & 0xf) as u8) << 4) | ((vsw & 0xf) as u8);
        d[11] = (((hso >> 8) as u8 & 3) << 6)
            | (((hsw >> 8) as u8 & 3) << 4)
            | ((((vso >> 4) as u8) & 3) << 2)
            | (((vsw >> 4) as u8) & 3);
        d[17] = flags;
        d
    }

    /// The 1080p60 DTD used by every fixture (148.5 MHz, positive syncs).
    fn dtd_1080p() -> [u8; 18] {
        dtd(148_500, [1920, 280, 88, 44, 1080, 45, 4, 5], 0x1e)
    }

    /// 128-byte base block: a digital 1080p DTD, a monitor name, a range
    /// descriptor, a dummy descriptor and no extensions (checksum fixed).
    fn edid_dvi_1080p() -> Vec<u8> {
        let mut b = alloc::vec![0u8; 128];
        b[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        // Manufacturer "DEL" (not in the quirk table), product 0x0001.
        b[8] = 0x10;
        b[9] = 0xac;
        b[10] = 0x01;
        b[11] = 0x00;
        b[16] = 1; // week
        b[17] = 33; // year 2023
        b[18] = 1; // EDID 1.3
        b[19] = 3;
        b[20] = 0x81; // digital input
        b[21] = 0xa0; // 160 cm x 90 cm
        b[22] = 0x5a;
        b[23] = 0x78; // gamma 2.2
        b[24] = 0x0a; // preferred timing, RGB
        for x in &mut b[38..54] {
            *x = 0x01; // unused standard timings
        }
        b[54..72].copy_from_slice(&dtd_1080p());
        // Monitor name descriptor "Test EDID".
        b[72..77].copy_from_slice(&[0x00, 0x00, 0x00, 0xfc, 0x00]);
        b[77..90].copy_from_slice(b"Test EDID\n   ");
        // Range descriptor: 50-70 Hz vertical, 30-70 kHz horizontal, 150 MHz,
        // no GTF secondary curve.
        b[90..108].copy_from_slice(&[
            0x00, 0x00, 0x00, 0xfd, 0x00, 0x32, 0x46, 0x1e, 0x46, 0x0f, 0x00, 0x0a, 0x20, 0x20,
            0x20, 0x20, 0x20, 0x20,
        ]);
        b[111] = 0x10; // dummy descriptor tag
        fix_checksum(&mut b);
        b
    }

    /// A CTA-861 extension (revision 3) with an audio block, a VIC 16 video
    /// block, an HDMI VSDB (200 MHz TMDS) and the 1080p DTD.
    fn cta_audio_hdmi_block() -> Vec<u8> {
        let mut e = alloc::vec![0u8; 128];
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(&[0x23, 0x09, 0x07, 0x07]); // Audio: LPCM, 2 channels, 3-byte SAD
        data.extend_from_slice(&[0x41, 0x10]); // Video: VIC 16
        data.extend_from_slice(&[0x67, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x28]); // HDMI VSDB, 40 * 5 MHz
        e[0] = CEA_EXT;
        e[1] = 3;
        e[2] = (4 + data.len()) as u8; // DTD offset
        e[3] = EDID_BASIC_AUDIO;
        e[4..4 + data.len()].copy_from_slice(&data);
        let d = 4 + data.len();
        e[d..d + 18].copy_from_slice(&dtd_1080p());
        fix_checksum(&mut e);
        e
    }

    /// base + CTA extension with a VIC 95 (3840x2160@30) video block, an HDMI
    /// VSDB with a 340 MHz maximum TMDS clock, an HDMI Forum VSDB (SCDC
    /// present, scrambling, 30/36/48-bit deep colour) and a YCbCr 4:2:0
    /// capability map whose bit 0 names the first VDB entry (VIC 95).
    fn edid_hdmi_4k_y420_scdc() -> Vec<u8> {
        let mut v = base_with_extensions(1);
        let mut e = alloc::vec![0u8; 128];
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(&[0x41, 0x5f]); // Video: VIC 95
        data.extend_from_slice(&[0x67, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x78, 0x44]); // HDMI VSDB, 68 * 5 MHz
        data.extend_from_slice(&[
            0x6d, 0xd8, 0x5d, 0xc4, 0x01, 0x44, 0x80, 0x07, 0, 0, 0, 0, 0, 0,
        ]); // HF-VSDB
        data.extend_from_slice(&[0xe2, 0x0f, 0x01]); // YCbCr 4:2:0 capability map
        e[0] = CEA_EXT;
        e[1] = 3;
        e[2] = (4 + data.len()) as u8;
        e[3] = 0;
        e[4..4 + data.len()].copy_from_slice(&data);
        let d = 4 + data.len();
        e[d..d + 18].copy_from_slice(&dtd_1080p());
        fix_checksum(&mut e);
        v.extend_from_slice(&e);
        v
    }

    /// Fix the checksum byte of a 128-byte block so the block sums to 0 mod 256.
    fn fix_checksum(b: &mut [u8]) {
        let sum: u32 = b[..127].iter().map(|&x| x as u32).sum();
        b[127] = ((256 - (sum & 0xff)) & 0xff) as u8;
    }

    /// Base block of the DVI 1080p fixture, with the extension count set.
    fn base_with_extensions(ext_count: u8) -> Vec<u8> {
        let mut base = edid_dvi_1080p();
        base[126] = ext_count;
        fix_checksum(&mut base);
        base
    }

    /// base (1 extension) + CTA audio/HDMI block, 256 bytes.
    fn edid_hdmi_audio() -> Vec<u8> {
        let mut v = base_with_extensions(1);
        v.extend_from_slice(&cta_audio_hdmi_block());
        v
    }

    /// base + DisplayID extension (v1.3) with one Type-1 detailed timing,
    /// 1920x1080@60 at 148.5 MHz. Returns 256 bytes.
    fn edid_displayid_dp() -> Vec<u8> {
        let mut v = base_with_extensions(1);
        let mut ext = alloc::vec![0u8; 128];
        ext[0] = DISPLAYID_EXT;
        ext[1] = 0x13; // DisplayID structure revision 1.3
        ext[2] = 23; // section payload bytes (block header 3 + timing 20)
        ext[3] = 0; // product type
        ext[4] = 0; // extension count
        ext[5] = DATA_BLOCK_TYPE_1_DETAILED_TIMING; // block tag
        ext[6] = 0; // block revision
        ext[7] = 20; // block payload bytes
        let timing: [u8; 20] = [
            0x01, 0x3a, 0x00, // pixel clock: 14850 (10 kHz) - 1
            0x80, // flags: preferred
            0x7f, 0x07, // hactive 1920 - 1
            0x17, 0x01, // hblank 280 - 1
            0x57, 0x80, // hsync offset 88 - 1, positive
            0x2b, 0x00, // hsync width 44 - 1
            0x37, 0x04, // vactive 1080 - 1
            0x2c, 0x00, // vblank 45 - 1
            0x03, 0x80, // vsync offset 4 - 1, positive
            0x04, 0x00, // vsync width 5 - 1
        ];
        ext[8..28].copy_from_slice(&timing);
        // DisplayID section checksum: bytes 1..=28 sum to 0 mod 256.
        let sum: u32 = ext[1..28].iter().map(|&x| x as u32).sum();
        ext[28] = ((256 - (sum & 0xff)) & 0xff) as u8;
        fix_checksum(&mut ext);
        v.extend_from_slice(&ext);
        v
    }

    /// Four-block EDID (base + CTA + two opaque extensions) for the DDC tests.
    fn edid_four_blocks() -> Vec<u8> {
        let mut v = base_with_extensions(3);
        v.extend_from_slice(&cta_audio_hdmi_block());
        for k in 0..2u8 {
            let mut b: Vec<u8> = (0..128)
                .map(|i| (i as u8).wrapping_mul(7).wrapping_add(k))
                .collect();
            b[0] = 0xf0;
            fix_checksum(&mut b);
            v.extend_from_slice(&b);
        }
        v
    }

    /// Mock DDC adapter serving an in-memory EDID through segment/offset reads.
    struct MockDdc<'a> {
        edid: &'a [u8],
        segment_xfers: AtomicUsize,
    }

    impl I2cAlgorithm for MockDdc<'_> {
        fn master_xfer(&self, _adap: &I2cAdapter<'_>, msgs: &mut [I2cMsg<'_>]) -> i32 {
            let mut seg = 0usize;
            let mut i = 0;
            if msgs.len() == 3 {
                assert_eq!(msgs[0].addr, DDC_SEGMENT_ADDR);
                seg = msgs[0].buf[0] as usize;
                self.segment_xfers.fetch_add(1, Ordering::Relaxed);
                i = 1;
            }
            assert_eq!(msgs[i].addr, DDC_ADDR);
            let start = msgs[i].buf[0] as usize;
            let rd = &mut msgs[i + 1];
            let off = seg * 256 + start;
            let len = rd.len;
            rd.buf[..len].copy_from_slice(&self.edid[off..off + len]);
            msgs.len() as i32
        }

        fn functionality(&self) -> u32 {
            I2C_FUNC_I2C
        }
    }

    /// A connector with the list heads and mutexes initialised, as the
    /// connector core leaves them.
    fn new_connector(drm: &mut TestDrm, connector_type: i32) -> Box<DrmConnector> {
        // SAFETY: `DrmConnector` is a plain C struct without non-zero niches; zeroing initializes
        // all integer, pointer, and list fields to zero/null, matching the kernel kzalloc state
        // prior to explicit list and mutex initialization.
        let mut c: Box<DrmConnector> = Box::new(unsafe { zeroed() });
        c.dev = drm.ptr();
        c.connector_type = connector_type;
        // SAFETY: `c` is exclusively owned on the heap within this test helper; `probed_modes`,
        // `modes`, `eld_mutex`, and `edid_override_mutex` are valid, aligned, unaliased fields
        // initialized in-place.
        unsafe {
            init_list_head(core::ptr::addr_of_mut!(c.probed_modes));
            init_list_head(core::ptr::addr_of_mut!(c.modes));
            mutex_init(core::ptr::addr_of_mut!(c.eld_mutex));
            mutex_init(core::ptr::addr_of_mut!(c.edid_override_mutex));
        }
        c
    }

    /// The probed modes of a connector, in list order.
    ///
    /// # Safety
    ///
    /// `c` must reference a valid `DrmConnector` whose `probed_modes` circular
    /// list head is initialized and contains valid `DrmDisplayMode` nodes.
    unsafe fn probed_modes(c: &DrmConnector) -> Vec<*mut DrmDisplayMode> {
        let head = core::ptr::addr_of!(c.probed_modes) as *mut ListHead;
        let mut out = Vec::new();
        // SAFETY: The fixture retains the initialized connector list and all
        // of its display modes throughout this synchronous traversal.
        let mut cursor = unsafe { (*head).next };
        while cursor != head {
            // SAFETY: cursor names a linked mode node owned by the fixture.
            unsafe {
                out.push(mode_entry(cursor));
                cursor = (*cursor).next;
            }
        }
        out
    }

    fn find_mode(c: &DrmConnector, hd: u16, vd: u16, clock: i32) -> Option<*mut DrmDisplayMode> {
        // SAFETY: `c` is a valid reference to a `DrmConnector` whose `probed_modes` circular list
        // head has been initialized and whose elements point to valid heap-allocated `DrmDisplayMode`
        // structs owned by the connector.
        unsafe {
            probed_modes(c)
                .into_iter()
                .find(|&m| (*m).hdisplay == hd && (*m).vdisplay == vd && (*m).clock == clock)
        }
    }

    /// Parse a raw block into a `drm_edid` view (legacy init, trusts the size).
    fn drm_edid_of(bytes: &[u8]) -> DrmEdid {
        DrmEdid {
            size: bytes.len(),
            edid: bytes.as_ptr() as *const Edid,
        }
    }

    #[test]
    fn checksum_header_and_block_validation() {
        let dvi = edid_dvi_1080p();
        let de = drm_edid_of(&dvi);
        // SAFETY: `dvi` is a stack array containing a valid 128-byte EDID block, aligned and
        // readable for 128 bytes. `de` points to `dvi` with size 128. None of the called functions
        // retain or mutate the pointers.
        unsafe {
            assert_eq!(drm_edid_header_is_valid(dvi.as_ptr() as *const c_void), 8);
            assert!(drm_edid_is_valid(dvi.as_ptr() as *mut Edid));
            assert!(drm_edid_valid(&de));
            assert_eq!(edid_block_check(dvi.as_ptr(), true), EDID_BLOCK_OK);
        }

        // A corrupt checksum (block 0 byte 127) is rejected and flagged.
        let mut bad = dvi.clone();
        bad[127] ^= 0x01;
        let mut corrupt = false;
        // SAFETY: `bad` is an owned 128-byte byte vector on the stack with a modified checksum
        // byte, readable and writable for 128 bytes. `corrupt` is a valid local boolean on the stack.
        unsafe {
            assert_eq!(edid_block_check(bad.as_ptr(), true), EDID_BLOCK_CHECKSUM);
            assert!(!drm_edid_block_valid(
                bad.as_mut_ptr(),
                0,
                false,
                &mut corrupt
            ));
            assert!(corrupt);
            assert!(!drm_edid_is_valid(bad.as_mut_ptr() as *mut Edid));
        }

        // A damaged header (score 7 of 8) is repaired in place and accepted.
        let mut hdr = dvi.clone();
        hdr[0] = 0x01;
        // SAFETY: `hdr` is an owned 128-byte byte vector on the stack representing a corrupted header,
        // valid for reading and in-place header repair across 128 bytes.
        unsafe {
            assert_eq!(
                edid_block_check(hdr.as_ptr(), true),
                EDID_BLOCK_HEADER_REPAIR
            );
            assert!(drm_edid_block_valid(
                hdr.as_mut_ptr(),
                0,
                false,
                core::ptr::null_mut()
            ));
        }
        assert_eq!(hdr[0], 0x00);
    }
    /// Parse the CTA extension(s) into display_info without the connector
    /// mutexes (`update_display_info()` also locks the ELD, which needs a
    /// scheduler task context that the host test binary does not provide).
    ///
    /// # Safety
    ///
    /// `conn` must reference a valid initialized `DrmConnector`. If `de` is
    /// non-null, it must point to a valid `DrmEdid`.
    unsafe fn parse_info(conn: &mut DrmConnector, de: *const DrmEdid) {
        // SAFETY: The caller supplies a live connector and validated DrmEdid
        // allocation for this synchronous parser invocation.
        unsafe { drm_parse_cea_ext(conn, de) };
    }

    #[test]
    fn dvi_mode_list_is_preferred_detailed_plus_gtf_inferred() {
        let dvi = edid_dvi_1080p();
        let mut drm = TestDrm::new(0);
        let mut conn = new_connector(&mut drm, DRM_MODE_CONNECTOR_DVID as i32);
        // SAFETY: `DrmEdid` is a plain struct of a `usize` and raw pointer; all-zero representation
        // is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        // SAFETY: `storage` is an unaliased local variable, and `dvi` points to 128 bytes of initialized valid EDID data.
        let de = unsafe { drm_edid_legacy_init(&mut storage, dvi.as_ptr() as *const Edid) };
        // Features byte 0x0a: preferred timing set, continuous frequency (GTF
        // inferred modes) clear, so the only mode is the detailed timing.
        // SAFETY: `conn` is a freshly initialized connector with valid list heads and mutexes.
        // `de` points to the valid `storage` initialized above.
        assert_eq!(unsafe { _drm_edid_connector_add_modes(&mut *conn, de) }, 1);
        // The first detailed timing (1920x1080, 148.5 MHz) is the preferred mode.
        // SAFETY: `conn` has valid initialized list heads, and modes have been added to `conn.probed_modes`.
        let first = unsafe { probed_modes(&conn)[0] };
        // SAFETY:  points to a mode allocated and owned by , valid for dereferencing.
        unsafe {
            assert_eq!((*first).hdisplay, 1920);
            assert_eq!((*first).vdisplay, 1080);
            assert_eq!((*first).clock, 148500);
            assert_ne!((*first).r#type & DRM_MODE_TYPE_PREFERRED as u8, 0);
            assert_eq!(crate::drm_modes_upstream::drm_mode_vrefresh(first), 60);
        }
        assert!(find_mode(&conn, 1280, 720, 74250).is_none());
        // A digital DVI sink is not HDMI.
        // SAFETY: `conn` is a valid connector and `de` points to the valid `DrmEdid` initialized above.
        unsafe { parse_info(&mut conn, de) };
        assert!(!conn.display_info.is_hdmi);
        // SAFETY: `de` points to the valid `DrmEdid` initialized above.
        assert!(unsafe { drm_edid_is_digital(de) });
    }

    #[test]
    fn established_and_standard_timings_produce_modes() {
        let mut edid = edid_dvi_1080p();
        edid[35] = 0x01; // established timing bit 0: 800x600@60
        edid[38] = 97; // standard timing 0: hdisplay = (97 * 8) + 248 = 1024
        edid[39] = 0x00; // 16:10, 60 Hz
        fix_checksum(&mut edid[..128]);
        let mut drm = TestDrm::new(0);
        let mut conn = new_connector(&mut drm, DRM_MODE_CONNECTOR_DVID as i32);
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        let de = unsafe { drm_edid_legacy_init(&mut storage, edid.as_ptr() as *const Edid) };
        // SAFETY:  is a valid connector with initialized list heads, and  points to the valid  initialized above.
        unsafe {
            _drm_edid_connector_add_modes(&mut *conn, de);
        }
        let m = find_mode(&conn, 800, 600, 40000).expect("established 800x600@60");
        assert_eq!(
            // SAFETY: `m` points to a mode allocated in `conn.probed_modes` found by `find_mode`.
            unsafe { crate::drm_modes_upstream::drm_mode_vrefresh(m) },
            60
        );
        // The 16:10 standard timing at 60 Hz becomes a 1024x640 mode.
        assert!(
            // SAFETY: `conn` has initialized list heads and modes added to `probed_modes`.
            unsafe { probed_modes(&conn) }
                .iter()
                // SAFETY: `m` points to a mode allocated in `conn.probed_modes`.
                .any(|&m| unsafe { (*m).hdisplay == 1024 && (*m).vdisplay == 640 })
        );
    }

    #[test]
    fn hdmi_1080p_vsdb_is_detected_and_vic16_is_matched() {
        let blob = edid_hdmi_audio();
        // SAFETY: `blob` is an owned vector containing a valid EDID blob readable for at least 128 bytes.
        assert!(unsafe { drm_detect_hdmi_monitor(blob.as_ptr() as *const Edid) });
        let mut drm = TestDrm::new(0);
        let mut conn = new_connector(&mut drm, DRM_MODE_CONNECTOR_HDMIA as i32);
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        // SAFETY:  is an unaliased local variable, and  points to valid EDID memory readable for at least 128 bytes.
        let de = unsafe { drm_edid_legacy_init(&mut storage, blob.as_ptr() as *const Edid) };
        // SAFETY:  is a valid connector and  points to the valid  initialized above.
        unsafe {
            parse_info(&mut conn, de);
            _drm_edid_connector_add_modes(&mut *conn, de);
        }
        assert!(conn.display_info.is_hdmi);
        // The VSDB has a 7-byte payload, too short for the HDMI_Video_present
        // byte, so infoframe support is not inferred from it.
        assert!(!conn.display_info.has_hdmi_infoframe);
        // HDMI VSDB: "Maximum TMDS clock: 200 MHz" (db[7] * 5000 kHz).
        assert_eq!(conn.display_info.max_tmds_clock, 200_000);
        // SAFETY: `conn` is a valid connector whose display info was populated by `parse_info`.
        assert!(unsafe { cta_vdb_has_vic(&*conn, 16) });
        let m = find_mode(&conn, 1920, 1080, 148500).expect("1080p60 mode");
        // SAFETY: `m` points to a mode allocated in `conn.probed_modes` found by `find_mode`.
        assert_eq!(unsafe { drm_match_cea_mode(m) }, 16);
    }

    #[test]
    fn hdmi_4k_scdc_and_ycbcr420_capabilities() {
        let blob = edid_hdmi_4k_y420_scdc();
        let mut drm = TestDrm::new(0);
        let mut conn = new_connector(&mut drm, DRM_MODE_CONNECTOR_HDMIA as i32);
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        // SAFETY:  is an unaliased local variable, and  points to valid EDID memory readable for at least 128 bytes.
        let de = unsafe { drm_edid_legacy_init(&mut storage, blob.as_ptr() as *const Edid) };
        // SAFETY:  is a valid connector and  points to the valid  initialized above.
        unsafe {
            parse_info(&mut conn, de);
            _drm_edid_connector_add_modes(&mut *conn, de);
        }
        let info = &conn.display_info;
        assert!(info.hdmi.scdc.supported);
        assert!(info.hdmi.scdc.scrambling.supported);
        assert_ne!(
            info.color_formats & bit(DRM_OUTPUT_COLOR_FORMAT_YCBCR420),
            0
        );
        assert_ne!(info.hdmi.y420_dc_modes, 0);
        // HDMI VSDB: "Maximum TMDS clock: 340 MHz".
        assert_eq!(info.max_tmds_clock, 340_000);
        // The Y420CMDB marks VIC 95 (3840x2160@30, bit 95) as 4:2:0 capable.
        assert!(info.hdmi.y420_cmdb_modes[1] & (1 << (95 - 64)) != 0);
        let m = find_mode(&conn, 3840, 2160, 297000).expect("3840x2160@30");
        // SAFETY: `m` points to a mode allocated in `conn.probed_modes` found by `find_mode`.
        assert_eq!(unsafe { drm_match_cea_mode(m) }, 95);
    }

    #[test]
    fn cea_vic_tables_and_alternate_clock() {
        // VIC 16 is 1920x1080@60 with a 148.5 MHz dot clock.
        let m = mode_from_tpl(&EDID_CEA_MODES_1[15]);
        assert_eq!((m.hdisplay, m.vdisplay, m.clock), (1920, 1080, 148500));
        // SAFETY: `m` is an initialized `DrmDisplayMode` returned by `mode_from_tpl`.
        assert_eq!(unsafe { drm_match_cea_mode(&m) }, 16);
        // The 59.94 Hz variant of the same mode is 148352 kHz.
        // SAFETY: `m` is an initialized `DrmDisplayMode` returned by `mode_from_tpl`.
        assert_eq!(unsafe { cea_mode_alternate_clock(&m) }, 148352);
        assert_eq!(cea_num_vics(), 220);
        assert!(drm_valid_cea_vic(1));
        assert!(!drm_valid_cea_vic(0));
    }

    #[test]
    fn hdmi_audio_block_builds_sad() {
        let blob = edid_hdmi_audio();
        // SAFETY: `blob` is an owned vector containing a valid EDID blob readable for at least 128 bytes.
        assert!(unsafe { drm_detect_monitor_audio(blob.as_ptr() as *const Edid) });
        let mut sads: *mut CeaSad = core::ptr::null_mut();
        // SAFETY: `blob` contains a valid EDID blob, and `sads` points to a writable pointer variable
        // on the stack.
        let n = unsafe { drm_edid_to_sad(blob.as_ptr() as *const Edid, &mut sads) };
        assert_eq!(n, 1);
        // SAFETY:  confirms  was allocated via kmalloc and populated with valid data; after reading its fields, it is freed via .
        unsafe {
            assert_eq!((*sads).format, 1); // LPCM
            assert_eq!((*sads).channels, 1); // 2 channels
            assert_eq!((*sads).freq, 0x07);
            drm_kapi::memory::kfree(sads);
        }
        let mut drm = TestDrm::new(0);
        let mut conn = new_connector(&mut drm, DRM_MODE_CONNECTOR_HDMIA as i32);
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        // SAFETY:  is an unaliased local variable, and  points to valid EDID memory readable for at least 128 bytes.
        let de = unsafe { drm_edid_legacy_init(&mut storage, blob.as_ptr() as *const Edid) };
        // SAFETY: `conn` is a valid connector and `de` points to the valid `DrmEdid` initialized above.
        unsafe { parse_info(&mut conn, de) };
        assert!(conn.display_info.has_audio);
        assert!(conn.display_info.is_hdmi);
        assert_eq!(conn.display_info.cea_rev, 3);
    }

    #[test]
    fn displayid_type1_timing_yields_1080p60_mode() {
        let blob = edid_displayid_dp();
        let mut drm = TestDrm::new(0);
        let mut conn = new_connector(&mut drm, DRM_MODE_CONNECTOR_DISPLAYPORT as i32);
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        // SAFETY:  is an unaliased local variable, and  points to valid EDID memory readable for at least 128 bytes.
        let de = unsafe { drm_edid_legacy_init(&mut storage, blob.as_ptr() as *const Edid) };
        // SAFETY:  is a valid connector and  points to the valid  initialized above.
        unsafe {
            assert!(drm_edid_valid(de));
            assert!(drm_edid_is_digital(de));
            let n = add_displayid_detailed_modes(&mut *conn, de);
            assert_eq!(n, 1);
        }
        let m = find_mode(&conn, 1920, 1080, 148500).expect("DisplayID 1080p60");
        // SAFETY:  points to a mode allocated and owned by .
        unsafe {
            assert_eq!((*m).htotal, 2200);
            assert_eq!((*m).vtotal, 1125);
            assert_ne!((*m).flags & DRM_MODE_FLAG_PHSYNC, 0);
            assert_ne!((*m).flags & DRM_MODE_FLAG_PVSYNC, 0);
        }
    }

    #[test]
    fn quirk_table_matches_benq_gw2765() {
        // Replace the manufacturer id with "BNQ" and the product code with 0x78d6.
        let mut edid = edid_dvi_1080p();
        edid[8] = 0x09; // 'B'(2)<<10 | 'N'(14)<<5 | 'Q'(17), big endian
        edid[9] = 0xd1;
        edid[10] = 0xd6;
        edid[11] = 0x78;
        fix_checksum(&mut edid[..128]);
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage: DrmEdid = unsafe { zeroed() };
        let de = unsafe { drm_edid_legacy_init(&mut storage, edid.as_ptr() as *const Edid) };
        // SAFETY:  is a valid connector with initialized list heads, and  points to the valid  initialized above.
        unsafe {
            assert_eq!(
                drm_edid_get_panel_id(de),
                encode_panel_id('B', 'N', 'Q', 0x78d6)
            );
            assert_eq!(edid_get_quirks(de), bit(EDID_QUIRK_FORCE_8BPC));
        }
        // The unmodified LG 27GN950 (GSM 0x5b9a) is not in the table, and an
        // unmodified DVI panel has no quirks.
        let dvi = edid_dvi_1080p();
        // SAFETY: `DrmEdid` is a plain struct; zeroed is valid initialization.
        let mut storage2: DrmEdid = unsafe { zeroed() };
        // SAFETY: `storage2` is an unaliased local variable, and `dvi` points to 128 bytes of initialized valid EDID data.
        let de2 = unsafe { drm_edid_legacy_init(&mut storage2, dvi.as_ptr() as *const Edid) };
        // SAFETY: `de2` points to the valid `DrmEdid` initialized above.
        assert_eq!(unsafe { edid_get_quirks(de2) }, 0);
    }

    #[test]
    fn ddc_blocks_cross_into_second_segment_for_block_two() {
        let edid = edid_four_blocks();
        let algo = MockDdc {
            edid: &edid,
            segment_xfers: AtomicUsize::new(0),
        };
        let adap = I2cAdapter::new("mock-ddc", Some(&algo));
        let adap_ptr = &adap as *const I2cAdapter<'_> as *mut c_void;

        // Block 2 lives in segment 1 at offset 0, block 3 at offset 128. Reads of
        // those use the three-message form with the segment pointer.
        let mut buf = [0u8; 128];
        // SAFETY: `adap_ptr` points to the valid local `adap`, and `buf` is a 128-byte array on the stack.
        unsafe {
            assert_eq!(drm_do_probe_ddc_edid(adap_ptr, buf.as_mut_ptr(), 0, 128), 0);
        }
        assert_eq!(&buf[..], &edid[0..128]);
        assert_eq!(algo.segment_xfers.load(Ordering::Relaxed), 0);
        // SAFETY: `adap_ptr` points to the valid local `adap`, and `buf` is a 128-byte array on the stack.
        unsafe {
            assert_eq!(drm_do_probe_ddc_edid(adap_ptr, buf.as_mut_ptr(), 2, 128), 0);
        }
        assert_eq!(&buf[..], &edid[256..384]);
        assert_eq!(algo.segment_xfers.load(Ordering::Relaxed), 1);
        // SAFETY: `adap_ptr` points to the valid local `adap`, and `buf` is a 128-byte array on the stack.
        unsafe {
            assert_eq!(drm_do_probe_ddc_edid(adap_ptr, buf.as_mut_ptr(), 3, 128), 0);
        }
        assert_eq!(&buf[..], &edid[384..512]);
        assert_eq!(algo.segment_xfers.load(Ordering::Relaxed), 2);

        // The four blocks pass the block validator in sequence, as
        // _drm_do_get_edid() reads them (the connector override lock is not
        // used here; see parse_info()).
        let mut out = alloc::vec![0u8; 512];
        for b in 0..4u32 {
            // SAFETY: `out` is a 512-byte vector, `out.as_mut_ptr().add(b * 128)` stays within its
            // 512-byte allocation, and `drm_do_probe_ddc_edid` is called with valid `adap_ptr`.
            let status = unsafe {
                edid_block_read(
                    out.as_mut_ptr().add(b as usize * 128),
                    b,
                    drm_do_probe_ddc_edid,
                    adap_ptr,
                )
            };
            assert!(
                edid_block_status_valid(status, out[b as usize * 128] as i32),
                "block {b}"
            );
        }
        assert_eq!(out, edid);
    }
}
