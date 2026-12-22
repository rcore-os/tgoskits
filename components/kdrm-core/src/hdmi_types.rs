// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/linux/hdmi.h`

use core::{
    ffi::c_char,
    mem::{ManuallyDrop, size_of},
};

/// Generic header shared by every HDMI infoframe.
#[repr(C)]
pub struct HdmiAnyInfoframe {
    /// Infoframe packet type (`HDMI_INFOFRAME_TYPE_*`).
    pub r#type: HdmiInfoframeType,
    /// Infoframe protocol version.
    pub version: u8,
    /// Payload length in bytes, excluding the 4-byte infoframe header.
    pub length: u8,
}

/// Auxiliary Video Information (AVI) infoframe describing the video stream.
#[repr(C)]
pub struct HdmiAviInfoframe {
    /// Infoframe type; must be `HDMI_INFOFRAME_TYPE_AVI` for an AVI frame.
    pub r#type: HdmiInfoframeType,
    /// AVI infoframe version; version `2` is used by the supported format.
    pub version: u8,
    /// Payload length in bytes; AVI uses 13 payload bytes.
    pub length: u8,
    /// Enables IT content processing (the AVI ITC bit).
    pub itc: bool,
    /// Pixel-repetition count stored in the low nibble of AVI payload byte 4.
    pub pixel_repeat: u8,
    /// Color encoding of the video stream.
    pub colorspace: HdmiColorspace,
    /// Overscan or underscan scan information.
    pub scan_mode: HdmiScanMode,
    /// Colorimetry standard for the stream.
    pub colorimetry: HdmiColorimetry,
    /// Picture aspect ratio of the source video.
    pub picture_aspect: HdmiPictureAspect,
    /// Active-format aspect ratio within the encoded picture.
    pub active_aspect: HdmiActiveAspect,
    /// Extended colorimetry selected when `colorimetry` is extended.
    pub extended_colorimetry: HdmiExtendedColorimetry,
    /// RGB quantization range.
    pub quantization_range: HdmiQuantizationRange,
    /// Non-uniform picture scaling mode.
    pub nups: HdmiNups,
    /// CTA/HDMI Video Identification Code (VIC) carried in AVI Data Byte 4.
    pub video_code: u8,
    /// YCbCr quantization range.
    pub ycc_quantization_range: HdmiYccQuantizationRange,
    /// Display content type used to guide sink image processing.
    pub content_type: HdmiContentType,
    /// Height of the top letterbox bar in scanlines.
    pub top_bar: u16,
    /// Height of the bottom letterbox bar in scanlines.
    pub bottom_bar: u16,
    /// Width of the left pillarbox bar in pixels.
    pub left_bar: u16,
    /// Width of the right pillarbox bar in pixels.
    pub right_bar: u16,
}

/// CIE 1931 x/y chromaticity coordinates for one RGB display primary.
#[repr(C)]
pub struct HdmiDrmInfoframeDisplayPrimaries {
    /// CIE x coordinate scaled by 50,000 (one LSB is 0.00002).
    pub x: u16,
    /// CIE y coordinate scaled by 50,000 (one LSB is 0.00002).
    pub y: u16,
}

/// CIE 1931 x/y chromaticity coordinates of the display white point.
#[repr(C)]
pub struct HdmiDrmInfoframeWhitePoint {
    /// CIE x coordinate scaled by 50,000 (one LSB is 0.00002).
    pub x: u16,
    /// CIE y coordinate scaled by 50,000 (one LSB is 0.00002).
    pub y: u16,
}

/// Dynamic Range and Mastering (DRM/HDR) infoframe defined by CTA-861-G.
#[repr(C)]
pub struct HdmiDrmInfoframe {
    /// Infoframe type; must be `HDMI_INFOFRAME_TYPE_DRM` for a DRM frame.
    pub r#type: HdmiInfoframeType,
    /// Infoframe version; version `1` is used for DRM metadata.
    pub version: u8,
    /// Payload length in bytes; DRM metadata uses 26 payload bytes.
    pub length: u8,
    /// Electro-optical transfer function code (`HdmiEotf`).
    pub eotf: HdmiEotf,
    /// Static metadata descriptor type (`HdmiMetadataType`).
    pub metadata_type: HdmiMetadataType,
    /// RGB display primary coordinates in red, green, blue order.
    pub display_primaries: [HdmiDrmInfoframeDisplayPrimaries; 3],
    /// Display white-point chromaticity coordinates.
    pub white_point: HdmiDrmInfoframeWhitePoint,
    /// Maximum mastering display luminance in units of 1 cd/m^2.
    pub max_display_mastering_luminance: u16,
    /// Minimum mastering display luminance in units of 0.0001 cd/m^2.
    pub min_display_mastering_luminance: u16,
    /// Maximum content light level in units of 1 cd/m^2.
    pub max_cll: u16,
    /// Maximum frame-average light level in units of 1 cd/m^2.
    pub max_fall: u16,
}

