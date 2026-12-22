// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux v7.2.3 fbdev declarations from include/linux/fb.h and
// include/uapi/linux/fb.h, for the configured x86_64 build. CONFIG_FB_DEVICE
// and CONFIG_FB_DEFERRED_IO are enabled; CONFIG_FB_BACKLIGHT and
// CONFIG_FB_TILEBLITTING are disabled in the selected reference configuration.
//! Linux fbdev core types.

use core::{
    ffi::{c_char, c_int, c_long, c_ulong, c_void},
    mem::{align_of, offset_of, size_of},
};

/// Re-exported virtual-memory-area type consumed by the fbdev `fb_mmap` operation.
pub use drm_kapi::mm::VmAreaStruct;
use drm_kapi::types::{DelayedWork, ListHead, Mutex, Page, RefcountT};

/// Placement of one color component within a packed pixel value.
///
/// Offsets are measured from the least-significant bit of a pixel.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FbBitfield {
    /// Bit offset of the component within the pixel (bit 0 is least significant).
    pub offset: u32,
    /// Component width in bits; for pseudo-color pixels this is the palette index width.
    pub length: u32,
    /// Nonzero when the component's most-significant bit is at the right-hand end.
    pub msb_right: u32,
}

/// `struct fb_var_screeninfo` (include/uapi/linux/fb.h).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FbVarScreenInfo {
    /// Visible horizontal resolution in pixels.
    pub xres: u32,
    /// Visible vertical resolution in pixels.
    pub yres: u32,
    /// Total virtual framebuffer width in pixels, including the visible area.
    pub xres_virtual: u32,
    /// Total virtual framebuffer height in pixels, including the visible area.
    pub yres_virtual: u32,
    /// Horizontal offset in pixels from the virtual origin to the visible area.
    pub xoffset: u32,
    /// Vertical offset in pixels from the virtual origin to the visible area.
    pub yoffset: u32,
    /// Number of bits stored for each pixel.
    pub bits_per_pixel: u32,
    /// Color mode: `0` for color, `1` for grayscale, or `> 1` for a V4L2 FOURCC.
    pub grayscale: u32,
    /// Red component bit placement; for pseudo-color only `length` is significant.
    pub red: FbBitfield,
    /// Green component bit placement; for pseudo-color only `length` is significant.
    pub green: FbBitfield,
    /// Blue component bit placement; for pseudo-color only `length` is significant.
    pub blue: FbBitfield,
    /// Transparency component placement, or its palette-index width for pseudo-color.
    pub transp: FbBitfield,
    /// Nonzero when the pixel format is nonstandard (see the `FB_NONSTD_*` flags).
    pub nonstd: u32,
    /// Mode-activation flags controlling when and how the requested mode is applied.
    pub activate: u32,
    /// Physical picture height in millimeters.
    pub height: u32,
    /// Physical picture width in millimeters.
    pub width: u32,
    /// Obsolete accelerator-control flags retained for fbdev ABI compatibility.
    pub accel_flags: u32,
    /// Pixel clock period in picoseconds (the inverse of pixel frequency).
    pub pixclock: u32,
    /// Horizontal timing delay from sync to active picture, in pixel clocks.
    pub left_margin: u32,
    /// Horizontal timing delay from active picture to sync, in pixel clocks.
    pub right_margin: u32,
    /// Vertical timing delay from sync to active picture, in scanlines.
    pub upper_margin: u32,
    /// Vertical timing delay from active picture to sync, in scanlines.
    pub lower_margin: u32,
    /// Horizontal sync pulse width in pixel clocks.
    pub hsync_len: u32,
    /// Vertical sync pulse width in scanlines.
    pub vsync_len: u32,
    /// Sync-polarity and broadcast-timing flags (`FB_SYNC_*`).
    pub sync: u32,
    /// Video-mode flags such as interlacing, double scan, or vertical wrap.
    pub vmode: u32,
    /// Counterclockwise display rotation as an `FB_ROTATE_*` quarter-turn code.
    pub rotate: u32,
    /// Colorspace identifier used with FOURCC-based pixel formats.
    pub colorspace: u32,
    /// Reserved words for future ABI extensions; callers should zero them.
    pub reserved: [u32; 4],
}

