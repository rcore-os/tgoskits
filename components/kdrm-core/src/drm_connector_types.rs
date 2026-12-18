// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_connector.h`

use core::{
    ffi::{c_char, c_void},
    mem::{align_of, size_of},
};

use drm_kapi::{
    gem_memory::NotifierBlock,
    types::{Kref, ListHead, LlistNode, Mutex},
};

use crate::{
    drm_atomic_types::{DrmAtomicCommit, DrmCrtcCommit},
    drm_crtc_types::DrmCrtc,
    drm_device_types::DrmDevice,
    drm_encoder_types::DrmEncoder,
    drm_mode_object_types::{DrmModeObject, DrmObjectProperties},
    drm_modes_types::{DrmDisplayMode, DrmModeStatus},
    drm_modeset_helper_vtables_types::DrmConnectorHelperFuncs,
    drm_print_types::DrmPrinter,
    drm_property_types::{DrmProperty, DrmPropertyBlob},
    hdmi_types::{HdmiInfoframe, HdmiPictureAspect, HdrSinkMetadata},
    uapi_drm_mode_types::DrmModeSubconnector,
};

/// HDMI sink scrambling capabilities advertised through SCDC.
#[repr(C)]
pub struct DrmScrambling {
    /// Whether TMDS scrambling is supported above 340 MHz.
    pub supported: bool,
    /// Whether TMDS scrambling is supported at or below 340 MHz.
    pub low_rates: bool,
}

/// Status and Control Data Channel capabilities of an HDMI 2.0 sink; zero for HDMI 1.4.
#[repr(C)]
pub struct DrmScdc {
    /// Whether the sink implements the SCDC register interface.
    pub supported: bool,
    /// Whether the sink can issue SCDC read requests.
    pub read_request: bool,
    /// TMDS scrambling capabilities reported by the sink.
    pub scrambling: DrmScrambling,
}

/// Display Stream Compression capabilities reported by an HDMI 2.1 sink.
#[repr(C)]
pub struct DrmHdmiDscCap {
    /// Whether the sink supports DSC 1.2.
    pub v_1p2: bool,
    /// Whether the sink supports DSC with native 4:2:0 compression.
    pub native_420: bool,
    /// Whether every bits-per-pixel value is supported for compressed 4:4:4 or 4:2:2.
    pub all_bpp: bool,
    /// Highest compressed input bit depth supported by the sink (8, 10, 12, or 16 bpc).
    pub bpc_supported: u8,
    /// Maximum number of horizontal DSC slices supported by the sink.
    pub max_slices: u8,
    /// Maximum pixel clock supported per DSC slice, in MHz.
    pub clk_per_slice: i32,
    /// Maximum number of Fixed Rate Link lanes available for DSC.
    pub max_lanes: u8,
    /// Maximum Fixed Rate Link rate per lane, in Gb/s, when DSC is enabled.
    pub max_frl_rate_per_lane: u8,
    /// Maximum total DSC chunk size per line, in KiB.
    pub total_chunk_kbytes: u8,
}

/// Runtime HDMI 2.x capabilities of the connected sink, parsed from CEA and HDMI VSDBs.
#[repr(C)]
pub struct DrmHdmiInfo {
    /// SCDC support and scrambling capabilities of the sink.
    pub scdc: DrmScdc,
    /// 256-bit bitmap of CEA VICs whose modes can be driven only in YCbCr 4:2:0.
    pub y420_vdb_modes: [u64; 4],
    /// 256-bit bitmap of CEA VICs that support YCbCr 4:2:0 and regular HDMI formats.
    pub y420_cmdb_modes: [u64; 4],
    /// Bitmask of supported YCbCr 4:2:0 deep-color depths.
    pub y420_dc_modes: u8,
    /// Maximum Fixed Rate Link rate per lane advertised by the sink, in Gb/s.
    pub max_frl_rate_per_lane: u8,
    /// Maximum number of Fixed Rate Link lanes supported by the sink.
    pub max_lanes: u8,
    /// Display Stream Compression capabilities of the sink.
    pub dsc_cap: DrmHdmiDscCap,
}

/// Vertical refresh-rate limits parsed from an EDID monitor range descriptor.
#[repr(C)]
pub struct DrmMonitorRangeInfo {
    /// Minimum supported vertical refresh rate, in Hz.
    pub min_vfreq: u16,
    /// Maximum supported vertical refresh rate, in Hz.
    pub max_vfreq: u16,
}

/// Display luminance bounds derived from HDR static metadata or an AMD VSDB.
#[repr(C)]
pub struct DrmLuminanceRangeInfo {
    /// Minimum luminance value encoded by the source display metadata.
    pub min_luminance: u32,
    /// Maximum luminance value encoded by the source display metadata.
    pub max_luminance: u32,
}

/// AMD vendor-specific data parsed from CTA-861 EDID extensions.
#[repr(C)]
pub struct DrmAmdVsdbInfo {
    /// AMD VSDB payload version; version 3 is currently recognized.
    pub version: u8,
    /// Whether AMD FreeSync replay mode is supported.
    pub replay_mode: bool,
    /// Two-bit panel type field from the AMD VSDB capability byte.
    pub panel_type: u8,
    /// Primary luminance range advertised in the AMD VSDB.
    pub luminance_range1: DrmLuminanceRangeInfo,
    /// Secondary luminance range advertised in the AMD VSDB.
    pub luminance_range2: DrmLuminanceRangeInfo,
}

/// Runtime characteristics and limits of the connected display sink.
#[repr(C)]
pub struct DrmDisplayInfo {
    /// Physical display width, in millimeters.
    pub width_mm: u32,
    /// Physical display height, in millimeters.
    pub height_mm: u32,
    /// Maximum bits per color channel supported by the sink.
    pub bpc: u32,
    /// Panel subpixel arrangement from the EDID or a driver override.
    pub subpixel_order: SubpixelOrder,
    /// Orientation of an internal panel relative to the device casing.
    pub panel_orientation: i32,
    /// Bitmask of HDMI output color formats supported by the sink.
    pub color_formats: u32,
    /// Pointer to the array of MEDIA_BUS_FMT pixel encodings supported on the link, or null.
    pub bus_formats: *mut u32,
    /// Number of entries in `bus_formats`.
    pub num_bus_formats: u32,
    /// Bitmask of bus signal polarity and sampling flags.
    pub bus_flags: u32,
    /// Maximum TMDS clock rate supported by the sink, in kHz; 0 means undefined.
    pub max_tmds_clock: i32,
    /// Whether the sink is a dual-link DVI display.
    pub dvi_dual: bool,
    /// Whether the sink is an HDMI device rather than DVI.
    pub is_hdmi: bool,
    /// Whether the sink advertises audio support.
    pub has_audio: bool,
    /// Whether the sink supports HDMI vendor-specific infoframes.
    pub has_hdmi_infoframe: bool,
    /// Whether the sink can select between full and limited RGB quantization ranges.
    pub rgb_quant_range_selectable: bool,
    /// Bitmask of HDMI deep-color modes supported for RGB 4:4:4 output.
    pub edid_hdmi_rgb444_dc_modes: u8,
    /// Bitmask of HDMI deep-color modes supported for YCbCr 4:4:4 output.
    pub edid_hdmi_ycbcr444_dc_modes: u8,
    /// CEA-861 revision advertised by the sink.
    pub cea_rev: u8,
    /// Extended HDMI 2.x capabilities reported by the sink.
    pub hdmi: DrmHdmiInfo,
    /// HDR static metadata advertised by the sink.
    pub hdr_sink_metadata: HdrSinkMetadata,
    /// Whether the display is a non-desktop device such as a head-mounted display.
    pub non_desktop: bool,
    /// Vertical refresh-rate limits parsed from the EDID monitor range descriptor.
    pub monitor_range: DrmMonitorRangeInfo,
    /// Luminance range derived from HDR static metadata.
    pub luminance_range: DrmLuminanceRangeInfo,
    /// Number of DisplayID Multi-Stream-Output streams (0 for SST, or 2 or 4).
    pub mso_stream_count: u8,
    /// Number of overlapping pixels between adjacent MSO streams (0 to 8).
    pub mso_pixel_overlap: u8,
    /// Maximum DSC target bits per pixel; 0 selects the monitor default.
    pub max_dsc_bpp: u32,
    /// Array of `vics_len` CEA VIC values used internally during EDID parsing, or null.
    pub vics: *mut u8,
    /// Number of CEA VIC entries stored in `vics`.
    pub vics_len: i32,
    /// Bitmask of EDID-based quirks queried with `drm_edid_has_quirk`.
    pub quirks: u32,
    /// HDMI CEC physical address from the VSDB, or `0xffff` when invalid.
    pub source_physical_address: u16,
    /// AMD vendor-specific display capabilities parsed from the EDID.
    pub amd_vsdb: DrmAmdVsdbInfo,
}