/// Source Product Description (SPD) infoframe identifying the source device.
#[repr(C)]
pub struct HdmiSpdInfoframe {
    /// Infoframe type; must be `HDMI_INFOFRAME_TYPE_SPD` for an SPD frame.
    pub r#type: HdmiInfoframeType,
    /// SPD infoframe version; version `1` is used by the supported format.
    pub version: u8,
    /// Payload length in bytes; SPD uses 25 payload bytes.
    pub length: u8,
    /// Eight-byte ASCII vendor name, not guaranteed to be NUL-terminated.
    pub vendor: [c_char; 8],
    /// Sixteen-byte ASCII product description, not guaranteed to be NUL-terminated.
    pub product: [c_char; 16],
    /// Source device information code (`HdmiSpdSdi`).
    pub sdi: HdmiSpdSdi,
}

/// Audio infoframe describing channel layout and audio format.
#[repr(C)]
pub struct HdmiAudioInfoframe {
    /// Infoframe type; must be `HDMI_INFOFRAME_TYPE_AUDIO` for an audio frame.
    pub r#type: HdmiInfoframeType,
    /// Audio infoframe version; version `1` is used by the supported format.
    pub version: u8,
    /// Payload length in bytes; audio uses 10 payload bytes.
    pub length: u8,
    /// Number of audio channels, encoded as channel count minus one in the frame.
    pub channels: u8,
    /// Primary audio coding type.
    pub coding_type: HdmiAudioCodingType,
    /// Audio sample word length.
    pub sample_size: HdmiAudioSampleSize,
    /// Audio sample rate.
    pub sample_frequency: HdmiAudioSampleFrequency,
    /// Extended audio coding type used when `coding_type` selects the CXT field.
    pub coding_type_ext: HdmiAudioCodingTypeExt,
    /// Bitmap assigning speaker positions to the stream channels.
    pub channel_allocation: u8,
    /// Four-bit level-shift value used when downmixing audio.
    pub level_shift_value: u8,
    /// When true, inhibits downmixing in the sink.
    pub downmix_inhibit: bool,
}

/// HDMI Vendor-Specific Infoframe (VSIF) carrying HDMI video and 3D data.
#[repr(C)]
pub struct HdmiVendorInfoframe {
    /// Infoframe type; must be `HDMI_INFOFRAME_TYPE_VENDOR` for a vendor frame.
    pub r#type: HdmiInfoframeType,
    /// Vendor infoframe version; version `1` is used by the HDMI format.
    pub version: u8,
    /// Payload length in bytes; ranges from 4 to 6 for HDMI vendor data.
    pub length: u8,
    /// IEEE organizationally unique identifier; HDMI uses `0x000c03`.
    pub oui: u32,
    /// HDMI Video Identification Code; must be zero while `s3d_struct` is active.
    pub vic: u8,
    /// HDMI 3D structure, or `HDMI_3D_STRUCTURE_INVALID` when 3D is unused.
    pub s3d_struct: Hdmi3dStructure,
    /// Four-bit 3D extension payload for half side-by-side and related formats.
    pub s3d_ext_data: u32,
}

/// Sink-advertised CTA-861-G static HDR metadata fields.
#[repr(C)]
pub struct HdrStaticMetadata {
    /// Bitmask of supported EOTFs; bit `n` corresponds to `HDMI_EOTF_*` code `n`.
    pub eotf: u8,
    /// Bitmask of supported static metadata descriptor IDs; bit `0` is type 1.
    pub metadata_type: u8,
    /// Encoded CTA-861-G desired-content maximum luminance byte.
    pub max_cll: u16,
    /// Encoded CTA-861-G maximum frame-average luminance byte.
    pub max_fall: u16,
    /// Encoded CTA-861-G minimum luminance byte.
    pub min_cll: u16,
}

/// Anonymous union holding the HDR metadata payload selected by its descriptor type.
///
/// # Safety
/// Only the union member corresponding to `HdrSinkMetadata::metadata_type` may be read.
#[repr(C)]
pub union HdrSinkMetadataAnon4 {
    /// CTA-861-G HDR static metadata type-1 descriptor for the sink.
    pub hdmi_type1: ManuallyDrop<HdrStaticMetadata>,
}

/// HDR static metadata capabilities discovered from a sink's EDID.
#[repr(C)]
pub struct HdrSinkMetadata {
    /// Bitmask of HDR static metadata descriptor types advertised by the sink.
    pub metadata_type: u32,
    /// Union containing the payload for the advertised metadata type.
    pub _anon_4: HdrSinkMetadataAnon4,
}