/// Driver-fixed framebuffer geometry and memory metadata (`struct fb_fix_screeninfo`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbFixScreenInfo {
    /// Short framebuffer identification string, padded to 16 bytes.
    pub id: [c_char; 16],
    /// Physical start address of the framebuffer memory aperture.
    pub smem_start: c_ulong,
    /// Size of the framebuffer memory aperture in bytes.
    pub smem_len: u32,
    /// Framebuffer memory layout type (`FB_TYPE_*`), such as packed pixels or planes.
    pub type_: u32,
    /// Auxiliary layout information, such as interleave for interleaved planes.
    pub type_aux: u32,
    /// Pixel visual interpretation (`FB_VISUAL_*`), such as true color or pseudo-color.
    pub visual: u32,
    /// Horizontal panning granularity in pixels; zero when hardware panning is absent.
    pub xpanstep: u16,
    /// Vertical panning granularity in scanlines; zero when hardware panning is absent.
    pub ypanstep: u16,
    /// Vertical wraparound granularity in scanlines; zero when wraparound is absent.
    pub ywrapstep: u16,
    /// Length of one framebuffer scanline in bytes.
    pub line_length: u32,
    /// Physical start address of the memory-mapped I/O register aperture.
    pub mmio_start: c_ulong,
    /// Size of the memory-mapped I/O register aperture in bytes.
    pub mmio_len: u32,
    /// Accelerator identifier (`FB_ACCEL_*`) exposed to userspace.
    pub accel: u32,
    /// Device capability flags (`FB_CAP_*`).
    pub capabilities: u16,
    /// Reserved words for future ABI extensions; callers should zero them.
    pub reserved: [u16; 2],
}

/// Color lookup table covering palette entries `start..start + len`.
///
/// The component arrays are caller-owned and must remain valid for the duration
/// of any fbdev operation that consumes this map.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbCmap {
    /// First palette entry represented by this color map.
    pub start: u32,
    /// Number of palette entries described by the component arrays.
    pub len: u32,
    /// Pointer to `len` red intensity values, each scaled from 0 to 65535.
    pub red: *mut u16,
    /// Pointer to `len` green intensity values, each scaled from 0 to 65535.
    pub green: *mut u16,
    /// Pointer to `len` blue intensity values, each scaled from 0 to 65535.
    pub blue: *mut u16,
    /// Optional pointer to `len` transparency values; may be null when unused.
    pub transp: *mut u16,
}

/// CIE 1931 chromaticity coordinates for a monitor's primaries and white point.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbChroma {
    /// Red primary x coordinate, in units of 1/1024.
    pub redx: u32,
    /// Green primary x coordinate, in units of 1/1024.
    pub greenx: u32,
    /// Blue primary x coordinate, in units of 1/1024.
    pub bluex: u32,
    /// White-point x coordinate, in units of 1/1024.
    pub whitex: u32,
    /// Red primary y coordinate, in units of 1/1024.
    pub redy: u32,
    /// Green primary y coordinate, in units of 1/1024.
    pub greeny: u32,
    /// Blue primary y coordinate, in units of 1/1024.
    pub bluey: u32,
    /// White-point y coordinate, in units of 1/1024.
    pub whitey: u32,
}