/// Pixel margins around the image on analog TV connectors to compensate for overscan.
#[repr(C)]
pub struct DrmConnectorTvMargins {
    /// Bottom margin, in pixels.
    pub bottom: u32,
    /// Left margin, in pixels.
    pub left: u32,
    /// Right margin, in pixels.
    pub right: u32,
    /// Top margin, in pixels.
    pub top: u32,
}

/// Mutable TV-connector settings stored in a connector atomic state.
#[repr(C)]
pub struct DrmTvConnectorState {
    /// Requested TV subconnector selection.
    pub select_subconnector: DrmModeSubconnector,
    /// Currently detected TV subconnector.
    pub subconnector: DrmModeSubconnector,
    /// TV overscan margins applied to the output image.
    pub margins: DrmConnectorTvMargins,
    /// Legacy TV mode value; interpretation is driver-specific.
    pub legacy_mode: u32,
    /// TV mode selected through the standardized TV mode property.
    pub mode: u32,
    /// Brightness setting, in percent.
    pub brightness: u32,
    /// Contrast setting, in percent.
    pub contrast: u32,
    /// Flicker-reduction strength, in percent.
    pub flicker_reduction: u32,
    /// Overscan compensation, in percent.
    pub overscan: u32,
    /// Color saturation, in percent.
    pub saturation: u32,
    /// Hue adjustment, in percent.
    pub hue: u32,
}

/// Cached state for one HDMI InfoFrame.
#[repr(C)]
pub struct DrmConnectorHdmiInfoframe {
    /// Typed AVI, HDR, SPD, vendor, or audio InfoFrame payload.
    pub data: HdmiInfoframe,
    /// Whether `data` holds a valid InfoFrame; false clears a previously set frame.
    pub set: bool,
}

/// HDMI InfoFrames tracked as part of a connector's atomic state.
#[repr(C)]
pub struct DrmConnectorHdmiStateInfoframes {
    /// AVI InfoFrame state.
    pub avi: DrmConnectorHdmiInfoframe,
    /// HDR Dynamic Range and Mastering InfoFrame state.
    pub hdr_drm: DrmConnectorHdmiInfoframe,
    /// Source Product Description InfoFrame state.
    pub spd: DrmConnectorHdmiInfoframe,
    /// HDMI vendor-specific InfoFrame state.
    pub hdmi: DrmConnectorHdmiInfoframe,
}

/// HDMI-specific output configuration and InfoFrame state.
#[repr(C)]
pub struct DrmConnectorHdmiState {
    /// Broadcast RGB mode controlling RGB quantization range selection.
    pub broadcast_rgb: DrmHdmiBroadcastRgb,
    /// AVI, HDR, SPD, and HDMI vendor InfoFrames for this state.
    pub infoframes: DrmConnectorHdmiStateInfoframes,
    /// Whether the output uses limited RGB quantization range.
    pub is_limited_range: bool,
    /// Active output bits per color channel.
    pub output_bpc: u32,
    /// Active HDMI output color format.
    pub output_format: DrmOutputColorFormat,
    /// TMDS character rate for the active mode, in Hz.
    pub tmds_char_rate: u64,
}

/// Mutable atomic state associated with a DRM connector.
#[repr(C)]
pub struct DrmConnectorState {
    /// Backpointer to the connector that owns this state.
    pub connector: *mut DrmConnector,
    /// CRTC currently assigned to the connector, or null if disabled.
    pub crtc: *mut DrmCrtc,
    /// Encoder selected to drive the connector for this state.
    pub best_encoder: *mut DrmEncoder,
    /// DisplayPort link-training status reported to userspace.
    pub link_status: DrmLinkStatus,
    /// Backpointer to the global `DrmAtomicCommit` containing this state.
    pub state: *mut DrmAtomicCommit,
    /// Pending CRTC commit preventing use-after-free; set only when `crtc` is null.
    pub commit: *mut DrmCrtcCommit,
    /// TV-specific subconnector, margins, and picture controls.
    pub tv: DrmTvConnectorState,
    /// Whether the connector participates in panel self-refresh handling.
    pub self_refresh_aware: bool,
    /// HDMI picture aspect ratio requested for the AVI InfoFrame.
    pub picture_aspect_ratio: HdmiPictureAspect,
    /// Content-type property value used in HDMI InfoFrames.
    pub content_type: u32,
    /// Protected-content type property value used for HDCP.
    pub hdcp_content_type: u32,
    /// Upscaling mode property value, typically for built-in panels.
    pub scaling_mode: u32,
    /// Content-protection request, usually for HDCP.
    pub content_protection: u32,
    /// Requested output colorimetry, such as BT.2020.
    pub colorspace: DrmColorspace,
    /// Writeback job associated with a writeback connector, or null.
    pub writeback_job: *mut c_void,
    /// Maximum bits per channel requested through userspace properties.
    pub max_requested_bpc: u8,
    /// Effective maximum bits per channel after sink and property limits.
    pub max_bpc: u8,
    /// Requested software privacy-screen state.
    pub privacy_screen_sw_state: DrmPrivacyScreenStatus,
    /// Property blob containing HDR output metadata, or null.
    pub hdr_output_metadata: *mut DrmPropertyBlob,
    /// HDMI-specific output format and InfoFrame state.
    pub hdmi: DrmConnectorHdmiState,
}

/// Driver callbacks for HDMI audio codec lifecycle and stream control.
#[repr(C)]
pub struct DrmConnectorHdmiAudioFuncs {
    /// Called when ASoC starts audio stream setup; returns 0 or a negative error code.
    pub startup: Option<unsafe extern "C" fn(*mut DrmConnector) -> i32>,
    /// Configures the HDMI encoder for an audio stream; may be called repeatedly.
    /// Returns 0 on success or a negative error code.
    pub prepare: Option<unsafe extern "C" fn(*mut DrmConnector, *mut c_void, *mut c_void) -> i32>,
    /// Shuts down the HDMI audio stream.
    pub shutdown: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Mutes or unmutes an HDMI audio stream for the supplied direction.
    /// Returns 0 on success or a negative error code.
    pub mute_stream: Option<unsafe extern "C" fn(*mut DrmConnector, bool, i32) -> i32>,
}

/// Driver callbacks for HDMI CEC physical-address changes.
#[repr(C)]
pub struct DrmConnectorCecFuncs {
    /// Invalidates the connector CEC physical address when no valid EDID address is available.
    /// Called with `DrmConnectorCec::mutex` held.
    pub phys_addr_invalidate: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Updates the connector CEC physical address to the supplied 16-bit value.
    /// Called with `DrmConnectorCec::mutex` held.
    pub phys_addr_set: Option<unsafe extern "C" fn(*mut DrmConnector, u16)>,
}