/// Generic vendor-specific infoframe header including the vendor OUI.
#[repr(C)]
pub struct HdmiVendorAnyInfoframeAny {
    /// Infoframe type; must be `HDMI_INFOFRAME_TYPE_VENDOR`.
    pub r#type: HdmiInfoframeType,
    /// Vendor infoframe version.
    pub version: u8,
    /// Payload length in bytes, excluding the 4-byte infoframe header.
    pub length: u8,
    /// IEEE organizationally unique identifier for the vendor payload.
    pub oui: u32,
}

/// Vendor-specific infoframe views sharing the same four-byte header.
///
/// # Safety
/// Only the union variant that was initialized may be read; validate the OUI and
/// payload length before interpreting the HDMI-specific variant.
#[repr(C)]
pub union HdmiVendorAnyInfoframe {
    /// Generic vendor header carrying the OUI.
    pub any: ManuallyDrop<HdmiVendorAnyInfoframeAny>,
    /// Full HDMI vendor-specific infoframe payload.
    pub hdmi: ManuallyDrop<HdmiVendorInfoframe>,
}

/// Type-erased container holding any supported HDMI infoframe.
///
/// # Safety
/// The union must be initialized with the variant selected by its shared `r#type`
/// field, and only that active variant may be read. Fields use `ManuallyDrop` to
/// preserve the C union representation without drop glue.
#[repr(C)]
pub union HdmiInfoframe {
    /// Generic infoframe header.
    pub any: ManuallyDrop<HdmiAnyInfoframe>,
    /// AVI infoframe (`HDMI_INFOFRAME_TYPE_AVI`).
    pub avi: ManuallyDrop<HdmiAviInfoframe>,
    /// SPD infoframe (`HDMI_INFOFRAME_TYPE_SPD`).
    pub spd: ManuallyDrop<HdmiSpdInfoframe>,
    /// Vendor-specific infoframe (`HDMI_INFOFRAME_TYPE_VENDOR`).
    pub vendor: ManuallyDrop<HdmiVendorAnyInfoframe>,
    /// Audio infoframe (`HDMI_INFOFRAME_TYPE_AUDIO`).
    pub audio: ManuallyDrop<HdmiAudioInfoframe>,
    /// Dynamic Range and Mastering infoframe (`HDMI_INFOFRAME_TYPE_DRM`).
    pub drm: ManuallyDrop<HdmiDrmInfoframe>,
}

/// AVI infoframe picture-aspect-ratio code (CTA-861).
pub type HdmiPictureAspect = u32;
/// No picture aspect ratio is specified.
pub const HDMI_PICTURE_ASPECT_NONE: HdmiPictureAspect = 0;
/// Picture aspect ratio 4:3.
pub const HDMI_PICTURE_ASPECT_4_3: HdmiPictureAspect = 1;
/// Picture aspect ratio 16:9.
pub const HDMI_PICTURE_ASPECT_16_9: HdmiPictureAspect = 2;
/// Picture aspect ratio 64:27 (ultrawide 21:9).
pub const HDMI_PICTURE_ASPECT_64_27: HdmiPictureAspect = 3;
/// Picture aspect ratio 256:135.
pub const HDMI_PICTURE_ASPECT_256_135: HdmiPictureAspect = 4;
/// Reserved picture aspect ratio code.
pub const HDMI_PICTURE_ASPECT_RESERVED: HdmiPictureAspect = 5;

/// Packet type identifier at the start of every HDMI infoframe.
pub type HdmiInfoframeType = u32;
/// Vendor-Specific Infoframe (`0x81`).
pub const HDMI_INFOFRAME_TYPE_VENDOR: HdmiInfoframeType = 129;
/// Auxiliary Video Information Infoframe (`0x82`).
pub const HDMI_INFOFRAME_TYPE_AVI: HdmiInfoframeType = 130;
/// Source Product Description Infoframe (`0x83`).
pub const HDMI_INFOFRAME_TYPE_SPD: HdmiInfoframeType = 131;
/// Audio Infoframe (`0x84`).
pub const HDMI_INFOFRAME_TYPE_AUDIO: HdmiInfoframeType = 132;
/// Dynamic Range and Mastering (HDR) Infoframe (`0x87`).
pub const HDMI_INFOFRAME_TYPE_DRM: HdmiInfoframeType = 135;

/// AVI infoframe color-encoding code.
pub type HdmiColorspace = u32;
/// RGB color encoding.
pub const HDMI_COLORSPACE_RGB: HdmiColorspace = 0;
/// YCbCr 4:2:2 color encoding.
pub const HDMI_COLORSPACE_YUV422: HdmiColorspace = 1;
/// YCbCr 4:4:4 color encoding.
pub const HDMI_COLORSPACE_YUV444: HdmiColorspace = 2;
/// YCbCr 4:2:0 color encoding.
pub const HDMI_COLORSPACE_YUV420: HdmiColorspace = 3;
/// Reserved color-encoding code 4.
pub const HDMI_COLORSPACE_RESERVED4: HdmiColorspace = 4;
/// Reserved color-encoding code 5.
pub const HDMI_COLORSPACE_RESERVED5: HdmiColorspace = 5;
/// Reserved color-encoding code 6.
pub const HDMI_COLORSPACE_RESERVED6: HdmiColorspace = 6;
/// IDO-defined color encoding.
pub const HDMI_COLORSPACE_IDO_DEFINED: HdmiColorspace = 7;