/// Monitor capabilities parsed from EDID (`struct fb_monspecs`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbMonSpecs {
    /// CIE chromaticity coordinates of the monitor primaries and white point.
    pub chroma: FbChroma,
    /// Pointer to the driver-provided array of `modedb_len` supported modes.
    pub modedb: *mut FbVideoMode,
    /// Manufacturer identifier bytes from the EDID descriptor.
    pub manufacturer: [u8; 4],
    /// Monitor name descriptor bytes, padded to 14 bytes.
    pub monitor: [u8; 14],
    /// Serial-number descriptor bytes, padded to 14 bytes.
    pub serial_no: [u8; 14],
    /// Generic ASCII descriptor bytes from EDID, padded to 14 bytes.
    pub ascii: [u8; 14],
    /// Number of entries in `modedb`.
    pub modedb_len: u32,
    /// Numeric monitor model identifier.
    pub model: u32,
    /// Numeric monitor serial number.
    pub serial: u32,
    /// Year of manufacture.
    pub year: u32,
    /// Calendar week of manufacture within `year`.
    pub week: u32,
    /// Minimum supported horizontal scan frequency in Hz.
    pub hfmin: u32,
    /// Maximum supported horizontal scan frequency in Hz.
    pub hfmax: u32,
    /// Minimum supported pixel clock frequency in Hz.
    pub dclkmin: u32,
    /// Maximum supported pixel clock frequency in Hz.
    pub dclkmax: u32,
    /// Supported display input types (`FB_DISP_*`).
    pub input: u16,
    /// Supported DPMS power-management states (`FB_DPMS_*`).
    pub dpms: u16,
    /// Supported video signal and sync types (`FB_SIGNAL_*`).
    pub signal: u16,
    /// Minimum supported vertical refresh rate in Hz.
    pub vfmin: u16,
    /// Maximum supported vertical refresh rate in Hz.
    pub vfmax: u16,
    /// Display gamma in hundredths (for example, `220` for gamma 2.20).
    pub gamma: u16,
    /// Nonzero when the monitor supports generalized timing formula (GTF).
    ///
    /// The source is `u16 gtf:1`; the storage unit is retained explicitly.
    pub gtf: u16,
    /// Miscellaneous EDID feature flags (`FB_MISC_*`).
    pub misc: u16,
    /// EDID version number.
    pub version: u8,
    /// EDID revision number.
    pub revision: u8,
    /// Maximum horizontal image size in centimeters.
    pub max_x: u8,
    /// Maximum vertical image size in centimeters.
    pub max_y: u8,
}

/// Hardware mapping descriptor used by fbdev drawing and blit helpers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbPixmap {
    /// Pointer to the mapped buffer used for blitting operations.
    pub addr: *mut u8,
    /// Size of the mapped buffer in bytes.
    pub size: u32,
    /// Current byte offset into the mapped buffer.
    pub offset: u32,
    /// Required byte alignment of each bitmap buffer.
    pub buf_align: u32,
    /// Required scanline alignment in bytes.
    pub scan_align: u32,
    /// Required read/write access alignment in bits.
    pub access_align: u32,
    /// Buffer placement and synchronization flags (`FB_PIXMAP_*`).
    pub flags: u32,
    /// Bitmap of supported horizontal blit widths, with bit `n` for width `n + 1`.
    ///
    /// The source uses `DECLARE_BITMAP(blit_x, FB_MAX_BLIT_WIDTH)`, width 64 on x86_64.
    pub blit_x: [c_ulong; 1],
    /// Bitmap of supported vertical blit heights, with bit `n` for height `n + 1`.
    ///
    /// The source uses `DECLARE_BITMAP(blit_y, FB_MAX_BLIT_HEIGHT)`, width 128 on x86_64.
    pub blit_y: [c_ulong; 2],
    /// Optional callback copying `size` bytes from `src` into the driver mapping `dst`.
    ///
    /// # Safety
    /// `info` must be live, `dst` must be a valid driver-mapped destination, and `src`
    /// must be readable for `size` bytes.
    pub writeio: Option<unsafe extern "C" fn(*mut FbInfo, *mut c_void, *mut c_void, u32)>,
    /// Optional callback copying `size` bytes from the driver mapping `src` into `dst`.
    ///
    /// # Safety
    /// `info` must be live, `src` must be a valid driver-mapped source, and `dst` must
    /// be writable for `size` bytes.
    pub readio: Option<unsafe extern "C" fn(*mut FbInfo, *mut c_void, *mut c_void, u32)>,
}