/// Callbacks for writing and clearing one HDMI InfoFrame type.
#[repr(C)]
pub struct DrmConnectorInfoframeFuncs {
    /// Clears the InfoFrame in hardware; returns 0 or a negative error code.
    pub clear_infoframe: Option<unsafe extern "C" fn(*mut DrmConnector) -> i32>,
    /// Writes `len` packed InfoFrame bytes from `data`; returns 0 or a negative error code.
    pub write_infoframe: Option<unsafe extern "C" fn(*mut DrmConnector, *mut u8, usize) -> i32>,
}

/// HDMI-specific callbacks and InfoFrame operations registered for a connector.
#[repr(C)]
pub struct DrmConnectorHdmiFuncs {
    /// Checks whether `mode` can run at the supplied TMDS character rate and returns a mode status.
    pub tmds_char_rate_valid:
        Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmDisplayMode, u64) -> DrmModeStatus>,
    /// Reads the sink EDID through the HDMI path, returning an opaque DRM EDID or null.
    /// A non-null result must be released with `drm_edid_free`.
    pub read_edid: Option<unsafe extern "C" fn(*mut DrmConnector) -> *mut c_void>,
    /// AVI InfoFrame write and clear callbacks.
    pub avi: DrmConnectorInfoframeFuncs,
    /// HDMI vendor-specific InfoFrame write and clear callbacks.
    pub hdmi: DrmConnectorInfoframeFuncs,
    /// Audio InfoFrame write and clear callbacks.
    pub audio: DrmConnectorInfoframeFuncs,
    /// HDR Dynamic Range and Mastering InfoFrame write and clear callbacks.
    pub hdr_drm: DrmConnectorInfoframeFuncs,
    /// Source Product Description InfoFrame write and clear callbacks.
    pub spd: DrmConnectorInfoframeFuncs,
}

/// Driver callbacks controlling connector detection, modes, properties, and atomic state.
#[repr(C)]
pub struct DrmConnectorFuncs {
    /// Legacy DPMS power-mode callback; returns 0 or a negative error code.
    pub dpms: Option<unsafe extern "C" fn(*mut DrmConnector, i32) -> i32>,
    /// Resets connector hardware and software state to off during mode-config reset.
    pub reset: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Detects sink attachment (`force` for user probes) and returns a connector status value.
    pub detect: Option<unsafe extern "C" fn(*mut DrmConnector, bool) -> DrmConnectorStatus>,
    /// Updates internal encoder state after the connector is forced on or off.
    pub force: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Probes and filters modes up to the given width and height; returns the number of modes.
    pub fill_modes: Option<unsafe extern "C" fn(*mut DrmConnector, u32, u32) -> i32>,
    /// Applies a legacy connector property value; returns 0 or a negative error code.
    pub set_property: Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmProperty, u64) -> i32>,
    /// Registers late userspace interfaces such as backlight, I2C, or AUX; returns 0 or an errno.
    /// Called with `DrmConnector::mutex` held.
    pub late_register: Option<unsafe extern "C" fn(*mut DrmConnector) -> i32>,
    /// Unregisters interfaces created by `late_register` before connector teardown.
    /// Called with `DrmConnector::mutex` held.
    pub early_unregister: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Frees connector-owned resources during unload or hot-unplug.
    pub destroy: Option<unsafe extern "C" fn(*mut DrmConnector)>,
    /// Allocates a copy of the current connector atomic state, or returns null on failure.
    pub atomic_duplicate_state:
        Option<unsafe extern "C" fn(*mut DrmConnector) -> *mut DrmConnectorState>,
    /// Destroys a duplicated connector state and releases any resources it references.
    pub atomic_destroy_state:
        Option<unsafe extern "C" fn(*mut DrmConnector, *mut DrmConnectorState)>,
    /// Decodes a driver-private atomic property into `state`; returns 0 or `-EINVAL`.
    pub atomic_set_property: Option<
        unsafe extern "C" fn(
            *mut DrmConnector,
            *mut DrmConnectorState,
            *mut DrmProperty,
            u64,
        ) -> i32,
    >,
    /// Reads a driver-private atomic property into `val`; returns 0 or `-EINVAL`.
    pub atomic_get_property: Option<
        unsafe extern "C" fn(
            *mut DrmConnector,
            *mut DrmConnectorState,
            *mut DrmProperty,
            *mut u64,
        ) -> i32,
    >,
    /// Prints driver-private connector state fields to a DRM printer.
    pub atomic_print_state: Option<unsafe extern "C" fn(*mut DrmPrinter, *mut DrmConnectorState)>,
    /// Reports an out-of-band hotplug event with the new connector status.
    pub oob_hotplug_event: Option<unsafe extern "C" fn(*mut DrmConnector, DrmConnectorStatus)>,
    /// Creates connector-specific debugfs files under the supplied directory.
    pub debugfs_init: Option<unsafe extern "C" fn(*mut DrmConnector, *mut c_void)>,
}

/// Mode and connector options parsed from the kernel command line for a connector.
#[repr(C)]
pub struct DrmCmdlineMode {
    /// NUL-terminated mode name for named modes in a 32-byte buffer.
    pub name: [c_char; 32],
    /// Whether a mode was explicitly provided on the command line.
    pub specified: bool,
    /// Whether an explicit refresh rate was provided on the command line.
    pub refresh_specified: bool,
    /// Whether an explicit bits-per-pixel value was provided on the command line.
    pub bpp_specified: bool,
    /// Optional pixel clock, in kHz.
    pub pixel_clock: u32,
    /// Active horizontal resolution, in pixels.
    pub xres: i32,
    /// Active vertical resolution, in pixels.
    pub yres: i32,
    /// Requested bits per pixel; valid when `bpp_specified` is true.
    pub bpp: i32,
    /// Requested refresh rate, in Hz; valid when `refresh_specified` is true.
    pub refresh: i32,
    /// Whether reduced blanking is requested.
    pub rb: bool,
    /// Whether the mode is interlaced.
    pub interlace: bool,
    /// Whether timings should be generated with Coordinated Video Timings.
    pub cvt: bool,
    /// Whether 1.8% overscan margins should be added when generating timings.
    pub margins: bool,
    /// Connector force mode (`DRM_FORCE_*`) requested on the command line.
    pub force: DrmConnectorForce,
    /// Initial rotation and reflection bitmask (`DRM_MODE_ROTATE_*` and `DRM_MODE_REFLECT_*`).
    pub rotation_reflection: u32,
    /// Panel orientation override, or `DRM_MODE_PANEL_ORIENTATION_UNKNOWN`.
    pub panel_orientation: DrmPanelOrientation,
    /// TV overscan margins requested on the command line.
    pub tv_margins: DrmConnectorTvMargins,
    /// TV mode standard selected by `tv_mode` (`DRM_MODE_TV_MODE_*`).
    pub tv_mode: DrmConnectorTvMode,
    /// Whether `tv_mode` was explicitly supplied on the command line.
    pub tv_mode_specified: bool,
}

/// HDMI audio integration state embedded in a DRM connector.
#[repr(C, align(8))]
pub struct DrmConnectorHdmiAudio {
    /// Callback implementation used by the DRM HDMI codec framework, or null.
    pub funcs: *mut DrmConnectorHdmiAudioFuncs,
    /// Platform device holding the HDMI codec, or null; unregistered during connector cleanup.
    pub codec_pdev: *mut c_void,
    /// Mutex protecting `last_state`, `plugged_cb`, and `plugged_cb_dev`.
    pub lock: Mutex,
    /// Callback invoked when the HDMI sink is plugged or unplugged, or null.
    pub plugged_cb: Option<unsafe extern "C" fn(*mut c_void, bool)>,
    /// Opaque device data provided by ASoC and passed to `plugged_cb`.
    pub plugged_cb_dev: *mut c_void,
    /// Last plugged state recorded by the framework for reporting to `plugged_cb`.
    pub last_state: bool,
    /// Device-tree port number used for the HDMI codec DAI.
    pub dai_port: i32,
}