/// AVI infoframe scan-information mode.
pub type HdmiScanMode = u32;
/// No scan information is provided.
pub const HDMI_SCAN_MODE_NONE: HdmiScanMode = 0;
/// Picture is intended to overscan the display.
pub const HDMI_SCAN_MODE_OVERSCAN: HdmiScanMode = 1;
/// All active picture content is intended to be visible (underscan).
pub const HDMI_SCAN_MODE_UNDERSCAN: HdmiScanMode = 2;
/// Reserved scan-mode code.
pub const HDMI_SCAN_MODE_RESERVED: HdmiScanMode = 3;

/// AVI infoframe colorimetry code for the active color space.
pub type HdmiColorimetry = u32;
/// No colorimetry information is provided.
pub const HDMI_COLORIMETRY_NONE: HdmiColorimetry = 0;
/// ITU-R BT.601 colorimetry.
pub const HDMI_COLORIMETRY_ITU_601: HdmiColorimetry = 1;
/// ITU-R BT.709 colorimetry.
pub const HDMI_COLORIMETRY_ITU_709: HdmiColorimetry = 2;
/// Extended colorimetry selected by `HdmiAviInfoframe::extended_colorimetry`.
pub const HDMI_COLORIMETRY_EXTENDED: HdmiColorimetry = 3;

/// AVI active-format aspect-ratio code (CTA-861).
pub type HdmiActiveAspect = u32;
/// 16:9 active picture aligned to the top of the frame.
pub const HDMI_ACTIVE_ASPECT_16_9_TOP: HdmiActiveAspect = 2;
/// 14:9 active picture aligned to the top of the frame.
pub const HDMI_ACTIVE_ASPECT_14_9_TOP: HdmiActiveAspect = 3;
/// 16:9 active picture centered in the frame.
pub const HDMI_ACTIVE_ASPECT_16_9_CENTER: HdmiActiveAspect = 4;
/// Active format has the same aspect ratio as the coded picture.
pub const HDMI_ACTIVE_ASPECT_PICTURE: HdmiActiveAspect = 8;
/// 4:3 active picture.
pub const HDMI_ACTIVE_ASPECT_4_3: HdmiActiveAspect = 9;
/// 16:9 active picture.
pub const HDMI_ACTIVE_ASPECT_16_9: HdmiActiveAspect = 10;
/// 14:9 active picture.
pub const HDMI_ACTIVE_ASPECT_14_9: HdmiActiveAspect = 11;
/// 4:3 active picture with a 14:9 shoot-and-protect safe area.
pub const HDMI_ACTIVE_ASPECT_4_3_SP_14_9: HdmiActiveAspect = 13;
/// 16:9 active picture with a 14:9 shoot-and-protect safe area.
pub const HDMI_ACTIVE_ASPECT_16_9_SP_14_9: HdmiActiveAspect = 14;
/// 16:9 active picture with a 4:3 shoot-and-protect safe area.
pub const HDMI_ACTIVE_ASPECT_16_9_SP_4_3: HdmiActiveAspect = 15;

/// Extended AVI colorimetry code used when base colorimetry is extended.
pub type HdmiExtendedColorimetry = u32;
/// xvYCC with ITU-R BT.601 primaries.
pub const HDMI_EXTENDED_COLORIMETRY_XV_YCC_601: HdmiExtendedColorimetry = 0;
/// xvYCC with ITU-R BT.709 primaries.
pub const HDMI_EXTENDED_COLORIMETRY_XV_YCC_709: HdmiExtendedColorimetry = 1;
/// sYCC with ITU-R BT.601 primaries.
pub const HDMI_EXTENDED_COLORIMETRY_S_YCC_601: HdmiExtendedColorimetry = 2;
/// opYCC with ITU-R BT.601 primaries.
pub const HDMI_EXTENDED_COLORIMETRY_OPYCC_601: HdmiExtendedColorimetry = 3;
/// opRGB color encoding.
pub const HDMI_EXTENDED_COLORIMETRY_OPRGB: HdmiExtendedColorimetry = 4;
/// ITU-R BT.2020 constant-luminance encoding.
pub const HDMI_EXTENDED_COLORIMETRY_BT2020_CONST_LUM: HdmiExtendedColorimetry = 5;
/// ITU-R BT.2020 non-constant-luminance encoding.
pub const HDMI_EXTENDED_COLORIMETRY_BT2020: HdmiExtendedColorimetry = 6;
/// Reserved extended colorimetry code.
pub const HDMI_EXTENDED_COLORIMETRY_RESERVED: HdmiExtendedColorimetry = 7;