/// Configuration for deferred write-back of system-memory framebuffers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbDeferredIo {
    /// Delay in kernel clock ticks (jiffies) before invoking `deferred_io`.
    pub delay: c_ulong,
    /// Whether the touched-page list is sorted by framebuffer offset before flushing.
    pub sort_pagereflist: bool,
    /// Optional callback resolving the backing `Page` for a framebuffer byte offset.
    ///
    /// # Safety
    /// `info` must be live, `offset` must lie within the framebuffer mapping, and the
    /// returned page must remain valid for deferred I/O use.
    pub get_page: Option<unsafe extern "C" fn(*mut FbInfo, c_ulong) -> *mut Page>,
    /// Optional callback invoked with the list of touched page references to flush.
    ///
    /// # Safety
    /// `info` must be live, and `list` must reference valid `FbDeferredIoPageRef`
    /// entries for the duration of the call.
    pub deferred_io: Option<unsafe extern "C" fn(*mut FbInfo, *mut ListHead)>,
}

/// One touched framebuffer page queued for deferred write-back.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbDeferredIoPageRef {
    /// Backing page associated with this deferred-I/O entry.
    pub page: *mut Page,
    /// Byte offset of the touched page from the framebuffer base.
    pub offset: c_ulong,
    /// Intrusive list linkage connecting entries in the deferred-I/O queue.
    pub list: ListHead,
}

/// Opaque runtime state for a framebuffer's deferred I/O bookkeeping.
#[repr(C)]
pub struct FbDeferredIoState {
    _opaque: [u8; 0],
}