/// Lock-protected HDMI InfoFrame state owned by a connector.
#[repr(C, align(8))]
pub struct DrmConnectorHdmiInfoframes {
    /// Mutex protecting InfoFrame access, especially between KMS and ALSA.
    pub lock: Mutex,
    /// Current Audio InfoFrame, protected by `lock`.
    pub audio: DrmConnectorHdmiInfoframe,
}

/// HDMI-specific capabilities, callbacks, and cached InfoFrames for a connector.
#[repr(C, align(8))]
pub struct DrmConnectorHdmi {
    /// HDMI controller vendor name used in the SPD InfoFrame.
    pub vendor: [u8; 8],
    /// HDMI controller product name used in the SPD InfoFrame.
    pub product: [u8; 16],
    /// Bitmask of `DrmOutputColorFormat` values supported by the controller.
    pub supported_formats: u64,
    /// HDMI connector control callback table, or null when not initialized.
    pub funcs: *mut DrmConnectorHdmiFuncs,
    /// Current InfoFrames output by the connector.
    pub infoframes: DrmConnectorHdmiInfoframes,
}

/// HDMI CEC integration state embedded in a DRM connector.
#[repr(C, align(8))]
pub struct DrmConnectorCec {
    /// Mutex protecting all fields in this structure.
    pub mutex: Mutex,
    /// CEC control callback table, or null when unsupported.
    pub funcs: *mut DrmConnectorCecFuncs,
    /// CEC implementation-specific data.
    pub data: *mut c_void,
}

/// Central DRM object representing a display output connector.
#[repr(C, align(8))]
pub struct DrmConnector {
    /// Parent DRM device that owns this connector.
    pub dev: *mut DrmDevice,
    /// Kernel device backing the connector sysfs interface, or null.
    pub kdev: *mut c_void,
    /// Sysfs attributes owned by the connector, or null.
    pub attr: *mut c_void,
    /// Firmware graph node describing the connector, or null.
    pub fwnode: *mut c_void,
    /// List node linking the connector into its device's connector list.
    pub head: ListHead,
    /// List node linking the connector into the global registry used for fwnode lookup.
    pub global_connector_list_entry: ListHead,
    /// Embedded DRM mode object providing identity, type, and property storage.
    pub base: DrmModeObject,
    /// Human-readable connector name, such as `HDMI-A-1`.
    pub name: *mut c_char,
    /// Mutex protecting general connector state such as registration.
    pub mutex: Mutex,
    /// Compacted per-type connector index, stable for the connector lifetime.
    pub index: u32,
    /// Connector type value from the `DRM_MODE_CONNECTOR_*` constants.
    pub connector_type: i32,
    /// Zero-based instance index within `connector_type`.
    pub connector_type_id: i32,
    /// Whether the connector can drive interlaced modes.
    pub interlace_allowed: bool,
    /// Whether the connector can drive doublescan modes.
    pub doublescan_allowed: bool,
    /// Whether the connector can drive stereoscopic modes.
    pub stereo_allowed: bool,
    /// Whether the connector can output YCbCr 4:2:0 video.
    pub ycbcr_420_allowed: bool,
    /// Current userspace registration state.
    pub registration_state: DrmConnectorRegistrationState,
    /// List of display modes available on this connector.
    pub modes: ListHead,
    /// Current connection status of the connector.
    pub status: DrmConnectorStatus,
    /// Modes discovered by probing before filtering.
    pub probed_modes: ListHead,
    /// Sink capabilities and limits parsed from EDID/DisplayID or set by the driver.
    pub display_info: DrmDisplayInfo,
    /// Driver connector control callback table.
    pub funcs: *mut DrmConnectorFuncs,
    /// Blob property containing the current EDID, or null.
    pub edid_blob_ptr: *mut DrmPropertyBlob,
    /// Attached DRM object properties and their current values.
    pub properties: DrmObjectProperties,
    /// Optional atomic property controlling upscaling, or null.
    pub scaling_mode_property: *mut DrmProperty,
    /// Optional variable-refresh-rate capability property, or null.
    pub vrr_capable_property: *mut DrmProperty,
    /// Optional colorspace selection property, or null.
    pub colorspace_property: *mut DrmProperty,
    /// Blob property containing the DisplayPort MST path string, or null.
    pub path_blob_ptr: *mut DrmPropertyBlob,
    /// Maximum bits per color channel the connector can output.
    pub max_bpc: u32,
    /// Optional maximum-bpc range property, or null.
    pub max_bpc_property: *mut DrmProperty,
    /// Opaque privacy-screen provider attached to the connector, or null.
    pub privacy_screen: *mut c_void,
    /// Notifier block receiving privacy-screen provider events.
    pub privacy_screen_notifier: NotifierBlock,
    /// Property carrying the requested software privacy-screen state, or null.
    pub privacy_screen_sw_state_property: *mut DrmProperty,
    /// Immutable property reporting the hardware privacy-screen state, or null.
    pub privacy_screen_hw_state_property: *mut DrmProperty,
    /// Optional Broadcast RGB quantization-range property, or null.
    pub broadcast_rgb_property: *mut DrmProperty,
    /// Bitmask of connector polling modes (`DRM_CONNECTOR_POLL_*`).
    pub polled: u8,
    /// Current legacy DPMS power state.
    pub dpms: i32,
    /// Optional helper-library callback table for this connector.
    pub helper_private: *mut DrmConnectorHelperFuncs,
    /// Mode and connector options parsed from the kernel command line.
    pub cmdline_mode: DrmCmdlineMode,
    /// Forced connector state requested by the kernel or userspace.
    pub force: DrmConnectorForce,
    /// Override EDID installed through debugfs, or null.
    /// Access must go through the `drm_edid_override_*` helper functions.
    pub edid_override: *mut c_void,
    /// Mutex protecting override EDID data and its readers.
    pub edid_override_mutex: Mutex,
    /// Counter incremented when connection status or EDID-derived information changes.
    pub epoch_counter: u64,
    /// Bitmask of encoders that can drive this connector, indexed by encoder index.
    pub possible_encoders: u32,
    /// Currently bound encoder for legacy mode setting, or null.
    pub encoder: *mut DrmEncoder,
    /// EDID-Like Data (ELD) describing sink audio, protected by `eld_mutex`.
    pub eld: [u8; 128],
    /// Mutex protecting concurrent access to `eld`.
    pub eld_mutex: Mutex,
    /// Whether AV delay data is present in the ELD for progressive (`[0]`)
    /// and interlaced (`[1]`) modes.
    pub latency_present: [bool; 2],
    /// Raw ELD video latency codes for progressive (`[0]`) and interlaced (`[1]`) modes.
    /// Values advance in 2 ms steps; 0 means unknown and 255 means unsupported.
    pub video_latency: [i32; 2],
    /// Raw ELD audio latency codes for progressive (`[0]`) and interlaced (`[1]`) modes.
    /// Values advance in 2 ms steps; 0 means unknown and 255 means unsupported.
    pub audio_latency: [i32; 2],
    /// DDC/I2C adapter used to read the sink EDID, or null.
    pub ddc: *mut c_void,
    /// Number of all-zero EDID responses observed for hardware workarounds.
    pub null_edid_counter: i32,
    /// Number of EDID blocks observed with an invalid checksum.
    pub bad_edid_counter: u32,
    /// Whether the last EDID read failed validation, for compliance reporting.
    pub edid_corrupt: bool,
    /// Checksum byte from a corrupt EDID block, for compliance reporting.
    pub real_edid_checksum: u8,
    /// Debugfs directory entry associated with this connector, or null.
    pub debugfs_entry: *mut c_void,
    /// Current atomic state for this connector.
    pub state: *mut DrmConnectorState,
    /// Blob property containing tiled-display metadata, or null.
    pub tile_blob_ptr: *mut DrmPropertyBlob,
    /// Whether the sink advertises tiled-display topology.
    pub has_tile: bool,
    /// Shared tile-group object for the connected tiled monitor, or null.
    pub tile_group: *mut DrmTileGroup,
    /// Whether all tiles belong to a single physical monitor housing.
    pub tile_is_single_monitor: bool,
    /// Number of horizontal tiles in the display topology.
    pub num_h_tile: u8,
    /// Number of vertical tiles in the display topology.
    pub num_v_tile: u8,
    /// Zero-based horizontal position of this connector's tile.
    pub tile_h_loc: u8,
    /// Zero-based vertical position of this connector's tile.
    pub tile_v_loc: u8,
    /// Width of this tile, in pixels.
    pub tile_h_size: u16,
    /// Height of this tile, in pixels.
    pub tile_v_size: u16,
    /// Lockless list node used to defer connector cleanup when its last reference is dropped.
    pub free_node: LlistNode,
    /// HDMI capabilities, callbacks, and cached InfoFrame state.
    pub hdmi: DrmConnectorHdmi,
    /// HDMI audio codec integration and connection state.
    pub hdmi_audio: DrmConnectorHdmiAudio,
    /// HDMI CEC physical-address integration state.
    pub cec: DrmConnectorCec,
}