/// RGB quantization-range code.
pub type HdmiQuantizationRange = u32;
/// Default RGB quantization range selected from the video mode.
pub const HDMI_QUANTIZATION_RANGE_DEFAULT: HdmiQuantizationRange = 0;
/// Limited/studio RGB range (for example, 16-235 for 8-bit components).
pub const HDMI_QUANTIZATION_RANGE_LIMITED: HdmiQuantizationRange = 1;
/// Full-range RGB (for example, 0-255 for 8-bit components).
pub const HDMI_QUANTIZATION_RANGE_FULL: HdmiQuantizationRange = 2;
/// Reserved RGB quantization-range code.
pub const HDMI_QUANTIZATION_RANGE_RESERVED: HdmiQuantizationRange = 3;

/// Non-uniform picture scaling (NUPS) mode.
pub type HdmiNups = u32;
/// Scaling mode is not specified.
pub const HDMI_NUPS_UNKNOWN: HdmiNups = 0;
/// Picture is scaled horizontally.
pub const HDMI_NUPS_HORIZONTAL: HdmiNups = 1;
/// Picture is scaled vertically.
pub const HDMI_NUPS_VERTICAL: HdmiNups = 2;
/// Picture is scaled both horizontally and vertically.
pub const HDMI_NUPS_BOTH: HdmiNups = 3;

/// YCbCr quantization-range code.
pub type HdmiYccQuantizationRange = u32;
/// Limited/studio YCbCr range.
pub const HDMI_YCC_QUANTIZATION_RANGE_LIMITED: HdmiYccQuantizationRange = 0;
/// Full-range YCbCr.
pub const HDMI_YCC_QUANTIZATION_RANGE_FULL: HdmiYccQuantizationRange = 1;

/// AVI infoframe content-type code for sink image processing.
pub type HdmiContentType = u32;
/// Graphics content.
pub const HDMI_CONTENT_TYPE_GRAPHICS: HdmiContentType = 0;
/// Photographic still image content.
pub const HDMI_CONTENT_TYPE_PHOTO: HdmiContentType = 1;
/// Cinema content.
pub const HDMI_CONTENT_TYPE_CINEMA: HdmiContentType = 2;
/// Game content.
pub const HDMI_CONTENT_TYPE_GAME: HdmiContentType = 3;

/// Electro-optical transfer function (EOTF) code for HDR metadata and capabilities.
pub type HdmiEotf = u32;
/// Traditional gamma curve for standard dynamic range content.
pub const HDMI_EOTF_TRADITIONAL_GAMMA_SDR: HdmiEotf = 0;
/// Traditional gamma curve for high dynamic range content.
pub const HDMI_EOTF_TRADITIONAL_GAMMA_HDR: HdmiEotf = 1;
/// SMPTE ST 2084 perceptual quantizer (PQ) transfer function.
pub const HDMI_EOTF_SMPTE_ST2084: HdmiEotf = 2;
/// ITU-R BT.2100 Hybrid Log-Gamma (HLG) transfer function.
pub const HDMI_EOTF_BT_2100_HLG: HdmiEotf = 3;

/// Static metadata descriptor type identifier used by HDR metadata.
pub type HdmiMetadataType = u32;
/// CTA-861-G HDR static metadata descriptor type 1.
pub const HDMI_STATIC_METADATA_TYPE1: HdmiMetadataType = 0;

/// Source device information code carried in an SPD infoframe.
pub type HdmiSpdSdi = u32;
/// Unknown or unspecified source device.
pub const HDMI_SPD_SDI_UNKNOWN: HdmiSpdSdi = 0;
/// Digital set-top box.
pub const HDMI_SPD_SDI_DSTB: HdmiSpdSdi = 1;
/// DVD player.
pub const HDMI_SPD_SDI_DVDP: HdmiSpdSdi = 2;
/// D-VHS device.
pub const HDMI_SPD_SDI_DVHS: HdmiSpdSdi = 3;
/// Hard-disk video recorder.
pub const HDMI_SPD_SDI_HDDVR: HdmiSpdSdi = 4;
/// Digital video camera.
pub const HDMI_SPD_SDI_DVC: HdmiSpdSdi = 5;
/// Digital still camera.
pub const HDMI_SPD_SDI_DSC: HdmiSpdSdi = 6;
/// Video CD player.
pub const HDMI_SPD_SDI_VCD: HdmiSpdSdi = 7;
/// Game console.
pub const HDMI_SPD_SDI_GAME: HdmiSpdSdi = 8;
/// Personal computer.
pub const HDMI_SPD_SDI_PC: HdmiSpdSdi = 9;
/// Blu-ray Disc player.
pub const HDMI_SPD_SDI_BD: HdmiSpdSdi = 10;
/// Super Audio CD player.
pub const HDMI_SPD_SDI_SACD: HdmiSpdSdi = 11;
/// HD DVD player.
pub const HDMI_SPD_SDI_HDDVD: HdmiSpdSdi = 12;
/// Portable media player.
pub const HDMI_SPD_SDI_PMP: HdmiSpdSdi = 13;