/// Driver callback table for a framebuffer device (`struct fb_ops`).
///
/// Each entry is optional and uses the C fbdev ABI. Callers must uphold the pointer
/// and lifetime requirements of the selected callback.
#[repr(C)]
pub struct FbOps {
    /// Opaque owner handle used by fbdev to keep the driver loaded while in use.
    pub owner: *mut c_void,
    /// Opens the framebuffer for `user` (nonzero for userspace opens).
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must point to a live, initialized `FbInfo`.
    pub fb_open: Option<unsafe extern "C" fn(*mut FbInfo, c_int) -> c_int>,
    /// Releases a framebuffer previously opened by `user`.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must point to a live, initialized `FbInfo`.
    pub fb_release: Option<unsafe extern "C" fn(*mut FbInfo, c_int) -> c_int>,
    /// Reads framebuffer contents for devices that require custom copy logic.
    ///
    /// Returns the number of bytes transferred or a negative errno. `buf` receives
    /// data, `count` is its capacity, and `ppos` is the current file offset.
    ///
    /// # Safety
    /// `info` must be live, `buf` must be writable for `count` bytes, and `ppos` must
    /// point to a valid file offset.
    pub fb_read:
        Option<unsafe extern "C" fn(*mut FbInfo, *mut c_char, usize, *mut c_long) -> isize>,
    /// Writes framebuffer contents for devices that require custom copy logic.
    ///
    /// Returns the number of bytes transferred or a negative errno. `buf` supplies
    /// data, `count` is its length, and `ppos` is the current file offset.
    ///
    /// # Safety
    /// `info` must be live, `buf` must be readable for `count` bytes, and `ppos` must
    /// point to a valid file offset.
    pub fb_write:
        Option<unsafe extern "C" fn(*mut FbInfo, *const c_char, usize, *mut c_long) -> isize>,
    /// Validates and adjusts `var` to a mode the driver can support.
    ///
    /// Returns `0` on success or a negative errno if the mode cannot be made valid.
    /// The callback must not modify driver-private state through `info.par`.
    ///
    /// # Safety
    /// `var` must be writable and `info` must remain live for the call.
    pub fb_check_var: Option<unsafe extern "C" fn(*mut FbVarScreenInfo, *mut FbInfo) -> c_int>,
    /// Applies the active framebuffer mode in `info.var` to the hardware.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must point to a live, initialized `FbInfo`.
    pub fb_set_par: Option<unsafe extern "C" fn(*mut FbInfo) -> c_int>,
    /// Programs one palette entry with 16-bit red, green, blue, and transparency values.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must point to a live `FbInfo`; the component values follow the fbdev
    /// 16-bit palette convention.
    pub fb_setcolreg: Option<unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut FbInfo) -> c_int>,
    /// Programs the color registers described by `cmap` in one batch.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `cmap` and every non-null component array it references must be valid for the call.
    pub fb_setcmap: Option<unsafe extern "C" fn(*mut FbCmap, *mut FbInfo) -> c_int>,
    /// Blanks or unblanks the display using an fbdev blanking level (`FB_BLANK_*`).
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must point to a live `FbInfo`, and `blank` must be a valid blanking level.
    pub fb_blank: Option<unsafe extern "C" fn(c_int, *mut FbInfo) -> c_int>,
    /// Updates the visible framebuffer origin from `var`'s panning offsets.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `var` must be readable and `info` live; the requested offsets must satisfy the
    /// configured virtual-size and pan-step constraints.
    pub fb_pan_display: Option<unsafe extern "C" fn(*mut FbVarScreenInfo, *mut FbInfo) -> c_int>,
    /// Fills a rectangular region with a solid color.
    ///
    /// # Safety
    /// `info` must be live and `rect` must point to a valid `FbFillRect` for the call.
    pub fb_fillrect: Option<unsafe extern "C" fn(*mut FbInfo, *const FbFillRect)>,
    /// Copies a rectangular region to another position in the framebuffer.
    ///
    /// # Safety
    /// `info` must be live and `region` must point to a valid `FbCopyArea` for the call.
    pub fb_copyarea: Option<unsafe extern "C" fn(*mut FbInfo, *const FbCopyArea)>,
    /// Draws the image described by `image` into the framebuffer.
    ///
    /// # Safety
    /// `info` must be live and `image`, including any non-null `data` and color-map
    /// pointers, must remain valid for the call.
    pub fb_imageblit: Option<unsafe extern "C" fn(*mut FbInfo, *const FbImage)>,
    /// Updates or queries the hardware cursor described by `cursor`.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must be live and `cursor` must point to a valid fbdev cursor request.
    pub fb_cursor: Option<unsafe extern "C" fn(*mut FbInfo, *mut FbCursor) -> c_int>,
    /// Waits for pending accelerated drawing to become idle.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must point to a live, initialized `FbInfo`.
    pub fb_sync: Option<unsafe extern "C" fn(*mut FbInfo) -> c_int>,
    /// Handles a driver-specific ioctl request identified by `cmd` and `arg`.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must be live, and `arg` must satisfy the pointer or value contract of `cmd`.
    pub fb_ioctl: Option<unsafe extern "C" fn(*mut FbInfo, u32, c_ulong) -> c_int>,
    /// Handles a 32-bit compatibility ioctl request identified by `cmd` and `arg`.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must be live, and `arg` must satisfy the compatibility contract of `cmd`.
    pub fb_compat_ioctl: Option<unsafe extern "C" fn(*mut FbInfo, u32, c_ulong) -> c_int>,
    /// Maps framebuffer memory into the virtual memory area described by `vma`.
    ///
    /// Returns `0` on success or a negative errno on failure.
    ///
    /// # Safety
    /// `info` must be live and `vma` must point to a valid, exclusively managed mapping.
    pub fb_mmap: Option<unsafe extern "C" fn(*mut FbInfo, *mut VmAreaStruct) -> c_int>,
    /// Reports the supported blit dimensions for `var` in `caps`.
    ///
    /// # Safety
    /// `info`, `caps`, and `var` must remain valid for the call, with `caps` writable.
    pub fb_get_caps:
        Option<unsafe extern "C" fn(*mut FbInfo, *mut FbBlitCaps, *mut FbVarScreenInfo)>,
    /// Releases resources associated with the framebuffer during teardown.
    ///
    /// # Safety
    /// `info` must point to a live framebuffer that is no longer in use elsewhere.
    pub fb_destroy: Option<unsafe extern "C" fn(*mut FbInfo)>,
}