/// Reference-counted DisplayID tile group shared by connector tiles.
#[repr(C, align(8))]
pub struct DrmTileGroup {
    /// Reference count controlling when the tile group is freed.
    pub refcount: Kref,
    /// DRM device that owns the tile group.
    pub dev: *mut DrmDevice,
    /// IDR-assigned identifier exposed to userspace.
    pub id: i32,
    /// Nine-byte topology identifier shared by tiles of the same display.
    pub group_data: [u8; 9],
}

/// Iterator state for walking a DRM device's connector list.
#[repr(C)]
pub struct DrmConnectorListIter {
    /// DRM device whose connector list is being traversed.
    pub dev: *mut DrmDevice,
    /// Most recently returned connector, holding a reference until the next step or end.
    pub conn: *mut DrmConnector,
}

/// Subpixel layout of an LCD panel, using the `SUBPIXEL*` values.
pub type SubpixelOrder = u32;
/// Subpixel layout is unavailable.
pub const SUBPIXELUNKNOWN: SubpixelOrder = 0;
/// Horizontal RGB subpixel stripe order.
pub const SUBPIXELHORIZONTALRGB: SubpixelOrder = 1;
/// Horizontal BGR subpixel stripe order.
pub const SUBPIXELHORIZONTALBGR: SubpixelOrder = 2;
/// Vertical RGB subpixel stripe order.
pub const SUBPIXELVERTICALRGB: SubpixelOrder = 3;
/// Vertical BGR subpixel stripe order.
pub const SUBPIXELVERTICALBGR: SubpixelOrder = 4;
/// Panel has no distinct RGB subpixels, such as a monochrome display.
pub const SUBPIXELNONE: SubpixelOrder = 5;

/// Broadcast RGB quantization-range mode for HDMI output.
pub type DrmHdmiBroadcastRgb = u32;
/// Select full or limited range automatically from sink and mode.
pub const DRM_HDMI_BROADCAST_RGB_AUTO: DrmHdmiBroadcastRgb = 0;
/// Force full-range RGB output quantization.
pub const DRM_HDMI_BROADCAST_RGB_FULL: DrmHdmiBroadcastRgb = 1;
/// Force limited-range RGB output quantization.
pub const DRM_HDMI_BROADCAST_RGB_LIMITED: DrmHdmiBroadcastRgb = 2;

/// HDMI output color encoding format.
pub type DrmOutputColorFormat = u32;
/// RGB 4:4:4 output.
pub const DRM_OUTPUT_COLOR_FORMAT_RGB444: DrmOutputColorFormat = 0;
/// YCbCr 4:4:4 output.
pub const DRM_OUTPUT_COLOR_FORMAT_YCBCR444: DrmOutputColorFormat = 1;
/// YCbCr 4:2:2 output.
pub const DRM_OUTPUT_COLOR_FORMAT_YCBCR422: DrmOutputColorFormat = 2;
/// YCbCr 4:2:0 output.
pub const DRM_OUTPUT_COLOR_FORMAT_YCBCR420: DrmOutputColorFormat = 3;

/// DisplayPort link-training status reported for a connector.
pub type DrmLinkStatus = u32;
/// Link training succeeded and the link is usable.
pub const DRM_LINK_STATUS_GOOD: DrmLinkStatus = 0;
/// Link training failed or the link requires retraining.
pub const DRM_LINK_STATUS_BAD: DrmLinkStatus = 1;

/// Output colorimetry identifier stored in the connector colorspace property.
pub type DrmColorspace = u32;
/// Default colorimetry chosen by the driver.
pub const DRM_MODE_COLORIMETRY_DEFAULT: DrmColorspace = 0;
/// No colorimetry data; shares value 0 with `DEFAULT`.
pub const DRM_MODE_COLORIMETRY_NO_DATA: DrmColorspace = 0;
/// SMPTE 170M YCbCr colorimetry.
pub const DRM_MODE_COLORIMETRY_SMPTE_170M_YCC: DrmColorspace = 1;
/// ITU-R BT.709 YCbCr colorimetry.
pub const DRM_MODE_COLORIMETRY_BT709_YCC: DrmColorspace = 2;
/// xvYCC 601 extended colorimetry.
pub const DRM_MODE_COLORIMETRY_XVYCC_601: DrmColorspace = 3;
/// xvYCC 709 extended colorimetry.
pub const DRM_MODE_COLORIMETRY_XVYCC_709: DrmColorspace = 4;
/// sYCC 601 colorimetry.
pub const DRM_MODE_COLORIMETRY_SYCC_601: DrmColorspace = 5;
/// opYCC 601 colorimetry.
pub const DRM_MODE_COLORIMETRY_OPYCC_601: DrmColorspace = 6;
/// opRGB colorimetry.
pub const DRM_MODE_COLORIMETRY_OPRGB: DrmColorspace = 7;
/// BT.2020 YcCbcCrc colorimetry.
pub const DRM_MODE_COLORIMETRY_BT2020_CYCC: DrmColorspace = 8;
/// BT.2020 RGB colorimetry.
pub const DRM_MODE_COLORIMETRY_BT2020_RGB: DrmColorspace = 9;
/// BT.2020 YCbCr colorimetry.
pub const DRM_MODE_COLORIMETRY_BT2020_YCC: DrmColorspace = 10;
/// DCI-P3 RGB colorimetry with a D65 white point.
pub const DRM_MODE_COLORIMETRY_DCI_P3_RGB_D65: DrmColorspace = 11;
/// DCI-P3 RGB theater colorimetry.
pub const DRM_MODE_COLORIMETRY_DCI_P3_RGB_THEATER: DrmColorspace = 12;
/// DisplayPort wide-gamut fixed-point RGB colorimetry.
pub const DRM_MODE_COLORIMETRY_RGB_WIDE_FIXED: DrmColorspace = 13;
/// DisplayPort wide-gamut floating-point RGB colorimetry.
pub const DRM_MODE_COLORIMETRY_RGB_WIDE_FLOAT: DrmColorspace = 14;
/// ITU-R BT.601 YCbCr colorimetry.
pub const DRM_MODE_COLORIMETRY_BT601_YCC: DrmColorspace = 15;
/// One past the last defined colorimetry value.
pub const DRM_MODE_COLORIMETRY_COUNT: DrmColorspace = 16;