/// Primary audio coding type carried in an Audio infoframe.
pub type HdmiAudioCodingType = u32;
/// Refer to the audio stream header for the coding type.
pub const HDMI_AUDIO_CODING_TYPE_STREAM: HdmiAudioCodingType = 0;
/// Linear pulse-code modulation (PCM).
pub const HDMI_AUDIO_CODING_TYPE_PCM: HdmiAudioCodingType = 1;
/// Dolby Digital AC-3.
pub const HDMI_AUDIO_CODING_TYPE_AC3: HdmiAudioCodingType = 2;
/// MPEG-1 audio.
pub const HDMI_AUDIO_CODING_TYPE_MPEG1: HdmiAudioCodingType = 3;
/// MPEG-1 Layer III (MP3) audio.
pub const HDMI_AUDIO_CODING_TYPE_MP3: HdmiAudioCodingType = 4;
/// MPEG-2 audio.
pub const HDMI_AUDIO_CODING_TYPE_MPEG2: HdmiAudioCodingType = 5;
/// AAC Low Complexity (AAC-LC) audio.
pub const HDMI_AUDIO_CODING_TYPE_AAC_LC: HdmiAudioCodingType = 6;
/// Digital Theater Systems (DTS) audio.
pub const HDMI_AUDIO_CODING_TYPE_DTS: HdmiAudioCodingType = 7;
/// Adaptive Transform Acoustic Coding (ATRAC).
pub const HDMI_AUDIO_CODING_TYPE_ATRAC: HdmiAudioCodingType = 8;
/// Direct Stream Digital (one-bit audio).
pub const HDMI_AUDIO_CODING_TYPE_DSD: HdmiAudioCodingType = 9;
/// Dolby Digital Plus (Enhanced AC-3).
pub const HDMI_AUDIO_CODING_TYPE_EAC3: HdmiAudioCodingType = 10;
/// DTS-HD audio.
pub const HDMI_AUDIO_CODING_TYPE_DTS_HD: HdmiAudioCodingType = 11;
/// Meridian Lossless Packing (MLP) / Dolby TrueHD.
pub const HDMI_AUDIO_CODING_TYPE_MLP: HdmiAudioCodingType = 12;
/// Direct Stream Transfer (DST) audio.
pub const HDMI_AUDIO_CODING_TYPE_DST: HdmiAudioCodingType = 13;
/// Windows Media Audio Professional (WMA Pro).
pub const HDMI_AUDIO_CODING_TYPE_WMA_PRO: HdmiAudioCodingType = 14;
/// Refer to the extended coding type (`CXT`) field.
pub const HDMI_AUDIO_CODING_TYPE_CXT: HdmiAudioCodingType = 15;

/// Audio sample word-length code.
pub type HdmiAudioSampleSize = u32;
/// Refer to the audio stream header for the sample size.
pub const HDMI_AUDIO_SAMPLE_SIZE_STREAM: HdmiAudioSampleSize = 0;
/// 16-bit audio samples.
pub const HDMI_AUDIO_SAMPLE_SIZE_16: HdmiAudioSampleSize = 1;
/// 20-bit audio samples.
pub const HDMI_AUDIO_SAMPLE_SIZE_20: HdmiAudioSampleSize = 2;
/// 24-bit audio samples.
pub const HDMI_AUDIO_SAMPLE_SIZE_24: HdmiAudioSampleSize = 3;

/// Audio sample-frequency code.
pub type HdmiAudioSampleFrequency = u32;
/// Refer to the audio stream header for the sample frequency.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_STREAM: HdmiAudioSampleFrequency = 0;
/// 32 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_32000: HdmiAudioSampleFrequency = 1;
/// 44.1 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_44100: HdmiAudioSampleFrequency = 2;
/// 48 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_48000: HdmiAudioSampleFrequency = 3;
/// 88.2 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_88200: HdmiAudioSampleFrequency = 4;
/// 96 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_96000: HdmiAudioSampleFrequency = 5;
/// 176.4 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_176400: HdmiAudioSampleFrequency = 6;
/// 192 kHz audio sample rate.
pub const HDMI_AUDIO_SAMPLE_FREQUENCY_192000: HdmiAudioSampleFrequency = 7;

