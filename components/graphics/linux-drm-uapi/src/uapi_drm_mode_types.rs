// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/uapi/drm/drm_mode.h`

use core::{
    ffi::c_char,
    mem::{ManuallyDrop, size_of},
};

#[repr(C)]
/// Display mode timing, type flags, and human-readable name exchanged by DRM mode ioctls.
pub struct DrmModeModeinfo {
    /// Pixel clock frequency in kHz.
    pub clock: u32,
    /// Horizontal active display width in pixels.
    pub hdisplay: u16,
    /// Horizontal sync start position in pixels from the start of the line.
    pub hsync_start: u16,
    /// Horizontal sync end position in pixels from the start of the line.
    pub hsync_end: u16,
    /// Total horizontal line length, including blanking, in pixels.
    pub htotal: u16,
    /// Horizontal skew in pixels when `DRM_MODE_FLAG_HSKEW` is set.
    pub hskew: u16,
    /// Vertical active display height in lines.
    pub vdisplay: u16,
    /// Vertical sync start line measured from the start of the frame.
    pub vsync_start: u16,
    /// Vertical sync end line measured from the start of the frame.
    pub vsync_end: u16,
    /// Total vertical frame length, including blanking, in lines.
    pub vtotal: u16,
    /// Vertical scan factor for the mode timing.
    pub vscan: u16,
    /// Approximate vertical refresh rate in Hz.
    pub vrefresh: u32,
    /// Bitmask of mode timing and format flags from the `DRM_MODE_FLAG_*` set.
    pub flags: u32,
    /// Bitmask of mode type flags from the `DRM_MODE_TYPE_*` set.
    pub r#type: u32,
    /// NUL-padded mode name, such as `"1920x1080"`, in a 32-byte character array.
    pub name: [c_char; 32],
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETRESOURCES`, returning card mode objects and size limits.
pub struct DrmModeCardRes {
    /// User pointer to a `u32` array receiving framebuffer object IDs.
    pub fb_id_ptr: u64,
    /// User pointer to a `u32` array receiving CRTC object IDs.
    pub crtc_id_ptr: u64,
    /// User pointer to a `u32` array receiving connector object IDs.
    pub connector_id_ptr: u64,
    /// User pointer to a `u32` array receiving encoder object IDs.
    pub encoder_id_ptr: u64,
    /// Capacity of `fb_id_ptr` on input; total framebuffer count on output.
    pub count_fbs: u32,
    /// Capacity of `crtc_id_ptr` on input; total CRTC count on output.
    pub count_crtcs: u32,
    /// Capacity of `connector_id_ptr` on input; total connector count on output.
    pub count_connectors: u32,
    /// Capacity of `encoder_id_ptr` on input; total encoder count on output.
    pub count_encoders: u32,
    /// Minimum supported horizontal display width in pixels.
    pub min_width: u32,
    /// Maximum supported horizontal display width in pixels.
    pub max_width: u32,
    /// Minimum supported vertical display height in pixels.
    pub min_height: u32,
    /// Maximum supported vertical display height in pixels.
    pub max_height: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETCRTC` and `DRM_IOCTL_MODE_SETCRTC`.
pub struct DrmModeCrtc {
    /// User pointer to a `u32` array of connector IDs driven by the CRTC.
    pub set_connectors_ptr: u64,
    /// Number of connector IDs in `set_connectors_ptr`.
    pub count_connectors: u32,
    /// Mode object ID of the CRTC.
    pub crtc_id: u32,
    /// Mode object ID of the framebuffer to scan out, or zero to disable the CRTC.
    pub fb_id: u32,
    /// Horizontal offset in pixels of the mode within the framebuffer.
    pub x: u32,
    /// Vertical offset in pixels of the mode within the framebuffer.
    pub y: u32,
    /// Number of entries in each CRTC gamma lookup table.
    pub gamma_size: u32,
    /// Non-zero when `mode` contains valid timing information.
    pub mode_valid: u32,
    /// Display mode currently programmed on, or requested for, the CRTC.
    pub mode: DrmModeModeinfo,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_SETPLANE`, programming a plane's source and destination.
pub struct DrmModeSetPlane {
    /// Mode object ID of the plane to configure.
    pub plane_id: u32,
    /// Mode object ID of the destination CRTC, or zero to disable the plane.
    pub crtc_id: u32,
    /// Mode object ID of the source framebuffer, or zero to disable the plane.
    pub fb_id: u32,
    /// Presentation flags such as `DRM_MODE_PRESENT_TOP_FIELD` and `_BOTTOM_FIELD`.
    pub flags: u32,
    /// Signed horizontal destination coordinate on the CRTC in pixels; may be negative.
    pub crtc_x: i32,
    /// Signed vertical destination coordinate on the CRTC in pixels; may be negative.
    pub crtc_y: i32,
    /// Destination rectangle width on the CRTC in pixels.
    pub crtc_w: u32,
    /// Destination rectangle height on the CRTC in pixels.
    pub crtc_h: u32,
    /// Source rectangle left coordinate in 16.16 unsigned fixed-point pixels.
    pub src_x: u32,
    /// Source rectangle top coordinate in 16.16 unsigned fixed-point pixels.
    pub src_y: u32,
    /// Source rectangle height in 16.16 unsigned fixed-point pixels.
    pub src_h: u32,
    /// Source rectangle width in 16.16 unsigned fixed-point pixels.
    pub src_w: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETPLANE`, returning a plane's CRTC and format metadata.
pub struct DrmModeGetPlane {
    /// Mode object ID of the plane to query.
    pub plane_id: u32,
    /// Mode object ID of the CRTC currently driven by the plane.
    pub crtc_id: u32,
    /// Mode object ID of the framebuffer currently bound to the plane.
    pub fb_id: u32,
    /// Bitmask of CRTC indices compatible with the plane, with bit N for CRTC index N.
    pub possible_crtcs: u32,
    /// Legacy gamma table size; unused by current DRM clients.
    pub gamma_size: u32,
    /// Capacity of `format_type_ptr` on input; total format count on output.
    pub count_format_types: u32,
    /// User pointer to a `u32` array receiving supported DRM fourcc pixel formats.
    pub format_type_ptr: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETPLANERESOURCES`, listing plane object IDs.
pub struct DrmModeGetPlaneRes {
    /// User pointer to a `u32` array receiving plane mode object IDs.
    pub plane_id_ptr: u64,
    /// Capacity of `plane_id_ptr` on input; total plane count on output.
    pub count_planes: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETENCODER`, returning an encoder's routing metadata.
pub struct DrmModeGetEncoder {
    /// Mode object ID of the encoder to query.
    pub encoder_id: u32,
    /// Encoder type code from the `DRM_MODE_ENCODER_*` set.
    pub encoder_type: u32,
    /// Mode object ID of the CRTC currently driven by the encoder.
    pub crtc_id: u32,
    /// Bitmask of CRTC indices that the encoder can drive.
    pub possible_crtcs: u32,
    /// Bitmask of encoder indices that can clone this encoder's output.
    pub possible_clones: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETCONNECTOR`, returning connector capabilities and state.
pub struct DrmModeGetConnector {
    /// User pointer to a `u32` array receiving compatible encoder object IDs.
    pub encoders_ptr: u64,
    /// User pointer to a `DrmModeModeinfo` array receiving supported display modes.
    pub modes_ptr: u64,
    /// User pointer to a `u32` array receiving property object IDs.
    pub props_ptr: u64,
    /// User pointer to a `u64` array receiving values for `props_ptr`.
    pub prop_values_ptr: u64,
    /// Capacity of `modes_ptr` on input; count on output. Zero probes as DRM master.
    pub count_modes: u32,
    /// Capacity of `props_ptr` on input; total property count on output.
    pub count_props: u32,
    /// Capacity of `encoders_ptr` on input; total encoder count on output.
    pub count_encoders: u32,
    /// Mode object ID of the encoder currently connected to the connector.
    pub encoder_id: u32,
    /// Mode object ID of the connector being queried.
    pub connector_id: u32,
    /// Connector type code from the `DRM_MODE_CONNECTOR_*` set.
    pub connector_type: u32,
    /// Per-type connector index that is unique across the device's connectors.
    pub connector_type_id: u32,
    /// Physical connection state reported by the connector status enumeration.
    pub connection: u32,
    /// Physical width of the connected sink in millimeters.
    pub mm_width: u32,
    /// Physical height of the connected sink in millimeters.
    pub mm_height: u32,
    /// Subpixel ordering of the connected sink.
    pub subpixel: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

#[repr(C)]
/// One enumerated numeric value and symbolic name for an enum or bitmask property.
pub struct DrmModePropertyEnum {
    /// Numeric value represented by this entry.
    pub value: u64,
    /// NUL-padded symbolic name of the entry in a 32-byte character array.
    pub name: [c_char; 32],
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETPROPERTY`, returning property type and allowed values.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeGetProperty {
    /// User pointer to a `u64` array receiving property values or range bounds.
    pub values_ptr: u64,
    /// User pointer to a `DrmModePropertyEnum` array receiving enum or bitmask entries.
    pub enum_blob_ptr: u64,
    /// Mode object ID of the property to query.
    pub prop_id: u32,
    /// Bitmask of property flags from the `DRM_MODE_PROP_*` set.
    pub flags: u32,
    /// NUL-padded symbolic property name in a 32-byte character array.
    pub name: [c_char; 32],
    /// Capacity of `values_ptr` on input; total value count on output.
    pub count_values: u32,
    /// Capacity of `enum_blob_ptr` on input; total enum entry count on output.
    pub count_enum_blobs: u32,
}

#[repr(C)]
/// Arguments for the legacy `DRM_IOCTL_MODE_SETPROPERTY` connector property ioctl.
pub struct DrmModeConnectorSetProperty {
    /// New value to assign to the connector property.
    pub value: u64,
    /// Mode object ID of the property to update.
    pub prop_id: u32,
    /// Mode object ID of the connector whose property is updated.
    pub connector_id: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_OBJ_GETPROPERTIES` on any property-bearing mode object.
pub struct DrmModeObjGetProperties {
    /// User pointer to a `u32` array receiving property object IDs.
    pub props_ptr: u64,
    /// User pointer to a `u64` array receiving values for `props_ptr`.
    pub prop_values_ptr: u64,
    /// Capacity of `props_ptr` on input; total property count on output.
    pub count_props: u32,
    /// Mode object ID of the object whose properties are queried.
    pub obj_id: u32,
    /// Mode object type discriminator from the `DRM_MODE_OBJECT_*` set.
    pub obj_type: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_OBJ_SETPROPERTY` on a property-bearing mode object.
pub struct DrmModeObjSetProperty {
    /// New value to assign to the selected property.
    pub value: u64,
    /// Mode object ID of the property to update.
    pub prop_id: u32,
    /// Mode object ID of the object whose property is updated.
    pub obj_id: u32,
    /// Mode object type discriminator from the `DRM_MODE_OBJECT_*` set.
    pub obj_type: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETPROPBLOB`, copying a property blob to user space.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeGetBlob {
    /// Mode object ID of the property blob to read.
    pub blob_id: u32,
    /// Capacity of `data` on input; actual blob length in bytes on output.
    pub length: u32,
    /// User pointer to the buffer receiving the blob bytes.
    pub data: u64,
}

#[repr(C)]
/// Arguments for the legacy `DRM_IOCTL_MODE_ADDFB` and `GETFB` framebuffer ioctls.
pub struct DrmModeFbCmd {
    /// Mode object ID assigned to or requested for the framebuffer.
    pub fb_id: u32,
    /// Visible framebuffer width in pixels.
    pub width: u32,
    /// Visible framebuffer height in pixels.
    pub height: u32,
    /// Row stride in bytes.
    pub pitch: u32,
    /// Bits per pixel used for scanout.
    pub bpp: u32,
    /// Legacy color depth in bits per pixel.
    pub depth: u32,
    /// Driver-specific GEM buffer handle backing plane zero.
    pub handle: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_ADDFB2` and `GETFB2`, supporting up to four planes.
pub struct DrmModeFbCmd2 {
    /// Mode object ID assigned to or requested for the framebuffer.
    pub fb_id: u32,
    /// Visible framebuffer width in pixels.
    pub width: u32,
    /// Visible framebuffer height in pixels.
    pub height: u32,
    /// DRM fourcc pixel format code.
    pub pixel_format: u32,
    /// Framebuffer flags such as `DRM_MODE_FB_INTERLACED` and `DRM_MODE_FB_MODIFIERS`.
    pub flags: u32,
    /// GEM buffer handles for up to four planes; unused entries are zero.
    pub handles: [u32; 4],
    /// Row stride in bytes for each plane.
    pub pitches: [u32; 4],
    /// Byte offset of each plane within its GEM buffer.
    pub offsets: [u32; 4],
    /// Per-plane format modifiers; all used planes must share the same modifier.
    pub modifier: [u64; 4],
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_DIRTYFB`, notifying the driver of modified framebuffer regions.
pub struct DrmModeFbDirtyCmd {
    /// Mode object ID of the framebuffer that has changed.
    pub fb_id: u32,
    /// Dirty-region flags from the `DRM_MODE_FB_DIRTY_*` set.
    pub flags: u32,
    /// Single color used to fill annotated dirty regions.
    pub color: u32,
    /// Number of `DrmClipRect` entries referenced by `clips_ptr`.
    pub num_clips: u32,
    /// User pointer to the array of dirty clip rectangles.
    pub clips_ptr: u64,
}

#[repr(C)]
/// Deprecated argument for `DRM_IOCTL_MODE_ATTACHMODE` and `DETACHMODE`.
pub struct DrmModeModeCmd {
    /// Mode object ID of the connector receiving or losing the mode.
    pub connector_id: u32,
    /// Display mode to attach or detach.
    pub mode: DrmModeModeinfo,
}

#[repr(C)]
/// Arguments for the legacy `DRM_IOCTL_MODE_CURSOR` cursor ioctl.
pub struct DrmModeCursor {
    /// Cursor operation bitmask using `DRM_MODE_CURSOR_BO` and `DRM_MODE_CURSOR_MOVE`.
    pub flags: u32,
    /// Mode object ID of the CRTC that displays the cursor.
    pub crtc_id: u32,
    /// Signed horizontal cursor position relative to the CRTC in pixels.
    pub x: i32,
    /// Signed vertical cursor position relative to the CRTC in pixels.
    pub y: i32,
    /// Cursor image width in pixels when uploading a new image.
    pub width: u32,
    /// Cursor image height in pixels when uploading a new image.
    pub height: u32,
    /// GEM buffer handle for the cursor image, or zero to disable the cursor.
    pub handle: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_CURSOR2`, adding cursor hotspot coordinates.
pub struct DrmModeCursor2 {
    /// Cursor operation bitmask using `DRM_MODE_CURSOR_BO` and `DRM_MODE_CURSOR_MOVE`.
    pub flags: u32,
    /// Mode object ID of the CRTC that displays the cursor.
    pub crtc_id: u32,
    /// Signed horizontal cursor position relative to the CRTC in pixels.
    pub x: i32,
    /// Signed vertical cursor position relative to the CRTC in pixels.
    pub y: i32,
    /// Cursor image width in pixels when uploading a new image.
    pub width: u32,
    /// Cursor image height in pixels when uploading a new image.
    pub height: u32,
    /// GEM buffer handle for the cursor image, or zero to disable the cursor.
    pub handle: u32,
    /// Signed horizontal hotspot coordinate within the cursor image in pixels.
    pub hot_x: i32,
    /// Signed vertical hotspot coordinate within the cursor image in pixels.
    pub hot_y: i32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GETGAMMA` and `DRM_IOCTL_MODE_SETGAMMA`.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeCrtcLut {
    /// Mode object ID of the CRTC whose gamma table is accessed.
    pub crtc_id: u32,
    /// Number of entries in each channel's gamma lookup table.
    pub gamma_size: u32,
    /// User pointer to the `u16` red-channel lookup table.
    pub red: u64,
    /// User pointer to the `u16` green-channel lookup table.
    pub green: u64,
    /// User pointer to the `u16` blue-channel lookup table.
    pub blue: u64,
}

#[repr(C)]
/// A 3x3 color transformation matrix in S31.32 sign-magnitude fixed-point format.
pub struct DrmColorCtm {
    /// Nine row-major S31.32 sign-magnitude coefficients.
    pub matrix: [u64; 9],
}

#[repr(C)]
/// A 3x4 affine color transformation matrix in S31.32 sign-magnitude fixed-point format.
pub struct DrmColorCtm3x4 {
    /// Twelve S31.32 sign-magnitude coefficients for the 3x4 color transformation matrix.
    pub matrix: [u64; 12],
}

#[repr(C)]
/// One 16-bit-per-channel entry in a color lookup table property blob.
pub struct DrmColorLut {
    /// Red-channel value mapped linearly from `0x0000` (0.0) to `0xffff` (1.0).
    pub red: u16,
    /// Green-channel value mapped linearly from `0x0000` (0.0) to `0xffff` (1.0).
    pub green: u16,
    /// Blue-channel value mapped linearly from `0x0000` (0.0) to `0xffff` (1.0).
    pub blue: u16,
    /// Padding reserved by the UAPI; callers must set this field to zero.
    pub reserved: u16,
}

#[repr(C)]
/// One 32-bit-per-channel entry in a high-precision color lookup table property blob.
pub struct DrmColorLut32 {
    /// Red-channel value mapped linearly from `0` (0.0) to `u32::MAX` (1.0).
    pub red: u32,
    /// Green-channel value mapped linearly from `0` (0.0) to `u32::MAX` (1.0).
    pub green: u32,
    /// Blue-channel value mapped linearly from `0` (0.0) to `u32::MAX` (1.0).
    pub blue: u32,
    /// Padding reserved by the UAPI; callers must set this field to zero.
    pub reserved: u32,
}

#[repr(C)]
/// One suggested source size in pixels for a plane's immutable `SIZE_HINTS` blob.
pub struct DrmPlaneSizeHint {
    /// Suggested source width in pixels.
    pub width: u16,
    /// Suggested source height in pixels.
    pub height: u16,
}

#[repr(C)]
/// CIE chromaticity coordinates for one RGB display primary in an HDR infoframe.
pub struct HdrMetadataInfoframeDisplayPrimaries {
    /// CIE x coordinate in units of 0.00002, from 0.0 to 1.0.
    pub x: u16,
    /// CIE y coordinate in units of 0.00002, from 0.0 to 1.0.
    pub y: u16,
}

#[repr(C)]
/// CIE chromaticity coordinates for the white point in an HDR infoframe.
pub struct HdrMetadataInfoframeWhitePoint {
    /// CIE x coordinate in units of 0.00002, from 0.0 to 1.0.
    pub x: u16,
    /// CIE y coordinate in units of 0.00002, from 0.0 to 1.0.
    pub y: u16,
}

#[repr(C)]
/// Static HDR metadata infoframe layout defined by CTA-861.G.
pub struct HdrMetadataInfoframe {
    /// Electro-Optical Transfer Function code for the stream.
    pub eotf: u8,
    /// Static metadata descriptor ID.
    pub metadata_type: u8,
    /// RGB display primaries, each encoded in CTA-861 chromaticity units.
    pub display_primaries: [HdrMetadataInfoframeDisplayPrimaries; 3],
    /// White point chromaticity in CTA-861 units.
    pub white_point: HdrMetadataInfoframeWhitePoint,
    /// Maximum mastering-display luminance in cd/m² with a resolution of 1 cd/m².
    pub max_display_mastering_luminance: u16,
    /// Minimum mastering-display luminance in cd/m² with a resolution of 0.0001 cd/m².
    pub min_display_mastering_luminance: u16,
    /// Maximum Content Light Level in cd/m² with a resolution of 1 cd/m².
    pub max_cll: u16,
    /// Maximum Frame Average Light Level in cd/m² with a resolution of 1 cd/m².
    pub max_fall: u16,
}

#[repr(C)]
/// Anonymous union storing the type-specific HDR metadata payload.
///
/// # Safety
///
/// Only `hdmi_metadata_type1` is currently defined. Callers must select a
/// valid payload variant using the preceding `HdrOutputMetadata::metadata_type`
/// discriminator and must only read an initialized member.
pub union HdrOutputMetadataAnon4 {
    /// CTA-861 static HDR metadata infoframe for HDMI output.
    pub hdmi_metadata_type1: ManuallyDrop<HdrMetadataInfoframe>,
}

#[repr(C)]
/// Payload carried in the DRM `HDR_OUTPUT_METADATA` blob property.
pub struct HdrOutputMetadata {
    /// Static metadata descriptor ID selecting the active union payload.
    pub metadata_type: u32,
    /// Type-specific metadata payload; access only the variant selected by `metadata_type`.
    pub _anon_4: HdrOutputMetadataAnon4,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_PAGE_FLIP`, queuing a legacy page flip.
pub struct DrmModeCrtcPageFlip {
    /// Mode object ID of the CRTC to flip.
    pub crtc_id: u32,
    /// Mode object ID of the framebuffer to display after the flip.
    pub fb_id: u32,
    /// Page-flip flags such as `DRM_MODE_PAGE_FLIP_EVENT` and `DRM_MODE_PAGE_FLIP_ASYNC`.
    pub flags: u32,
    /// Reserved field that callers must set to zero.
    pub reserved: u32,
    /// Opaque value returned in the completion event's `user_data` field.
    pub user_data: u64,
}

#[repr(C)]
/// Arguments for a target-sequence page flip request with optional vblank targeting.
pub struct DrmModeCrtcPageFlipTarget {
    /// Mode object ID of the CRTC to flip.
    pub crtc_id: u32,
    /// Mode object ID of the framebuffer to display after the flip.
    pub fb_id: u32,
    /// Page-flip flags, including absolute or relative target-sequence selection.
    pub flags: u32,
    /// Absolute or relative target vblank sequence; zero unless a target flag is set.
    pub sequence: u32,
    /// Opaque value returned in the completion event's `user_data` field.
    pub user_data: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_CREATE_DUMB`, allocating a linear scanout buffer.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeCreateDumb {
    /// Requested buffer height in pixels.
    pub height: u32,
    /// Requested buffer width in pixels.
    pub width: u32,
    /// Requested bits per pixel.
    pub bpp: u32,
    /// Reserved flags; callers should pass zero.
    pub flags: u32,
    /// Output GEM handle for the allocated buffer.
    pub handle: u32,
    /// Output row stride in bytes.
    pub pitch: u32,
    /// Output allocation size in bytes.
    pub size: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_MAP_DUMB`, obtaining an mmap offset for a dumb buffer.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeMapDumb {
    /// GEM handle of the dumb buffer to map.
    pub handle: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// Output fake offset to pass to `mmap`.
    pub offset: u64,
}

#[repr(C)]
/// Argument for `DRM_IOCTL_MODE_DESTROY_DUMB`, releasing a dumb buffer's GEM handle.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeDestroyDumb {
    /// GEM handle of the dumb buffer to destroy.
    pub handle: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_ATOMIC`, describing a multi-object property commit.
pub struct DrmModeAtomic {
    /// Atomic and page-flip flags from the `DRM_MODE_*` flag sets.
    pub flags: u32,
    /// Number of mode objects referenced by the flattened property arrays.
    pub count_objs: u32,
    /// User pointer to a `u32` array of mode object IDs.
    pub objs_ptr: u64,
    /// User pointer to a `u32` array giving the property count for each object.
    pub count_props_ptr: u64,
    /// User pointer to the flattened `u32` array of property object IDs.
    pub props_ptr: u64,
    /// User pointer to the flattened `u64` array of property values.
    pub prop_values_ptr: u64,
    /// Reserved field that callers must set to zero.
    pub reserved: u64,
    /// Opaque value returned in the completion event's `user_data` field.
    pub user_data: u64,
}

#[repr(C)]
/// Header of the `IN_FORMATS` property blob describing supported format modifiers.
pub struct DrmFormatModifierBlob {
    /// Blob format version; currently version 1.
    pub version: u32,
    /// Feature flags reserved for future format-blob extensions.
    pub flags: u32,
    /// Number of DRM fourcc format codes stored in the blob.
    pub count_formats: u32,
    /// Byte offset from the blob start to the `u32` format-code array.
    pub formats_offset: u32,
    /// Number of `DrmFormatModifier` entries stored in the blob.
    pub count_modifiers: u32,
    /// Byte offset from the blob start to the modifier entry array.
    pub modifiers_offset: u32,
}

#[repr(C)]
/// One modifier entry in an `IN_FORMATS` property blob.
pub struct DrmFormatModifier {
    /// Bitmask selecting formats from the plane's format list to which `modifier` applies.
    pub formats: u64,
    /// Index of the format represented by bit zero of `formats`.
    pub offset: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// Format modifier token applying to the selected formats.
    pub modifier: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_CREATEPROPBLOB`, creating a user property blob.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeCreateBlob {
    /// User pointer to the bytes to copy into the new blob.
    pub data: u64,
    /// Number of bytes to copy from `data`.
    pub length: u32,
    /// Output mode object ID of the newly created blob.
    pub blob_id: u32,
}

#[repr(C)]
/// Argument for `DRM_IOCTL_MODE_DESTROYPROPBLOB`, destroying a user-created property blob.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeDestroyBlob {
    /// Mode object ID of the blob to destroy.
    pub blob_id: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_CREATE_LEASE`, leasing mode resources to another file.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeCreateLease {
    /// User pointer to a `u32` array of mode object IDs included in the lease.
    pub object_ids: u64,
    /// Number of object IDs in `object_ids`.
    pub object_count: u32,
    /// Flags for the new lease file descriptor, such as `O_CLOEXEC`.
    pub flags: u32,
    /// Output unique identifier for the created lessee.
    pub lessee_id: u32,
    /// Output file descriptor referring to the new lessee DRM master.
    pub fd: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_LIST_LESSEES`, enumerating active lease IDs.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeListLessees {
    /// Capacity of `lessees_ptr` on input; total lessee count on output.
    pub count_lessees: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// User pointer to a `u64` array receiving lessee identifiers.
    pub lessees_ptr: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_GET_LEASE`, enumerating objects leased to a lessee.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeGetLease {
    /// Capacity of `objects_ptr` on input; total leased object count on output.
    pub count_objects: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// User pointer to a `u32` array receiving leased mode object IDs.
    pub objects_ptr: u64,
}

#[repr(C)]
/// Argument for `DRM_IOCTL_MODE_REVOKE_LEASE`, revoking a lessee's mode resources.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmModeRevokeLease {
    /// Unique identifier of the lessee to revoke.
    pub lessee_id: u32,
}

#[repr(C)]
/// Two-dimensional rectangle used by DRM atomic damage-clip blobs.
pub struct DrmModeRect {
    /// Inclusive left horizontal coordinate.
    pub x1: i32,
    /// Inclusive top vertical coordinate.
    pub y1: i32,
    /// Exclusive right horizontal coordinate.
    pub x2: i32,
    /// Exclusive bottom vertical coordinate.
    pub y2: i32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODE_CLOSEFB`, closing a framebuffer for the calling file.
pub struct DrmModeClosefb {
    /// Mode object ID of the framebuffer to close.
    pub fb_id: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

/// Signal subconnector type reported by a multi-mode connector.
pub type DrmModeSubconnector = u32;
/// Automatically select the subconnector for a multi-signal connector.
pub const DRM_MODE_SUBCONNECTOR_AUTOMATIC: DrmModeSubconnector = 0;
/// Unknown or unspecified subconnector signal type.
pub const DRM_MODE_SUBCONNECTOR_UNKNOWN: DrmModeSubconnector = 0;
/// Analog VGA output over a multi-signal connector.
pub const DRM_MODE_SUBCONNECTOR_VGA: DrmModeSubconnector = 1;
/// Single-link digital DVI output.
pub const DRM_MODE_SUBCONNECTOR_DVID: DrmModeSubconnector = 3;
/// Analog DVI output.
pub const DRM_MODE_SUBCONNECTOR_DVIA: DrmModeSubconnector = 4;
/// Composite analog video output.
pub const DRM_MODE_SUBCONNECTOR_COMPOSITE: DrmModeSubconnector = 5;
/// S-Video analog video output.
pub const DRM_MODE_SUBCONNECTOR_SVIDEO: DrmModeSubconnector = 6;
/// Analog component video output in YPbPr or RGB form.
pub const DRM_MODE_SUBCONNECTOR_COMPONENT: DrmModeSubconnector = 8;
/// SCART RGB video output.
pub const DRM_MODE_SUBCONNECTOR_SCART: DrmModeSubconnector = 9;
/// DisplayPort output.
pub const DRM_MODE_SUBCONNECTOR_DISPLAYPORT: DrmModeSubconnector = 10;
/// HDMI type-A output.
pub const DRM_MODE_SUBCONNECTOR_HDMIA: DrmModeSubconnector = 11;
/// Native signal protocol of the connector.
pub const DRM_MODE_SUBCONNECTOR_NATIVE: DrmModeSubconnector = 15;
/// Wireless display link.
pub const DRM_MODE_SUBCONNECTOR_WIRELESS: DrmModeSubconnector = 18;

const _: () = assert!(size_of::<DrmModeModeinfo>() == 68);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, clock) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, hdisplay) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, hsync_start) == 6);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, hsync_end) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, htotal) == 10);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, hskew) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, vdisplay) == 14);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, vsync_start) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, vsync_end) == 18);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, vtotal) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, vscan) == 22);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, vrefresh) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, flags) == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, r#type) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeModeinfo, name) == 36);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(size_of::<DrmModeCardRes>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, fb_id_ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, crtc_id_ptr) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, connector_id_ptr) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, encoder_id_ptr) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, count_fbs) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, count_crtcs) == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, count_connectors) == 40);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, count_encoders) == 44);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, min_width) == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, max_width) == 52);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, min_height) == 56);
const _: () = assert!(core::mem::offset_of!(DrmModeCardRes, max_height) == 60);
const _: () = assert!(size_of::<DrmModeCrtc>() == 104);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, set_connectors_ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, count_connectors) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, crtc_id) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, fb_id) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, x) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, y) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, gamma_size) == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, mode_valid) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, mode) == 36);
const _: () = assert!(size_of::<DrmModeModeinfo>() == 68);
const _: () = assert!(size_of::<DrmModeSetPlane>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, plane_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, crtc_id) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, fb_id) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, flags) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, crtc_x) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, crtc_y) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, crtc_w) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, crtc_h) == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, src_x) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, src_y) == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, src_h) == 40);
const _: () = assert!(core::mem::offset_of!(DrmModeSetPlane, src_w) == 44);
const _: () = assert!(size_of::<DrmModeGetPlane>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, plane_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, crtc_id) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, fb_id) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, possible_crtcs) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, gamma_size) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, count_format_types) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlane, format_type_ptr) == 24);
const _: () = assert!(size_of::<DrmModeGetPlaneRes>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlaneRes, plane_id_ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetPlaneRes, count_planes) == 8);
const _: () = assert!(size_of::<DrmModeGetEncoder>() == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeGetEncoder, encoder_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetEncoder, encoder_type) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeGetEncoder, crtc_id) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeGetEncoder, possible_crtcs) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeGetEncoder, possible_clones) == 16);
const _: () = assert!(size_of::<DrmModeGetConnector>() == 80);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, encoders_ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, modes_ptr) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, props_ptr) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, prop_values_ptr) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, count_modes) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, count_props) == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, count_encoders) == 40);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, encoder_id) == 44);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connector_id) == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connector_type) == 52);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connector_type_id) == 56);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connection) == 60);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, mm_width) == 64);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, mm_height) == 68);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, subpixel) == 72);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, pad) == 76);
const _: () = assert!(size_of::<DrmModePropertyEnum>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmModePropertyEnum, value) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModePropertyEnum, name) == 8);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(size_of::<DrmModeGetProperty>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, values_ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, enum_blob_ptr) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, prop_id) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, flags) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, name) == 24);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, count_values) == 56);
const _: () = assert!(core::mem::offset_of!(DrmModeGetProperty, count_enum_blobs) == 60);
const _: () = assert!(size_of::<DrmModeConnectorSetProperty>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeConnectorSetProperty, value) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeConnectorSetProperty, prop_id) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeConnectorSetProperty, connector_id) == 12);
const _: () = assert!(size_of::<DrmModeObjGetProperties>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeObjGetProperties, props_ptr) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeObjGetProperties, prop_values_ptr) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeObjGetProperties, count_props) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeObjGetProperties, obj_id) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeObjGetProperties, obj_type) == 24);
const _: () = assert!(size_of::<DrmModeObjSetProperty>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeObjSetProperty, value) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeObjSetProperty, prop_id) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeObjSetProperty, obj_id) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeObjSetProperty, obj_type) == 16);
const _: () = assert!(size_of::<DrmModeGetBlob>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeGetBlob, blob_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetBlob, length) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeGetBlob, data) == 8);
const _: () = assert!(size_of::<DrmModeFbCmd>() == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, fb_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, width) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, height) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, pitch) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, bpp) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, depth) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd, handle) == 24);
const _: () = assert!(size_of::<DrmModeFbCmd2>() == 104);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, fb_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, width) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, height) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, pixel_format) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, flags) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, handles) == 20);
const _: () = assert!(size_of::<[u32; 4]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, pitches) == 36);
const _: () = assert!(size_of::<[u32; 4]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, offsets) == 52);
const _: () = assert!(size_of::<[u32; 4]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, modifier) == 72);
const _: () = assert!(size_of::<[u64; 4]>() == 32);
const _: () = assert!(size_of::<DrmModeFbDirtyCmd>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeFbDirtyCmd, fb_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeFbDirtyCmd, flags) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeFbDirtyCmd, color) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeFbDirtyCmd, num_clips) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeFbDirtyCmd, clips_ptr) == 16);
const _: () = assert!(size_of::<DrmModeModeCmd>() == 72);
const _: () = assert!(core::mem::offset_of!(DrmModeModeCmd, connector_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeModeCmd, mode) == 4);
const _: () = assert!(size_of::<DrmModeModeinfo>() == 68);
const _: () = assert!(size_of::<DrmModeCursor>() == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, flags) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, crtc_id) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, x) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, y) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, width) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, height) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor, handle) == 24);
const _: () = assert!(size_of::<DrmModeCursor2>() == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, flags) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, crtc_id) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, x) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, y) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, width) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, height) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, handle) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, hot_x) == 28);
const _: () = assert!(core::mem::offset_of!(DrmModeCursor2, hot_y) == 32);
const _: () = assert!(size_of::<DrmModeCrtcLut>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcLut, crtc_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcLut, gamma_size) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcLut, red) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcLut, green) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcLut, blue) == 24);
const _: () = assert!(size_of::<DrmColorCtm>() == 72);
const _: () = assert!(core::mem::offset_of!(DrmColorCtm, matrix) == 0);
const _: () = assert!(size_of::<[u64; 9]>() == 72);
const _: () = assert!(size_of::<DrmColorCtm3x4>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmColorCtm3x4, matrix) == 0);
const _: () = assert!(size_of::<[u64; 12]>() == 96);
const _: () = assert!(size_of::<DrmColorLut>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmColorLut, red) == 0);
const _: () = assert!(core::mem::offset_of!(DrmColorLut, green) == 2);
const _: () = assert!(core::mem::offset_of!(DrmColorLut, blue) == 4);
const _: () = assert!(core::mem::offset_of!(DrmColorLut, reserved) == 6);
const _: () = assert!(size_of::<DrmColorLut32>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmColorLut32, red) == 0);
const _: () = assert!(core::mem::offset_of!(DrmColorLut32, green) == 4);
const _: () = assert!(core::mem::offset_of!(DrmColorLut32, blue) == 8);
const _: () = assert!(core::mem::offset_of!(DrmColorLut32, reserved) == 12);
const _: () = assert!(size_of::<DrmPlaneSizeHint>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmPlaneSizeHint, width) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPlaneSizeHint, height) == 2);
const _: () = assert!(size_of::<HdrMetadataInfoframeDisplayPrimaries>() == 4);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframeDisplayPrimaries, x) == 0);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframeDisplayPrimaries, y) == 2);
const _: () = assert!(size_of::<HdrMetadataInfoframeWhitePoint>() == 4);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframeWhitePoint, x) == 0);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframeWhitePoint, y) == 2);
const _: () = assert!(size_of::<HdrMetadataInfoframe>() == 26);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframe, eotf) == 0);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframe, metadata_type) == 1);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframe, display_primaries) == 2);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframe, white_point) == 14);
const _: () =
    assert!(core::mem::offset_of!(HdrMetadataInfoframe, max_display_mastering_luminance) == 18);