/// Integrated privacy-screen state; locked values apply only to hardware state.
pub type DrmPrivacyScreenStatus = u32;
/// Privacy screen is disabled and unlocked.
pub const PRIVACY_SCREEN_DISABLED: DrmPrivacyScreenStatus = 0;
/// Privacy screen is enabled and unlocked.
pub const PRIVACY_SCREEN_ENABLED: DrmPrivacyScreenStatus = 1;
/// Privacy screen is disabled and locked against changes.
pub const PRIVACY_SCREEN_DISABLED_LOCKED: DrmPrivacyScreenStatus = 2;
/// Privacy screen is enabled and locked against changes.
pub const PRIVACY_SCREEN_ENABLED_LOCKED: DrmPrivacyScreenStatus = 3;

/// Connection status of a DRM connector.
pub type DrmConnectorStatus = u32;
/// A sink is definitely attached and the connector can be enabled.
pub const CONNECTOR_STATUS_CONNECTED: DrmConnectorStatus = 1;
/// No autodetectable sink is attached.
pub const CONNECTOR_STATUS_DISCONNECTED: DrmConnectorStatus = 2;
/// Connection state could not be reliably detected.
pub const CONNECTOR_STATUS_UNKNOWN: DrmConnectorStatus = 3;

/// Forced connector state that bypasses hotplug detection.
pub type DrmConnectorForce = u32;
/// Connector is not forced; use normal hotplug detection.
pub const DRM_FORCE_UNSPECIFIED: DrmConnectorForce = 0;
/// Force the connector off.
pub const DRM_FORCE_OFF: DrmConnectorForce = 1;
/// Force the connector on using analog or digital output as appropriate.
pub const DRM_FORCE_ON: DrmConnectorForce = 2;
/// Force an analog/DVI-I connector on using its digital side.
pub const DRM_FORCE_ON_DIGITAL: DrmConnectorForce = 3;

/// Physical orientation of a built-in panel relative to the device casing.
pub type DrmPanelOrientation = i32;
/// Orientation was not provided by the driver.
pub const DRM_MODE_PANEL_ORIENTATION_UNKNOWN: DrmPanelOrientation = -1;
/// Panel top edge matches the top edge of the casing.
pub const DRM_MODE_PANEL_ORIENTATION_NORMAL: DrmPanelOrientation = 0;
/// Panel is mounted upside down relative to the casing.
pub const DRM_MODE_PANEL_ORIENTATION_BOTTOM_UP: DrmPanelOrientation = 1;
/// Panel left edge matches the top edge of the casing.
pub const DRM_MODE_PANEL_ORIENTATION_LEFT_UP: DrmPanelOrientation = 2;
/// Panel right edge matches the top edge of the casing.
pub const DRM_MODE_PANEL_ORIENTATION_RIGHT_UP: DrmPanelOrientation = 3;

/// Analog TV standard selected for a TV connector.
pub type DrmConnectorTvMode = u32;
/// North American NTSC (525 lines, 60 Hz) mode.
pub const DRM_MODE_TV_MODE_NTSC: DrmConnectorTvMode = 0;
/// NTSC at a 4.43 MHz color subcarrier.
pub const DRM_MODE_TV_MODE_NTSC_443: DrmConnectorTvMode = 1;
/// Japanese NTSC (NTSC-J) mode.
pub const DRM_MODE_TV_MODE_NTSC_J: DrmConnectorTvMode = 2;
/// PAL (625 lines, 50 Hz) mode.
pub const DRM_MODE_TV_MODE_PAL: DrmConnectorTvMode = 3;
/// PAL-M mode.
pub const DRM_MODE_TV_MODE_PAL_M: DrmConnectorTvMode = 4;
/// PAL-N mode.
pub const DRM_MODE_TV_MODE_PAL_N: DrmConnectorTvMode = 5;
/// SECAM mode.
pub const DRM_MODE_TV_MODE_SECAM: DrmConnectorTvMode = 6;
/// Monochrome composite video mode.
pub const DRM_MODE_TV_MODE_MONOCHROME: DrmConnectorTvMode = 7;
/// Upper bound sentinel for valid TV mode values.
pub const DRM_MODE_TV_MODE_MAX: DrmConnectorTvMode = 8;

/// Lifecycle state controlling whether a connector is exposed to userspace.
pub type DrmConnectorRegistrationState = u32;
/// Connector has been created but not yet registered with userspace.
pub const DRM_CONNECTOR_INITIALIZING: DrmConnectorRegistrationState = 0;
/// Connector is initialized and exposed to userspace.
pub const DRM_CONNECTOR_REGISTERED: DrmConnectorRegistrationState = 1;
/// Connector is unregistered and may no longer be enabled or assigned new CRTCs.
pub const DRM_CONNECTOR_UNREGISTERED: DrmConnectorRegistrationState = 2;