// These callback records are pointers only in `fb_ops`; fbmem does not embed
// them, and the actual records are owned by fbcon / the relevant driver.
/// Solid-color rectangle fill request consumed by `FbOps::fb_fillrect`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbFillRect {
    /// Destination x coordinate in pixels, relative to the framebuffer origin.
    pub dx: u32,
    /// Destination y coordinate in scanlines, relative to the framebuffer origin.
    pub dy: u32,
    /// Rectangle width in pixels.
    pub width: u32,
    /// Rectangle height in scanlines.
    pub height: u32,
    /// Packed pixel value used to fill the rectangle.
    pub color: u32,
    /// Raster operation selecting copy or XOR composition.
    pub rop: u32,
}
/// Rectangular copy request consumed by `FbOps::fb_copyarea`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbCopyArea {
    /// Source origin x coordinate in pixels.
    pub sx: u32,
    /// Source origin y coordinate in scanlines.
    pub sy: u32,
    /// Destination origin x coordinate in pixels.
    pub dx: u32,
    /// Destination origin y coordinate in scanlines.
    pub dy: u32,
    /// Copied region width in pixels.
    pub width: u32,
    /// Copied region height in scanlines.
    pub height: u32,
}
/// Image drawing request consumed by `FbOps::fb_imageblit`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbImage {
    /// Destination x coordinate in pixels, relative to the framebuffer origin.
    pub dx: u32,
    /// Destination y coordinate in scanlines, relative to the framebuffer origin.
    pub dy: u32,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in scanlines.
    pub height: u32,
    /// Foreground packed pixel color used for monochrome bitmaps.
    pub fg_color: u32,
    /// Background packed pixel color used for monochrome bitmaps.
    pub bg_color: u32,
    /// Bit depth of the image data (for example, `1` for monochrome bitmaps).
    pub depth: u8,
    /// Pointer to the image data; the layout depends on `depth`, `width`, and `height`.
    pub data: *const c_char,
    /// Color map used for indexed-color images.
    pub cmap: FbCmap,
}
/// Opaque hardware-cursor update passed to `FbOps::fb_cursor`.
#[repr(C)]
pub struct FbCursor {
    _opaque: [u8; 0],
}
/// Opaque blit-capability result populated for `FbOps::fb_get_caps`.
#[repr(C)]
pub struct FbBlitCaps {
    _opaque: [u8; 0],
}
/// Fixed video timing description stored in framebuffer modelists.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbVideoMode {
    /// Optional NUL-terminated mode name, or null when unnamed.
    pub name: *const c_char,
    /// Optional vertical refresh rate in Hz; zero when unspecified.
    pub refresh: u32,
    /// Active horizontal resolution in pixels.
    pub xres: u32,
    /// Active vertical resolution in pixels.
    pub yres: u32,
    /// Pixel clock period in picoseconds.
    pub pixclock: u32,
    /// Horizontal timing delay from sync to active picture, in pixel clocks.
    pub left_margin: u32,
    /// Horizontal timing delay from active picture to sync, in pixel clocks.
    pub right_margin: u32,
    /// Vertical timing delay from sync to active picture, in scanlines.
    pub upper_margin: u32,
    /// Vertical timing delay from active picture to sync, in scanlines.
    pub lower_margin: u32,
    /// Horizontal sync pulse width in pixel clocks.
    pub hsync_len: u32,
    /// Vertical sync pulse width in scanlines.
    pub vsync_len: u32,
    /// Sync-polarity and broadcast-timing flags (`FB_SYNC_*`).
    pub sync: u32,
    /// Video-mode flags such as interlacing, double scan, or vertical wrap.
    pub vmode: u32,
    /// Mode provenance flags describing how the timing was obtained (`FB_MODE_IS_*`).
    pub flag: u32,
}