const _: () =
    assert!(core::mem::offset_of!(HdrMetadataInfoframe, min_display_mastering_luminance) == 20);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframe, max_cll) == 22);
const _: () = assert!(core::mem::offset_of!(HdrMetadataInfoframe, max_fall) == 24);
const _: () = assert!(size_of::<HdrOutputMetadataAnon4>() == 26);
const _: () = assert!(size_of::<HdrOutputMetadata>() == 32);
const _: () = assert!(core::mem::offset_of!(HdrOutputMetadata, metadata_type) == 0);
const _: () = assert!(core::mem::offset_of!(HdrOutputMetadata, _anon_4) == 4);
const _: () = assert!(size_of::<DrmModeCrtcPageFlip>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlip, crtc_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlip, fb_id) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlip, flags) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlip, reserved) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlip, user_data) == 16);
const _: () = assert!(size_of::<DrmModeCrtcPageFlipTarget>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlipTarget, crtc_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlipTarget, fb_id) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlipTarget, flags) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlipTarget, sequence) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtcPageFlipTarget, user_data) == 16);
const _: () = assert!(size_of::<DrmModeCreateDumb>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, height) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, width) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, bpp) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, flags) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, handle) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, pitch) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateDumb, size) == 24);
const _: () = assert!(size_of::<DrmModeMapDumb>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeMapDumb, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeMapDumb, pad) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeMapDumb, offset) == 8);
const _: () = assert!(size_of::<DrmModeDestroyDumb>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeDestroyDumb, handle) == 0);
const _: () = assert!(size_of::<DrmModeAtomic>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, flags) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, count_objs) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, objs_ptr) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, count_props_ptr) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, props_ptr) == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, prop_values_ptr) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, reserved) == 40);
const _: () = assert!(core::mem::offset_of!(DrmModeAtomic, user_data) == 48);
const _: () = assert!(size_of::<DrmFormatModifierBlob>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifierBlob, version) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifierBlob, flags) == 4);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifierBlob, count_formats) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifierBlob, formats_offset) == 12);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifierBlob, count_modifiers) == 16);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifierBlob, modifiers_offset) == 20);
const _: () = assert!(size_of::<DrmFormatModifier>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifier, formats) == 0);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifier, offset) == 8);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifier, pad) == 12);
const _: () = assert!(core::mem::offset_of!(DrmFormatModifier, modifier) == 16);
const _: () = assert!(size_of::<DrmModeCreateBlob>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateBlob, data) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateBlob, length) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateBlob, blob_id) == 12);
const _: () = assert!(size_of::<DrmModeDestroyBlob>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeDestroyBlob, blob_id) == 0);
const _: () = assert!(size_of::<DrmModeCreateLease>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateLease, object_ids) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateLease, object_count) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateLease, flags) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateLease, lessee_id) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCreateLease, fd) == 20);
const _: () = assert!(size_of::<DrmModeListLessees>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeListLessees, count_lessees) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeListLessees, pad) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeListLessees, lessees_ptr) == 8);
const _: () = assert!(size_of::<DrmModeGetLease>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeGetLease, count_objects) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeGetLease, pad) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeGetLease, objects_ptr) == 8);
const _: () = assert!(size_of::<DrmModeRevokeLease>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeRevokeLease, lessee_id) == 0);
const _: () = assert!(size_of::<DrmModeRect>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeRect, x1) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeRect, y1) == 4);
const _: () = assert!(core::mem::offset_of!(DrmModeRect, x2) == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeRect, y2) == 12);
const _: () = assert!(size_of::<DrmModeClosefb>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmModeClosefb, fb_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModeClosefb, pad) == 4);