const _: () = assert!(size_of::<DrmScrambling>() == 2);
const _: () = assert!(core::mem::offset_of!(DrmScrambling, supported) == 0);
const _: () = assert!(core::mem::offset_of!(DrmScrambling, low_rates) == 1);
const _: () = assert!(size_of::<DrmScdc>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmScdc, supported) == 0);
const _: () = assert!(core::mem::offset_of!(DrmScdc, read_request) == 1);
const _: () = assert!(core::mem::offset_of!(DrmScdc, scrambling) == 2);
const _: () = assert!(size_of::<DrmScrambling>() == 2);
const _: () = assert!(size_of::<DrmHdmiDscCap>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, v_1p2) == 0);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, native_420) == 1);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, all_bpp) == 2);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, bpc_supported) == 3);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, max_slices) == 4);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, clk_per_slice) == 8);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, max_lanes) == 12);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, max_frl_rate_per_lane) == 13);
const _: () = assert!(core::mem::offset_of!(DrmHdmiDscCap, total_chunk_kbytes) == 14);
const _: () = assert!(size_of::<DrmHdmiInfo>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, scdc) == 0);
const _: () = assert!(size_of::<DrmScdc>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, y420_vdb_modes) == 8);
const _: () = assert!(size_of::<[u64; 4]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, y420_cmdb_modes) == 40);
const _: () = assert!(size_of::<[u64; 4]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, y420_dc_modes) == 72);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, max_frl_rate_per_lane) == 73);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, max_lanes) == 74);
const _: () = assert!(core::mem::offset_of!(DrmHdmiInfo, dsc_cap) == 76);
const _: () = assert!(size_of::<DrmHdmiDscCap>() == 16);
const _: () = assert!(size_of::<DrmMonitorRangeInfo>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmMonitorRangeInfo, min_vfreq) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMonitorRangeInfo, max_vfreq) == 2);
const _: () = assert!(size_of::<DrmLuminanceRangeInfo>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmLuminanceRangeInfo, min_luminance) == 0);
const _: () = assert!(core::mem::offset_of!(DrmLuminanceRangeInfo, max_luminance) == 4);
const _: () = assert!(size_of::<DrmAmdVsdbInfo>() == 20);
const _: () = assert!(core::mem::offset_of!(DrmAmdVsdbInfo, version) == 0);
const _: () = assert!(core::mem::offset_of!(DrmAmdVsdbInfo, replay_mode) == 1);
const _: () = assert!(core::mem::offset_of!(DrmAmdVsdbInfo, panel_type) == 2);
const _: () = assert!(core::mem::offset_of!(DrmAmdVsdbInfo, luminance_range1) == 4);
const _: () = assert!(size_of::<DrmLuminanceRangeInfo>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmAmdVsdbInfo, luminance_range2) == 12);
const _: () = assert!(size_of::<DrmLuminanceRangeInfo>() == 8);
const _: () = assert!(size_of::<DrmDisplayInfo>() == 232);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, width_mm) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, height_mm) == 4);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, bpc) == 8);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, subpixel_order) == 12);
const _: () = assert!(size_of::<SubpixelOrder>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, panel_orientation) == 16);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, color_formats) == 20);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, bus_formats) == 24);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, num_bus_formats) == 32);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, bus_flags) == 36);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, max_tmds_clock) == 40);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, dvi_dual) == 44);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, is_hdmi) == 45);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, has_audio) == 46);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, has_hdmi_infoframe) == 47);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, rgb_quant_range_selectable) == 48);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, edid_hdmi_rgb444_dc_modes) == 49);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, edid_hdmi_ycbcr444_dc_modes) == 50);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, cea_rev) == 51);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, hdmi) == 56);
const _: () = assert!(size_of::<DrmHdmiInfo>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, hdr_sink_metadata) == 152);
const _: () = assert!(size_of::<HdrSinkMetadata>() == 12);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, non_desktop) == 164);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, monitor_range) == 166);
const _: () = assert!(size_of::<DrmMonitorRangeInfo>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, luminance_range) == 172);
const _: () = assert!(size_of::<DrmLuminanceRangeInfo>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, mso_stream_count) == 180);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, mso_pixel_overlap) == 181);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, max_dsc_bpp) == 184);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, vics) == 192);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, vics_len) == 200);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, quirks) == 204);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, source_physical_address) == 208);
const _: () = assert!(core::mem::offset_of!(DrmDisplayInfo, amd_vsdb) == 212);
const _: () = assert!(size_of::<DrmAmdVsdbInfo>() == 20);
const _: () = assert!(size_of::<DrmConnectorTvMargins>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorTvMargins, bottom) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorTvMargins, left) == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorTvMargins, right) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorTvMargins, top) == 12);
const _: () = assert!(size_of::<DrmTvConnectorState>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, select_subconnector) == 0);
const _: () = assert!(size_of::<DrmModeSubconnector>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, subconnector) == 4);
const _: () = assert!(size_of::<DrmModeSubconnector>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, margins) == 8);
const _: () = assert!(size_of::<DrmConnectorTvMargins>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, legacy_mode) == 24);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, mode) == 28);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, brightness) == 32);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, contrast) == 36);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, flicker_reduction) == 40);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, overscan) == 44);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, saturation) == 48);
const _: () = assert!(core::mem::offset_of!(DrmTvConnectorState, hue) == 52);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframe>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiInfoframe, data) == 0);
const _: () = assert!(size_of::<HdmiInfoframe>() == 60);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiInfoframe, set) == 60);
const _: () = assert!(size_of::<DrmConnectorHdmiStateInfoframes>() == 256);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiStateInfoframes, avi) == 0);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframe>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiStateInfoframes, hdr_drm) == 64);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframe>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiStateInfoframes, spd) == 128);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframe>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiStateInfoframes, hdmi) == 192);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframe>() == 64);
const _: () = assert!(size_of::<DrmConnectorHdmiState>() == 280);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiState, broadcast_rgb) == 0);
const _: () = assert!(size_of::<DrmHdmiBroadcastRgb>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiState, infoframes) == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiState, is_limited_range) == 260);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiState, output_bpc) == 264);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiState, output_format) == 268);
const _: () = assert!(size_of::<DrmOutputColorFormat>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiState, tmds_char_rate) == 272);
const _: () = assert!(size_of::<DrmConnectorState>() == 440);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, connector) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, crtc) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, best_encoder) == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, link_status) == 24);
const _: () = assert!(size_of::<DrmLinkStatus>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, state) == 32);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, commit) == 40);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, tv) == 48);
const _: () = assert!(size_of::<DrmTvConnectorState>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, self_refresh_aware) == 104);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, picture_aspect_ratio) == 108);
const _: () = assert!(size_of::<HdmiPictureAspect>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, content_type) == 112);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, hdcp_content_type) == 116);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, scaling_mode) == 120);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, content_protection) == 124);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, colorspace) == 128);
const _: () = assert!(size_of::<DrmColorspace>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, writeback_job) == 136);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, max_requested_bpc) == 144);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, max_bpc) == 145);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, privacy_screen_sw_state) == 148);
const _: () = assert!(size_of::<DrmPrivacyScreenStatus>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, hdr_output_metadata) == 152);
const _: () = assert!(core::mem::offset_of!(DrmConnectorState, hdmi) == 160);
const _: () = assert!(size_of::<DrmConnectorHdmiState>() == 280);
const _: () = assert!(size_of::<DrmConnectorHdmiAudioFuncs>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudioFuncs, startup) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudioFuncs, prepare) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudioFuncs, shutdown) == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudioFuncs, mute_stream) == 24);
const _: () = assert!(size_of::<DrmConnectorCecFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorCecFuncs, phys_addr_invalidate) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorCecFuncs, phys_addr_set) == 8);
const _: () = assert!(size_of::<DrmConnectorInfoframeFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorInfoframeFuncs, clear_infoframe) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorInfoframeFuncs, write_infoframe) == 8);
const _: () = assert!(size_of::<DrmConnectorHdmiFuncs>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, tmds_char_rate_valid) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, read_edid) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, avi) == 16);
const _: () = assert!(size_of::<DrmConnectorInfoframeFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, hdmi) == 32);
const _: () = assert!(size_of::<DrmConnectorInfoframeFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, audio) == 48);
const _: () = assert!(size_of::<DrmConnectorInfoframeFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, hdr_drm) == 64);
const _: () = assert!(size_of::<DrmConnectorInfoframeFuncs>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiFuncs, spd) == 80);
const _: () = assert!(size_of::<DrmConnectorInfoframeFuncs>() == 16);
const _: () = assert!(size_of::<DrmConnectorFuncs>() == 128);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, dpms) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, reset) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, detect) == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, force) == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, fill_modes) == 32);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, set_property) == 40);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, late_register) == 48);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, early_unregister) == 56);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, destroy) == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, atomic_duplicate_state) == 72);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, atomic_destroy_state) == 80);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, atomic_set_property) == 88);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, atomic_get_property) == 96);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, atomic_print_state) == 104);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, oob_hotplug_event) == 112);
const _: () = assert!(core::mem::offset_of!(DrmConnectorFuncs, debugfs_init) == 120);
const _: () = assert!(size_of::<DrmCmdlineMode>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, name) == 0);
const _: () = assert!(size_of::<[c_char; 32]>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, specified) == 32);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, refresh_specified) == 33);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, bpp_specified) == 34);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, pixel_clock) == 36);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, xres) == 40);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, yres) == 44);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, bpp) == 48);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, refresh) == 52);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, rb) == 56);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, interlace) == 57);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, cvt) == 58);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, margins) == 59);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, force) == 60);
const _: () = assert!(size_of::<DrmConnectorForce>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, rotation_reflection) == 64);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, panel_orientation) == 68);
const _: () = assert!(size_of::<DrmPanelOrientation>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, tv_margins) == 72);
const _: () = assert!(size_of::<DrmConnectorTvMargins>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, tv_mode) == 88);
const _: () = assert!(size_of::<DrmConnectorTvMode>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmCmdlineMode, tv_mode_specified) == 92);
const _: () = assert!(size_of::<DrmConnectorHdmiAudio>() == 64);
const _: () = assert!(align_of::<DrmConnectorHdmiAudio>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, funcs) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, codec_pdev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, lock) == 16);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, plugged_cb) == 40);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, plugged_cb_dev) == 48);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, last_state) == 56);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiAudio, dai_port) == 60);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframes>() == 88);
const _: () = assert!(align_of::<DrmConnectorHdmiInfoframes>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiInfoframes, lock) == 0);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmiInfoframes, audio) == 24);
const _: () = assert!(size_of::<DrmConnectorHdmiInfoframe>() == 64);
const _: () = assert!(size_of::<DrmConnectorHdmi>() == 128);
const _: () = assert!(align_of::<DrmConnectorHdmi>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmi, vendor) == 0);
const _: () = assert!(size_of::<[u8; 8]>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmi, product) == 8);
const _: () = assert!(size_of::<[u8; 16]>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmi, supported_formats) == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmi, funcs) == 32);
const _: () = assert!(core::mem::offset_of!(DrmConnectorHdmi, infoframes) == 40);
const _: () = assert!(size_of::<DrmConnectorCec>() == 40);
const _: () = assert!(align_of::<DrmConnectorCec>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnectorCec, mutex) == 0);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorCec, funcs) == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnectorCec, data) == 32);
const _: () = assert!(size_of::<DrmConnector>() == 2248);
const _: () = assert!(align_of::<DrmConnector>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnector, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnector, kdev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnector, attr) == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnector, fwnode) == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnector, head) == 32);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnector, global_connector_list_entry) == 48);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnector, base) == 64);
const _: () = assert!(size_of::<DrmModeObject>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmConnector, name) == 96);
const _: () = assert!(core::mem::offset_of!(DrmConnector, mutex) == 104);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnector, index) == 128);
const _: () = assert!(core::mem::offset_of!(DrmConnector, connector_type) == 132);
const _: () = assert!(core::mem::offset_of!(DrmConnector, connector_type_id) == 136);
const _: () = assert!(core::mem::offset_of!(DrmConnector, interlace_allowed) == 140);
const _: () = assert!(core::mem::offset_of!(DrmConnector, doublescan_allowed) == 141);
const _: () = assert!(core::mem::offset_of!(DrmConnector, stereo_allowed) == 142);
const _: () = assert!(core::mem::offset_of!(DrmConnector, ycbcr_420_allowed) == 143);
const _: () = assert!(core::mem::offset_of!(DrmConnector, registration_state) == 144);
const _: () = assert!(size_of::<DrmConnectorRegistrationState>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnector, modes) == 152);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnector, status) == 168);
const _: () = assert!(size_of::<DrmConnectorStatus>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnector, probed_modes) == 176);
const _: () = assert!(size_of::<ListHead>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnector, display_info) == 192);
const _: () = assert!(size_of::<DrmDisplayInfo>() == 232);
const _: () = assert!(core::mem::offset_of!(DrmConnector, funcs) == 424);
const _: () = assert!(core::mem::offset_of!(DrmConnector, edid_blob_ptr) == 432);
const _: () = assert!(core::mem::offset_of!(DrmConnector, properties) == 440);
const _: () = assert!(size_of::<DrmObjectProperties>() == 1032);
const _: () = assert!(core::mem::offset_of!(DrmConnector, scaling_mode_property) == 1472);
const _: () = assert!(core::mem::offset_of!(DrmConnector, vrr_capable_property) == 1480);
const _: () = assert!(core::mem::offset_of!(DrmConnector, colorspace_property) == 1488);
const _: () = assert!(core::mem::offset_of!(DrmConnector, path_blob_ptr) == 1496);
const _: () = assert!(core::mem::offset_of!(DrmConnector, max_bpc) == 1504);
const _: () = assert!(core::mem::offset_of!(DrmConnector, max_bpc_property) == 1512);
const _: () = assert!(core::mem::offset_of!(DrmConnector, privacy_screen) == 1520);
const _: () = assert!(core::mem::offset_of!(DrmConnector, privacy_screen_notifier) == 1528);
const _: () = assert!(size_of::<NotifierBlock>() == 24);
const _: () =
    assert!(core::mem::offset_of!(DrmConnector, privacy_screen_sw_state_property) == 1552);