/// Extended audio coding type used when the primary type refers to `CXT`.
pub type HdmiAudioCodingTypeExt = u32;
/// Refer to the primary audio coding type (`CT`) field.
pub const HDMI_AUDIO_CODING_TYPE_EXT_CT: HdmiAudioCodingTypeExt = 0;
/// HE-AAC (CEA-861-E only; not defined by CEA-861-F).
pub const HDMI_AUDIO_CODING_TYPE_EXT_HE_AAC: HdmiAudioCodingTypeExt = 1;
/// HE-AAC v2 (CEA-861-E only; not defined by CEA-861-F).
pub const HDMI_AUDIO_CODING_TYPE_EXT_HE_AAC_V2: HdmiAudioCodingTypeExt = 2;
/// MPEG Surround (CEA-861-E only; not defined by CEA-861-F).
pub const HDMI_AUDIO_CODING_TYPE_EXT_MPEG_SURROUND: HdmiAudioCodingTypeExt = 3;
/// MPEG-4 HE-AAC.
pub const HDMI_AUDIO_CODING_TYPE_EXT_MPEG4_HE_AAC: HdmiAudioCodingTypeExt = 4;
/// MPEG-4 HE-AAC v2.
pub const HDMI_AUDIO_CODING_TYPE_EXT_MPEG4_HE_AAC_V2: HdmiAudioCodingTypeExt = 5;
/// MPEG-4 AAC Low Complexity.
pub const HDMI_AUDIO_CODING_TYPE_EXT_MPEG4_AAC_LC: HdmiAudioCodingTypeExt = 6;
/// DRA audio coding.
pub const HDMI_AUDIO_CODING_TYPE_EXT_DRA: HdmiAudioCodingTypeExt = 7;
/// MPEG-4 HE-AAC combined with MPEG Surround.
pub const HDMI_AUDIO_CODING_TYPE_EXT_MPEG4_HE_AAC_SURROUND: HdmiAudioCodingTypeExt = 8;
/// MPEG-4 AAC LC combined with MPEG Surround.
pub const HDMI_AUDIO_CODING_TYPE_EXT_MPEG4_AAC_LC_SURROUND: HdmiAudioCodingTypeExt = 10;

/// HDMI 3D structure code carried in a vendor-specific infoframe.
pub type Hdmi3dStructure = i32;
/// No 3D structure is signaled.
pub const HDMI_3D_STRUCTURE_INVALID: Hdmi3dStructure = -1;
/// Frame-packing 3D format.
pub const HDMI_3D_STRUCTURE_FRAME_PACKING: Hdmi3dStructure = 0;
/// Field-alternative 3D format.
pub const HDMI_3D_STRUCTURE_FIELD_ALTERNATIVE: Hdmi3dStructure = 1;
/// Line-alternative 3D format.
pub const HDMI_3D_STRUCTURE_LINE_ALTERNATIVE: Hdmi3dStructure = 2;
/// Full-resolution side-by-side 3D format.
pub const HDMI_3D_STRUCTURE_SIDE_BY_SIDE_FULL: Hdmi3dStructure = 3;
/// L + depth 3D format.
pub const HDMI_3D_STRUCTURE_L_DEPTH: Hdmi3dStructure = 4;
/// L + depth + graphics + graphics-depth 3D format.
pub const HDMI_3D_STRUCTURE_L_DEPTH_GFX_GFX_DEPTH: Hdmi3dStructure = 5;
/// Top-and-bottom 3D format.
pub const HDMI_3D_STRUCTURE_TOP_AND_BOTTOM: Hdmi3dStructure = 6;
/// Half-resolution side-by-side 3D format using `s3d_ext_data` for the layout.
pub const HDMI_3D_STRUCTURE_SIDE_BY_SIDE_HALF: Hdmi3dStructure = 8;

const _: () = assert!(size_of::<HdmiAnyInfoframe>() == 8);
const _: () = assert!(core::mem::offset_of!(HdmiAnyInfoframe, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAnyInfoframe, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAnyInfoframe, length) == 5);
const _: () = assert!(size_of::<HdmiAviInfoframe>() == 60);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, length) == 5);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, itc) == 6);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, pixel_repeat) == 7);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, colorspace) == 8);
const _: () = assert!(size_of::<HdmiColorspace>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, scan_mode) == 12);
const _: () = assert!(size_of::<HdmiScanMode>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, colorimetry) == 16);
const _: () = assert!(size_of::<HdmiColorimetry>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, picture_aspect) == 20);
const _: () = assert!(size_of::<HdmiPictureAspect>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, active_aspect) == 24);
const _: () = assert!(size_of::<HdmiActiveAspect>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, extended_colorimetry) == 28);
const _: () = assert!(size_of::<HdmiExtendedColorimetry>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, quantization_range) == 32);
const _: () = assert!(size_of::<HdmiQuantizationRange>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, nups) == 36);
const _: () = assert!(size_of::<HdmiNups>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, video_code) == 40);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, ycc_quantization_range) == 44);
const _: () = assert!(size_of::<HdmiYccQuantizationRange>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, content_type) == 48);
const _: () = assert!(size_of::<HdmiContentType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, top_bar) == 52);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, bottom_bar) == 54);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, left_bar) == 56);
const _: () = assert!(core::mem::offset_of!(HdmiAviInfoframe, right_bar) == 58);
const _: () = assert!(size_of::<HdmiDrmInfoframeDisplayPrimaries>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframeDisplayPrimaries, x) == 0);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframeDisplayPrimaries, y) == 2);
const _: () = assert!(size_of::<HdmiDrmInfoframeWhitePoint>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframeWhitePoint, x) == 0);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframeWhitePoint, y) == 2);
const _: () = assert!(size_of::<HdmiDrmInfoframe>() == 40);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, length) == 5);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, eotf) == 8);
const _: () = assert!(size_of::<HdmiEotf>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, metadata_type) == 12);
const _: () = assert!(size_of::<HdmiMetadataType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, display_primaries) == 16);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, white_point) == 28);
const _: () =
    assert!(core::mem::offset_of!(HdmiDrmInfoframe, max_display_mastering_luminance) == 32);