/// Intrusive list node pairing a framebuffer mode list link with its timing.
#[repr(C)]
pub struct FbModelist {
    /// Intrusive list linkage to adjacent `FbModelist` nodes.
    pub list: ListHead,
    /// Video timing carried by this list node.
    pub mode: FbVideoMode,
}

/// `struct fb_info` for the selected Linux 7.2.3 x86_64 configuration.
#[repr(C)]
pub struct FbInfo {
    /// Reference count protecting the framebuffer object's lifetime.
    pub count: RefcountT,
    /// Zero-based framebuffer device index in `0..FB_MAX`.
    pub node: c_int,
    /// Device capability and behavior flags (`FBINFO_*`).
    pub flags: c_int,
    /// fbcon rotation hint: `-1` for no preference, otherwise an `FB_ROTATE_*` code.
    pub fbcon_rotate_hint: c_int,
    /// Mutex protecting open, release, and ioctl state.
    pub lock: Mutex,
    /// Mutex protecting mmap operations and framebuffer memory fields.
    pub mm_lock: Mutex,
    /// Active variable screen parameters such as resolution, pixel format, and timing.
    pub var: FbVarScreenInfo,
    /// Driver-fixed geometry, memory layout, and accelerator metadata.
    pub fix: FbFixScreenInfo,
    /// Monitor specifications parsed from EDID.
    pub monspecs: FbMonSpecs,
    /// Mapping descriptor for the framebuffer's main drawing buffer.
    pub pixmap: FbPixmap,
    /// Mapping descriptor for the hardware cursor or sprite buffer.
    pub sprite: FbPixmap,
    /// Current color map for indexed or pseudo-color displays.
    pub cmap: FbCmap,
    /// List head linking supported `FbModelist` entries.
    pub modelist: ListHead,
    /// Pointer to the currently selected `FbVideoMode`, or null when none is selected.
    pub mode: *mut FbVideoMode,
    /// Current blanking level (`FB_BLANK_*`).
    pub blank: c_int,
    /// Delayed work item used by fbdev deferred I/O.
    pub deferred_work: DelayedWork,
    /// Optional deferred-I/O configuration supplied by the driver.
    pub fbdefio: *mut FbDeferredIo,
    /// Opaque per-framebuffer state used by deferred I/O.
    pub fbdefio_state: *mut FbDeferredIoState,
    /// Pointer to the driver's immutable framebuffer operation table.
    pub fbops: *const FbOps,
    /// Parent device associated with this framebuffer, if any.
    pub device: *mut c_void,
    /// Framebuffer device instance exposed by the fbdev core, if any.
    pub dev: *mut c_void,
    /// Virtual base address of the mapped framebuffer memory.
    ///
    /// Linux exposes this pointer and `screen_buffer` as an anonymous union.
    /// A single pointer has the same C layout while retaining direct access.
    pub screen_base: *mut c_char,
    /// Size in bytes of the mapped framebuffer memory, or zero when not ioremapped.
    pub screen_size: c_ulong,
    /// Optional driver-owned palette used by generic color-expansion helpers.
    pub pseudo_palette: *mut c_void,
    /// Current hardware lifecycle state (`FBINFO_STATE_RUNNING` or `FBINFO_STATE_SUSPENDED`).
    pub state: u32,
    /// Private framebuffer-console state; reserved for fbcon use.
    pub fbcon_par: *mut c_void,
    /// Driver-private tail (separately allocated after `fb_info`).
    pub par: *mut c_void,
    /// When true, suspend and resume do not require a virtual-terminal switch.
    pub skip_vt_switch: bool,
    /// When true, panic handling skips this framebuffer.
    pub skip_panic: bool,
}