const _: () =
    assert!(core::mem::offset_of!(DrmConnector, privacy_screen_hw_state_property) == 1560);
const _: () = assert!(core::mem::offset_of!(DrmConnector, broadcast_rgb_property) == 1568);
const _: () = assert!(core::mem::offset_of!(DrmConnector, polled) == 1576);
const _: () = assert!(core::mem::offset_of!(DrmConnector, dpms) == 1580);
const _: () = assert!(core::mem::offset_of!(DrmConnector, helper_private) == 1584);
const _: () = assert!(core::mem::offset_of!(DrmConnector, cmdline_mode) == 1592);
const _: () = assert!(size_of::<DrmCmdlineMode>() == 96);
const _: () = assert!(core::mem::offset_of!(DrmConnector, force) == 1688);
const _: () = assert!(size_of::<DrmConnectorForce>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmConnector, edid_override) == 1696);
const _: () = assert!(core::mem::offset_of!(DrmConnector, edid_override_mutex) == 1704);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnector, epoch_counter) == 1728);
const _: () = assert!(core::mem::offset_of!(DrmConnector, possible_encoders) == 1736);
const _: () = assert!(core::mem::offset_of!(DrmConnector, encoder) == 1744);
const _: () = assert!(core::mem::offset_of!(DrmConnector, eld) == 1752);
const _: () = assert!(size_of::<[u8; 128]>() == 128);
const _: () = assert!(core::mem::offset_of!(DrmConnector, eld_mutex) == 1880);
const _: () = assert!(size_of::<Mutex>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmConnector, latency_present) == 1904);
const _: () = assert!(size_of::<[bool; 2]>() == 2);
const _: () = assert!(core::mem::offset_of!(DrmConnector, video_latency) == 1908);
const _: () = assert!(size_of::<[i32; 2]>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnector, audio_latency) == 1916);
const _: () = assert!(size_of::<[i32; 2]>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnector, ddc) == 1928);
const _: () = assert!(core::mem::offset_of!(DrmConnector, null_edid_counter) == 1936);
const _: () = assert!(core::mem::offset_of!(DrmConnector, bad_edid_counter) == 1940);
const _: () = assert!(core::mem::offset_of!(DrmConnector, edid_corrupt) == 1944);
const _: () = assert!(core::mem::offset_of!(DrmConnector, real_edid_checksum) == 1945);
const _: () = assert!(core::mem::offset_of!(DrmConnector, debugfs_entry) == 1952);
const _: () = assert!(core::mem::offset_of!(DrmConnector, state) == 1960);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_blob_ptr) == 1968);
const _: () = assert!(core::mem::offset_of!(DrmConnector, has_tile) == 1976);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_group) == 1984);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_is_single_monitor) == 1992);
const _: () = assert!(core::mem::offset_of!(DrmConnector, num_h_tile) == 1993);
const _: () = assert!(core::mem::offset_of!(DrmConnector, num_v_tile) == 1994);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_h_loc) == 1995);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_v_loc) == 1996);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_h_size) == 1998);
const _: () = assert!(core::mem::offset_of!(DrmConnector, tile_v_size) == 2000);
const _: () = assert!(core::mem::offset_of!(DrmConnector, free_node) == 2008);
const _: () = assert!(size_of::<LlistNode>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmConnector, hdmi) == 2016);
const _: () = assert!(size_of::<DrmConnectorHdmi>() == 128);
const _: () = assert!(core::mem::offset_of!(DrmConnector, hdmi_audio) == 2144);
const _: () = assert!(size_of::<DrmConnectorHdmiAudio>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmConnector, cec) == 2208);
const _: () = assert!(size_of::<DrmConnectorCec>() == 40);
const _: () = assert!(size_of::<DrmTileGroup>() == 32);
const _: () = assert!(align_of::<DrmTileGroup>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmTileGroup, refcount) == 0);
const _: () = assert!(size_of::<Kref>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmTileGroup, dev) == 8);
const _: () = assert!(core::mem::offset_of!(DrmTileGroup, id) == 16);
const _: () = assert!(core::mem::offset_of!(DrmTileGroup, group_data) == 20);
const _: () = assert!(size_of::<[u8; 9]>() == 9);
const _: () = assert!(size_of::<DrmConnectorListIter>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmConnectorListIter, dev) == 0);
const _: () = assert!(core::mem::offset_of!(DrmConnectorListIter, conn) == 8);