const _: () =
    assert!(core::mem::offset_of!(HdmiDrmInfoframe, min_display_mastering_luminance) == 34);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, max_cll) == 36);
const _: () = assert!(core::mem::offset_of!(HdmiDrmInfoframe, max_fall) == 38);
const _: () = assert!(size_of::<HdmiSpdInfoframe>() == 36);
const _: () = assert!(core::mem::offset_of!(HdmiSpdInfoframe, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiSpdInfoframe, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiSpdInfoframe, length) == 5);
const _: () = assert!(core::mem::offset_of!(HdmiSpdInfoframe, vendor) == 6);
const _: () = assert!(size_of::<[c_char; 8]>() == 8);
const _: () = assert!(core::mem::offset_of!(HdmiSpdInfoframe, product) == 14);
const _: () = assert!(size_of::<[c_char; 16]>() == 16);
const _: () = assert!(core::mem::offset_of!(HdmiSpdInfoframe, sdi) == 32);
const _: () = assert!(size_of::<HdmiSpdSdi>() == 4);
const _: () = assert!(size_of::<HdmiAudioInfoframe>() == 28);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, length) == 5);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, channels) == 6);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, coding_type) == 8);
const _: () = assert!(size_of::<HdmiAudioCodingType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, sample_size) == 12);
const _: () = assert!(size_of::<HdmiAudioSampleSize>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, sample_frequency) == 16);
const _: () = assert!(size_of::<HdmiAudioSampleFrequency>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, coding_type_ext) == 20);
const _: () = assert!(size_of::<HdmiAudioCodingTypeExt>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, channel_allocation) == 24);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, level_shift_value) == 25);
const _: () = assert!(core::mem::offset_of!(HdmiAudioInfoframe, downmix_inhibit) == 26);
const _: () = assert!(size_of::<HdmiVendorInfoframe>() == 24);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, length) == 5);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, oui) == 8);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, vic) == 12);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, s3d_struct) == 16);
const _: () = assert!(size_of::<Hdmi3dStructure>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiVendorInfoframe, s3d_ext_data) == 20);
const _: () = assert!(size_of::<HdrStaticMetadata>() == 8);
const _: () = assert!(core::mem::offset_of!(HdrStaticMetadata, eotf) == 0);
const _: () = assert!(core::mem::offset_of!(HdrStaticMetadata, metadata_type) == 1);
const _: () = assert!(core::mem::offset_of!(HdrStaticMetadata, max_cll) == 2);
const _: () = assert!(core::mem::offset_of!(HdrStaticMetadata, max_fall) == 4);
const _: () = assert!(core::mem::offset_of!(HdrStaticMetadata, min_cll) == 6);
const _: () = assert!(size_of::<HdrSinkMetadataAnon4>() == 8);
const _: () = assert!(size_of::<HdrSinkMetadata>() == 12);
const _: () = assert!(core::mem::offset_of!(HdrSinkMetadata, metadata_type) == 0);
const _: () = assert!(core::mem::offset_of!(HdrSinkMetadata, _anon_4) == 4);
const _: () = assert!(size_of::<HdmiVendorAnyInfoframeAny>() == 12);
const _: () = assert!(core::mem::offset_of!(HdmiVendorAnyInfoframeAny, r#type) == 0);
const _: () = assert!(size_of::<HdmiInfoframeType>() == 4);
const _: () = assert!(core::mem::offset_of!(HdmiVendorAnyInfoframeAny, version) == 4);
const _: () = assert!(core::mem::offset_of!(HdmiVendorAnyInfoframeAny, length) == 5);
const _: () = assert!(core::mem::offset_of!(HdmiVendorAnyInfoframeAny, oui) == 8);
const _: () = assert!(size_of::<HdmiVendorAnyInfoframe>() == 24);
const _: () = assert!(size_of::<HdmiInfoframe>() == 60);