/// Maximum number of framebuffer devices supported by fbdev.
pub const FB_MAX: usize = 32;
/// `FbInfo::state` value indicating normal framebuffer operation.
pub const FBINFO_STATE_RUNNING: u32 = 0;
/// `FbInfo::state` value indicating that the framebuffer is suspended.
pub const FBINFO_STATE_SUSPENDED: u32 = 1;
/// Pixmap flag selecting the default scratch buffer maintained internally by fbcon.
pub const FB_PIXMAP_DEFAULT: u32 = 1;
/// `FbInfo::flags` bit indicating that the framebuffer is in system RAM, not device memory.
pub const FBINFO_VIRTFB: u32 = 0x0004;
/// `FbInfo::flags` hint that software reads are faster than hardware rendering.
pub const FBINFO_READS_FAST: u32 = 0x0080;
/// `FbInfo::flags` bit suppressing physical `smem_start` in `FBIOGET_FSCREENINFO`.
pub const FBINFO_HIDE_SMEM_START: u32 = 0x0020_0000;
/// fbdev blanking level 4 with the screen, horizontal sync, and vertical sync all off.
pub const FB_BLANK_POWERDOWN: c_int = 4;

// Linux x86_64 ABI anchors from the configured fbdev headers.
const _: () = assert!(size_of::<FbVarScreenInfo>() == 160);
const _: () = assert!(size_of::<FbFixScreenInfo>() == 80);
const _: () = assert!(size_of::<FbCmap>() == 40);
const _: () = assert!(size_of::<FbDeferredIo>() == 32);
const _: () = assert!(size_of::<FbOps>() == 168);
const _: () = assert!(size_of::<FbFillRect>() == 24);
const _: () = assert!(size_of::<FbCopyArea>() == 24);
const _: () = assert!(size_of::<FbImage>() == 80);
const _: () = assert!(size_of::<FbMonSpecs>() == 144);
const _: () = assert!(size_of::<FbPixmap>() == 72);
const _: () = assert!(size_of::<FbVideoMode>() == 64);
const _: () = assert!(size_of::<FbModelist>() == 80);
const _: () = assert!(align_of::<FbInfo>() == 8);
const _: () = assert!(size_of::<FbInfo>() == 848);
const _: () = assert!(offset_of!(FbInfo, var) == 64);
const _: () = assert!(offset_of!(FbInfo, fix) == 224);
const _: () = assert!(offset_of!(FbInfo, monspecs) == 304);
const _: () = assert!(offset_of!(FbInfo, pixmap) == 448);
const _: () = assert!(offset_of!(FbInfo, sprite) == 520);
const _: () = assert!(offset_of!(FbInfo, cmap) == 592);
const _: () = assert!(offset_of!(FbInfo, modelist) == 632);
const _: () = assert!(offset_of!(FbInfo, mode) == 648);
const _: () = assert!(offset_of!(FbInfo, blank) == 656);
const _: () = assert!(offset_of!(FbInfo, deferred_work) == 664);
const _: () = assert!(offset_of!(FbInfo, fbdefio) == 752);
const _: () = assert!(offset_of!(FbInfo, fbdefio_state) == 760);
const _: () = assert!(offset_of!(FbInfo, fbops) == 768);
const _: () = assert!(offset_of!(FbInfo, device) == 776);
const _: () = assert!(offset_of!(FbInfo, dev) == 784);
const _: () = assert!(offset_of!(FbInfo, screen_base) == 792);
const _: () = assert!(offset_of!(FbInfo, screen_size) == 800);
const _: () = assert!(offset_of!(FbInfo, pseudo_palette) == 808);
const _: () = assert!(offset_of!(FbInfo, state) == 816);
const _: () = assert!(offset_of!(FbInfo, fbcon_par) == 824);
const _: () = assert!(offset_of!(FbInfo, par) > offset_of!(FbInfo, fbcon_par));
const _: () = assert!(offset_of!(FbInfo, skip_vt_switch) == 840);
const _: () = assert!(offset_of!(FbInfo, skip_panic) == 841);
