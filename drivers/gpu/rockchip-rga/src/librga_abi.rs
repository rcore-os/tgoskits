//! librga kernel ioctl ABI (RGA_BLIT_SYNC 0x5017) + translation to RgaOperation.
//! Struct mirrors verified 2026-06-24 against the MultiRGA v1.3.1 kernel driver
//! (radxa/kernel linux-6.1-stan-rkr1, drivers/video/rockchip/rga3/include/rga.h).
//! Sizes confirmed via LP64 C probe (same alignment as aarch64).

use crate::{
    error::{Result, RgaError},
    operation::{Blit, CscStandard, ImageDesc, PixelFormat, Rect, RgaOperation},
};

// --- ioctl commands (rga.h:27-40) ---

/// Legacy ioctl command for one synchronous RGA blit.
pub const RGA_BLIT_SYNC: u32 = 0x5017;
/// Legacy ioctl command for queueing an asynchronous blit.
pub const RGA_BLIT_ASYNC: u32 = 0x5018;
/// Legacy ioctl command to flush queued RGA jobs.
pub const RGA_FLUSH: u32 = 0x5019;
/// Legacy ioctl command to query completion of an asynchronous blit.
pub const RGA_GET_RESULT: u32 = 0x501a;
/// Legacy ioctl command to query the RGA driver version.
pub const RGA_GET_VERSION: u32 = 0x501b;
/// Legacy ioctl command to request cache maintenance for RGA buffers.
pub const RGA_CACHE_FLUSH: u32 = 0x501c;

/// render_mode (rga.h process mode enum). CONFIRMED on the MultiRGA v1.3.1 driver.
pub const RENDER_BITBLT: u8 = 0;
/// Render-mode value selecting a solid-color rectangle fill.
pub const RENDER_COLOR_FILL: u8 = 2;

// --- New-style ioctl commands (rga.h, _IOC with magic 'r') ---
// RGA_IOC_MAGIC = 'r' (0x72). Computed from the kernel source:
//   _IOWR('r', 3, sizeof(struct rga_buffer_pool)) = _IOWR(0x72, 3, 16)
//   _IOW('r',  4, sizeof(struct rga_buffer_pool)) = _IOW(0x72, 4, 16)
// sizeof(rga_buffer_pool) = 16 (uint64_t + uint32_t, padded to 8-byte alignment).
/// `_IOWR` ioctl importing external buffers and writing back their assigned handles.
pub const RGA_IOC_IMPORT_BUFFER: u32 = 0xC0107203;
/// `_IOW` ioctl releasing imported buffer handles.
pub const RGA_IOC_RELEASE_BUFFER: u32 = 0x40107204;
// Version queries librga calls at init (rga.h):
//   _IOR('r', 1, sizeof(rga_version_t)=28)      → driver version
//   _IOR('r', 2, sizeof(rga_hw_versions_t)=144) → per-core hw versions
/// `_IOR` ioctl returning the kernel driver version as [`RgaVersionT`].
pub const RGA_IOC_GET_DRVIER_VERSION: u32 = 0x801C_7201;
/// `_IOR` ioctl returning per-core hardware versions as [`RgaHwVersions`].
pub const RGA_IOC_GET_HW_VERSION: u32 = 0x8090_7202;
// Job-scheduler request API (librga ≥ v1.9 im2d path):
//   _IOR('r',  5, sizeof(uint32_t)=4)            → create, returns request id
//   _IOWR('r', 6, sizeof(rga_user_request)=152)  → submit (run)
//   _IOWR('r', 7, sizeof(rga_user_request)=152)  → config (stage, no run)
//   _IOWR('r', 8, sizeof(uint32_t)=4)            → cancel
/// `_IOR` ioctl creating a job-scheduler request and returning its `u32` identifier.
pub const RGA_IOC_REQUEST_CREATE: u32 = 0x8004_7205;
/// `_IOWR` ioctl staging and synchronously running a [`RgaUserRequest`].
pub const RGA_IOC_REQUEST_SUBMIT: u32 = 0xC098_7206;
/// `_IOWR` ioctl staging tasks for an existing [`RgaUserRequest`] without running them.
pub const RGA_IOC_REQUEST_CONFIG: u32 = 0xC098_7207;
/// `_IOWR` ioctl cancelling an existing request by its `u32` identifier.
pub const RGA_IOC_REQUEST_CANCEL: u32 = 0xC004_7208;

/// Buffer type constants for rga_external_buffer.type (rga.h enum rga_memory_type).
pub const RGA_DMA_BUFFER: u32 = 0;
/// Buffer type selector for a userspace virtual address.
pub const RGA_VIRTUAL_ADDRESS: u32 = 1;
/// Buffer type selector for a raw physical address.
pub const RGA_PHYSICAL_ADDRESS: u32 = 2;
/// Buffer type selector for a DMA-buffer pointer.
pub const RGA_DMA_BUFFER_PTR: u32 = 3;

// --- Sub-structs (rga.h, in declaration order) ---

/// Kernel `rga_img_info_t` (rga.h). arm64/LP64 sizeof == 56 (verified via C probe).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RgaImgInfo {
    /// Luma/RGB base: physical address, dma-buf fd, or imported handle.
    pub yrgb_addr: u64, // offset 0
    /// Chroma plane base or handle; zero when absent or contiguous after luma.
    pub uv_addr: u64, // offset 8
    /// Base or handle of a separate Cr plane for planar YUV; zero otherwise.
    pub v_addr: u64, // offset 16
    /// Surface format code: kernel `rga_surf_format` or shifted librga `RK_FORMAT`.
    pub format: u32, // offset 24  (kernel enum rga_surf_format, NOT librga RK_FORMAT)
    /// Active, visible width in pixels.
    pub act_w: u16, // offset 28
    /// Active, visible height in pixels.
    pub act_h: u16, // offset 30
    /// Horizontal crop or placement offset in pixels.
    pub x_offset: u16, // offset 32
    /// Vertical crop or placement offset in pixels.
    pub y_offset: u16, // offset 34
    /// Virtual surface width in pixels; the backend derives byte stride from it.
    pub vir_w: u16, // offset 36
    /// Virtual surface height in pixels; used to compute the full luma extent.
    pub vir_h: u16, // offset 38
    /// Endianness selector for the plane; the current backend assumes little-endian.
    pub endian_mode: u16, // offset 40
    /// Alpha-channel swap selector.
    pub alpha_swap: u16, // offset 42
    /// Per-image rotation/transform selector; the current path assumes identity.
    pub rotate_mode: u16, // offset 44  (NEW — was missing in old mirror)
    /// Read/tiling mode flags, such as raster, tile, or FBC on RGA3.
    pub rd_mode: u16, // offset 46  (NEW)
    /// Compact 10-bit pixel storage selector.
    pub compact_mode: u16, // offset 48  (NEW)
    /// Endianness selector for 10-bit pixel storage.
    pub is_10b_endian: u16, // offset 50  (NEW)
    /// Nonzero when this image slot participates in the operation.
    pub enable: u16, // offset 52  (NEW)
}

/// Endpoint-form clipping rectangle used by [`RgaReq::clip`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RectT {
    /// Minimum horizontal clip coordinate in pixels.
    pub xmin: u16,
    /// Maximum horizontal clip coordinate in pixels.
    pub xmax: u16,
    /// Minimum vertical clip coordinate in pixels.
    pub ymin: u16,
    /// Maximum vertical clip coordinate in pixels.
    pub ymax: u16,
}

/// Gradient color-fill coefficients for the alpha, blue, green, and red channels.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ColorFill {
    /// Signed X-axis gradient coefficient for the alpha channel.
    pub gr_x_a: i16,
    /// Signed Y-axis gradient coefficient for the alpha channel.
    pub gr_y_a: i16,
    /// Signed X-axis gradient coefficient for the blue channel.
    pub gr_x_b: i16,
    /// Signed Y-axis gradient coefficient for the blue channel.
    pub gr_y_b: i16,
    /// Signed X-axis gradient coefficient for the green channel.
    pub gr_x_g: i16,
    /// Signed Y-axis gradient coefficient for the green channel.
    pub gr_y_g: i16,
    /// Signed X-axis gradient coefficient for the red channel.
    pub gr_x_r: i16,
    /// Signed Y-axis gradient coefficient for the red channel.
    pub gr_y_r: i16,
}

/// Two-dimensional pixel coordinate used by line drawing.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PointT {
    /// Horizontal pixel coordinate.
    pub x: u16,
    /// Vertical pixel coordinate.
    pub y: u16,
}

/// Line-drawing descriptor embedded in [`RgaReq`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct LineDraw {
    /// Line start point in source pixel coordinates.
    pub start_point: PointT,
    /// Line end point in source pixel coordinates.
    pub end_point: PointT,
    /// Packed line color.
    pub color: u32,
    /// Line-mode flags.
    pub flag: u32,
    /// Line width in pixels.
    pub line_width: u32,
}

/// Per-channel fading/shading values for a render operation.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Fading {
    /// Blue-channel fading value.
    pub b: u8,
    /// Green-channel fading value.
    pub g: u8,
    /// Red-channel fading value.
    pub r: u8,
    /// Reserved padding byte; keep zero.
    pub res: u8,
}

/// Kernel `struct rga_mmu_t` (rga.h). arm64/LP64 sizeof == 24.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MmuInfo {
    /// Nonzero enables the local MMU for this request.
    pub mmu_en: u8,
    /// 7 bytes implicit padding to align base_addr at offset 8.
    pub _pad: [u8; 7],
    /// Physical base of the page table used when `mmu_en` is set.
    pub base_addr: u64,
    /// MMU mode and attribute flags for the request.
    pub mmu_flag: u32,
}

/// Three signed fixed-point matrix coefficients and a shared output offset.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CscCoe {
    /// Signed coefficient for the R/V component in this CSC row.
    pub r_v: i16,
    /// Signed coefficient for the G/Y component in this CSC row.
    pub g_y: i16,
    /// Signed coefficient for the B/U component in this CSC row.
    pub b_u: i16,
    /// Signed additive offset applied after the row's matrix terms.
    pub off: i32,
}

/// Explicit full color-space conversion matrix and enable flag.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FullCsc {
    /// Nonzero enables use of the supplied `full_csc` coefficients.
    pub flag: u8,
    /// Coefficient row for the Y output component.
    pub coe_y: CscCoe,
    /// Coefficient row for the U output component.
    pub coe_u: CscCoe,
    /// Coefficient row for the V output component.
    pub coe_v: CscCoe,
}

/// Numeric output range for one CSC component.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CscRange {
    /// Upper clipping bound for the component.
    pub max: u16,
    /// Lower clipping bound for the component.
    pub min: u16,
}

/// Output clipping ranges used with [`FullCsc`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CscClip {
    /// Luma output clipping range.
    pub y: CscRange,
    /// Chroma output clipping range.
    pub uv: CscRange,
}

/// Mosaic-effect controls embedded in [`RgaReq`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MosaicInfo {
    /// Nonzero enables the mosaic effect.
    pub enable: u8,
    /// Mosaic mode selector.
    pub mode: u8,
}

/// Per-component bounds used by OSD inversion calculations.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OsdInvertFactor {
    /// Upper alpha bound used in the inversion formula.
    pub alpha_max: u8,
    /// Lower alpha bound used in the inversion formula.
    pub alpha_min: u8,
    /// Upper luma/green bound used in the inversion formula.
    pub yg_max: u8,
    /// Lower luma/green bound used in the inversion formula.
    pub yg_min: u8,
    /// Upper chroma/red-blue bound used in the inversion formula.
    pub crb_max: u8,
    /// Lower chroma/red-blue bound used in the inversion formula.
    pub crb_min: u8,
}

/// Packed 32-bit color used by 2-bpp OSD palettes.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RgaColor {
    /// Color stored with red, green, blue, and alpha bytes in little-endian order.
    pub value: u32,
}

/// Format and palette controls for 2-bpp OSD data.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OsdBpp2 {
    /// Color/alpha bit-order selector: 0 for CA, 1 for AC.
    pub ac_swap: u8,
    /// Endianness selector: 0 for big-endian, 1 for little-endian.
    pub endian_swap: u8,
    /// Explicit padding aligning `color0` and `color1` to 4 bytes; keep zero.
    pub _pad: [u8; 2], // align RgaColor (u32) to 4
    /// First palette color for 2-bpp OSD data.
    pub color0: RgaColor,
    /// Second palette color for 2-bpp OSD data.
    pub color1: RgaColor,
}

/// OSD statistics, block, and inversion mode controls.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OsdModeCtrl {
    /// OSD calculation mode selector (statistics or automatic inversion overlap).
    pub mode: u8, // offset 0
    /// Calculation direction: 0 for horizontal, 1 for vertical.
    pub direction_mode: u8, // offset 1
    /// Width source: 0 for fixed block width, 1 for LUT-derived width.
    pub width_mode: u8, // offset 2
    /// Explicit padding before `block_fix_width`; keep zero.
    pub _pad0: u8, // offset 3 (align u16)
    /// Fixed block width selector; hardware width is `(block_fix_width + 1) * 2` pixels.
    pub block_fix_width: u16, // offset 4
    /// Number of OSD blocks.
    pub block_num: u8, // offset 6
    /// Explicit padding before `flags_index`; keep zero.
    pub _pad1: u8, // offset 7 (align u16)
    /// Index into the auto-inversion flags table.
    pub flags_index: u16, // offset 8
    /// Inversion color source: 0 for source1 color, 1 for configured data color.
    pub color_mode: u8, // offset 10
    /// Inversion flag source: 0 for RAM flags, 1 for the previous user result.
    pub invert_flags_mode: u8, // offset 11
    /// Default OSD result: 0 for bright, 1 for dark.
    pub default_color_sel: u8, // offset 12
    /// Bitmask selecting which OSD channels participate in inversion.
    pub invert_enable: u8, // offset 13
    /// Inversion calculation mode: 0 for normal `max - data`, 1 for swapped.
    pub invert_mode: u8, // offset 14
    /// Luma threshold above which the OSD flag becomes 1.
    pub invert_thresh: u8, // offset 15
    /// Index of the variable-width OSD configuration.
    pub unfix_index: u8, // offset 16
    /// Trailing ABI padding byte; keep zero.
    pub _pad_end: u8, // offset 17 (align struct to 2)
}

/// OSD inversion and palette state embedded in [`RgaReq`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct OsdInfo {
    /// Nonzero enables OSD processing.
    pub enable: u8,
    /// Explicit padding aligning `mode_ctrl` to 2 bytes; keep zero.
    pub _pad0: u8, // align mode_ctrl to 2
    /// OSD calculation and inversion mode controls.
    pub mode_ctrl: OsdModeCtrl, // offset 2 (sizeof=18)
    /// Bounds used by the alpha, luma, and chroma inversion formulas.
    pub cal_factor: OsdInvertFactor, // offset 20 (sizeof=6)
    /// Explicit padding aligning `bpp2_info` to 4 bytes; keep zero.
    pub _pad1: [u8; 2], // offset 26, align bpp2_info to 4
    /// Format and palette controls for 2-bpp OSD data.
    pub bpp2_info: OsdBpp2, // offset 28 (sizeof=12)
    /// First 32-bit word of the previous OSD iteration flags.
    pub last_flags0: u32, // offset 40
    /// Second 32-bit word of the previous OSD iteration flags.
    pub last_flags1: u32, // offset 44
    /// First 32-bit word of the current OSD flags.
    pub cur_flags0: u32, // offset 48
    /// Second 32-bit word of the current OSD flags.
    pub cur_flags1: u32, // offset 52
}

/// Configuration for early pre-interrupt events during reads and writes.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PreIntrInfo {
    /// Nonzero enables pre-interrupt generation.
    pub enable: u8,
    /// Enable pre-interrupts based on read progress.
    pub read_intr_en: u8,
    /// Enable pre-interrupts based on write progress.
    pub write_intr_en: u8,
    /// Enable holding reads after the read threshold is reached.
    pub read_hold_en: u8,
    /// Read threshold count that triggers a pre-interrupt.
    pub read_threshold: u32,
    /// Write position at which pre-interrupt reporting starts.
    pub write_start: u32,
    /// Interval between successive write pre-interrupt events.
    pub write_step: u32,
}

/// Kernel `struct rga_feature` — bitfield u32.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RgaFeature {
    /// Raw 32-bit feature bitfield whose layout follows the kernel RGA UAPI.
    pub bits: u32,
}

// --- Import/release buffer structs (rga.h) ---

/// Kernel `struct rga_memory_parm` (rga.h). sizeof == 16.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, bytemuck::Zeroable, bytemuck::Pod)]
pub struct RgaMemoryParm {
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
    /// Kernel RGA surface format code.
    pub format: u32,
    /// Buffer size in bytes.
    pub size: u32,
}

/// Kernel `struct rga_external_buffer` (rga.h). sizeof == 288 on LP64.
/// Userspace fills memory + type + memory_parm; kernel fills handle.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Zeroable, bytemuck::Pod)]
pub struct RgaExternalBuffer {
    /// DMA-buf file descriptor or raw physical address selected by `type`.
    pub memory: u64, // offset 0: dma-buf fd or phys addr
    /// Memory type selector, such as [`RGA_DMA_BUFFER`] or [`RGA_PHYSICAL_ADDRESS`].
    pub r#type: u32, // offset 8: RGA_DMA_BUFFER / RGA_DMA_BUFFER_PTR
    /// Kernel-assigned buffer handle: output on import and input on release.
    pub handle: u32, // offset 12: output handle (filled by kernel)
    /// Width, height, format, and byte size metadata for the imported buffer.
    pub memory_parm: RgaMemoryParm, // offset 16
    /// Reserved kernel ABI bytes; userspace should keep them zero.
    pub _reserve: [u8; 252], // offset 32  (kernel: uint8_t reserve[252])
    /// Explicit LP64 tail padding bringing the struct to 288 bytes; keep zero.
    pub _padding: [u8; 4], // offset 284: explicit LP64 tail padding
}

impl Default for RgaExternalBuffer {
    fn default() -> Self {
        Self {
            memory: 0,
            r#type: 0,
            handle: 0,
            memory_parm: RgaMemoryParm::default(),
            _reserve: [0; 252],
            _padding: [0; 4],
        }
    }
}

/// Kernel `struct rga_buffer_pool` (rga.h). sizeof == 16 on LP64.
/// Passed as the ioctl argument for IMPORT/RELEASE_BUFFER.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct RgaBufferPool {
    /// Userspace address of the `RgaExternalBuffer` array.
    pub buffers_ptr: u64, // userspace pointer to RgaExternalBuffer array
    /// Number of entries in the buffer array.
    pub size: u32, // number of buffers
}

// --- Version-query structs (rga.h) ---

/// Kernel `struct rga_version_t` (rga.h). sizeof == 28.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, bytemuck::Zeroable, bytemuck::Pod)]
pub struct RgaVersionT {
    /// Major driver or hardware version number.
    pub major: u32,
    /// Minor version number.
    pub minor: u32,
    /// Revision number.
    pub revision: u32,
    /// NUL-padded, 16-byte human-readable version string.
    pub string: [u8; 16],
}

/// Kernel `struct rga_hw_versions_t` (rga.h). sizeof == 144. `size` = number of cores.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, bytemuck::Zeroable, bytemuck::Pod)]
pub struct RgaHwVersions {
    /// Version descriptors for up to five hardware cores.
    pub version: [RgaVersionT; 5],
    /// Number of populated entries in `version` (the detected core count).
    pub size: u32,
}

/// Kernel `struct rga_user_request` (rga.h). sizeof == 152. The ioctl argument for
/// RGA_IOC_REQUEST_SUBMIT / RGA_IOC_REQUEST_CONFIG. `task_ptr` points to a `task_num`-long
/// array of `RgaReq`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RgaUserRequest {
    /// Userspace address of an array of `task_num` [`RgaReq`] tasks.
    pub task_ptr: u64,
    /// Number of tasks at `task_ptr`; zero on submit uses previously staged tasks.
    pub task_num: u32,
    /// Identifier created by [`RGA_IOC_REQUEST_CREATE`] for config, submit, or cancel.
    pub id: u32,
    /// Synchronous or asynchronous mode selector; async submission is currently rejected.
    pub sync_mode: u32,
    /// Release-fence fd for async submission, 0 or `u32::MAX` (C `-1`) when unused.
    pub release_fence_fd: u32,
    /// Driver-specific multiprocessing configuration flags carried by the request.
    pub mpi_config_flags: u32,
    /// Acquire-fence fd for async submission, 0 or `u32::MAX` (C `-1`) when unused.
    pub acquire_fence_fd: u32,
    /// Reserved ABI bytes for forward compatibility; keep zero.
    pub reservr: [u8; 120],
}

impl Default for RgaUserRequest {
    fn default() -> Self {
        // SAFETY: all-zero is valid for this repr(C) struct (no pointers/invariants).
        unsafe { core::mem::zeroed() }
    }
}

const _: () = assert!(core::mem::size_of::<RgaVersionT>() == 28);
const _: () = assert!(core::mem::offset_of!(RgaVersionT, major) == 0);
const _: () = assert!(core::mem::offset_of!(RgaVersionT, minor) == 4);
const _: () = assert!(core::mem::offset_of!(RgaVersionT, revision) == 8);
const _: () = assert!(core::mem::offset_of!(RgaVersionT, string) == 12);
const _: () = assert!(core::mem::size_of::<RgaHwVersions>() == 144);
const _: () = assert!(core::mem::offset_of!(RgaHwVersions, version) == 0);
const _: () = assert!(core::mem::offset_of!(RgaHwVersions, size) == 140);
const _: () = assert!(core::mem::size_of::<RgaUserRequest>() == 152);
const _: () = assert!(core::mem::size_of::<RgaExternalBuffer>() == 288);
const _: () = assert!(core::mem::offset_of!(RgaExternalBuffer, memory) == 0);
const _: () = assert!(core::mem::offset_of!(RgaExternalBuffer, r#type) == 8);
const _: () = assert!(core::mem::offset_of!(RgaExternalBuffer, handle) == 12);
const _: () = assert!(core::mem::offset_of!(RgaExternalBuffer, memory_parm) == 16);
const _: () = assert!(core::mem::offset_of!(RgaExternalBuffer, _reserve) == 32);
const _: () = assert!(core::mem::offset_of!(RgaExternalBuffer, _padding) == 284);
const _: () = assert!(core::mem::size_of::<RgaMemoryParm>() == 16);
const _: () = assert!(core::mem::offset_of!(RgaMemoryParm, width) == 0);
const _: () = assert!(core::mem::offset_of!(RgaMemoryParm, height) == 4);
const _: () = assert!(core::mem::offset_of!(RgaMemoryParm, format) == 8);
const _: () = assert!(core::mem::offset_of!(RgaMemoryParm, size) == 12);
const _: () = assert!(core::mem::size_of::<RgaBufferPool>() == 16);

// ---------------------------------------------------------------------------
// Main ioctl argument struct
// ---------------------------------------------------------------------------

/// Mirror of `struct rga_req` (kernel rga.h). sizeof == 504 on arm64/LP64
/// (verified 2026-06-24 via C probe from the exact kernel struct definitions).
///
/// Default is implemented manually because several fields are arrays larger than 32 elements
/// (Rust's Default blanket only covers [T; N] for N ≤ 32).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RgaReq {
    /// Operation selector: `RENDER_BITBLT` for copy/blit or `RENDER_COLOR_FILL` for fill.
    pub render_mode: u8,
    /// Explicit padding aligning `src` to 8 bytes; keep zero.
    pub _pad0: [u8; 7], // align rga_img_info_t to 8
    /// Source image descriptor; ignored for color-fill requests.
    pub src: RgaImgInfo, // offset 8
    /// Destination image descriptor used by every render mode.
    pub dst: RgaImgInfo, // offset 64
    /// Pattern image descriptor for pattern and fading operations.
    pub pat: RgaImgInfo, // offset 120
    /// Physical address or imported handle of the ROP mask plane, or zero.
    pub rop_mask_addr: u64, // offset 176
    /// Physical address or imported handle of the color lookup table, or zero.
    pub lut_addr: u64, // offset 184
    /// Destination clipping rectangle in pixel coordinates.
    pub clip: RectT, // offset 192
    /// Sine component of the rotation matrix prepared by librga.
    pub sina: i32, // offset 200
    /// Cosine component of the rotation matrix prepared by librga.
    pub cosa: i32, // offset 204
    /// Bitmask selecting alpha blending and ROP modes; nonzero values are rejected.
    pub alpha_rop_flag: u16, // offset 208
    /// Scaling-filter quality hint; the current parser intentionally ignores it.
    pub scale_mode: u8, // offset 210
    /// Explicit padding aligning the following `u32` fields; keep zero.
    pub _pad1: u8, // offset 211 (padding to align u32)
    /// Upper color-key bound for compositing; nonzero values are rejected.
    pub color_key_max: u32, // offset 212
    /// Lower color-key bound for compositing; nonzero values are rejected.
    pub color_key_min: u32, // offset 216
    /// Packed foreground color; used as the solid-fill color.
    pub fg_color: u32, // offset 220
    /// Packed background color for masking or compositing modes.
    pub bg_color: u32, // offset 224
    /// Gradient-fill coefficients for each color channel.
    pub gr_color: ColorFill, // offset 228
    /// Line-drawing endpoints, color, flags, and width.
    pub line_draw_info: LineDraw, // offset 244
    /// Per-channel fading and shading configuration.
    pub fading: Fading, // offset 264
    /// Porter-Duff blending mode; nonzero values are rejected as unsupported.
    pub pd_mode: u8, // offset 268
    /// Global alpha byte applied by alpha-blend modes.
    pub alpha_global_value: u8, // offset 269
    /// Raster-operation code used when ROP is enabled.
    pub rop_code: u16, // offset 270
    /// Auxiliary filter flag carried by librga; unused by the current draw path.
    pub bsfilter_flag: u8, // offset 272
    /// Palette/indexed-color mode; nonzero values are rejected as unsupported.
    pub palette_mode: u8, // offset 273
    /// YUV-to-RGB mode selector; the current parser derives CSC from the format pair.
    pub yuv2rgb_mode: u8, // offset 274
    /// Pixel endianness mode; the current backend assumes little-endian memory.
    pub endian_mode: u8, // offset 275
    /// Rotation/transform mode; values above 1 are rejected as unsupported.
    pub rotate_mode: u8, // offset 276
    /// Color-fill submode selector; solid fill writes `fg_color` to the destination.
    pub color_fill_mode: u8, // offset 277
    /// Explicit padding aligning `mmu_info` to 8 bytes; keep zero.
    pub _pad2: [u8; 2], // offset 278 (padding to align mmu_info.base_addr at 8)
    /// Local-MMU configuration; ignored while the RGA2 backend runs with the MMU off.
    pub mmu_info: MmuInfo, // offset 280  (1+7pad+8+4 = 20, padded to 24)
    /// Alpha/ROP mode selector used together with `alpha_rop_flag`.
    pub alpha_rop_mode: u8, // offset 304
    /// Source transformation mode selector carried by librga.
    pub src_trans_mode: u8, // offset 305
    /// Dithering quality hint; the current parser intentionally ignores it.
    pub dither_mode: u8, // offset 306
    /// Explicit padding before `full_csc`; keep zero.
    pub _pad3: [u8; 1], // offset 307 (padding to align full_csc)
    /// Explicit full-CSC matrix and enable flag.
    pub full_csc: FullCsc, // offset 308
    /// Input acquire-fence fd, or 0/-1 when unused; the synchronous path ignores it.
    pub in_fence_fd: i32, // offset 348  (full_csc is 40 bytes: flag + 3x csc_coe_t@12)
    /// Requested scheduler core selector; the driver chooses an available core instead.
    pub core: u8, // offset 352
    /// Scheduling priority hint; currently unused by the RGA backend.
    pub priority: u8, // offset 353
    /// Explicit padding aligning `out_fence_fd`; keep zero.
    pub _pad4: [u8; 2], // offset 354
    /// Output release-fence fd, or 0/-1 when unused; the synchronous path does not set it.
    pub out_fence_fd: i32, // offset 356
    /// Nonzero when `src`/`dst` addresses are imported handles rather than fds or raw addresses.
    pub handle_flag: u8, // offset 360
    /// Mosaic-effect settings; not implemented by the current RGA2 path.
    pub mosaic_info: MosaicInfo, // offset 361
    /// Horizontal chroma downsampling mode; not used by the current backend.
    pub uvhds_mode: u8, // offset 363
    /// Vertical chroma downsampling mode; not used by the current backend.
    pub uvvds_mode: u8, // offset 364
    /// OSD inversion and palette configuration; unused by copy, fill, and blit.
    pub osd_info: OsdInfo, // offset 368
    /// Pre-interrupt thresholds and steps; not used by the current backend.
    pub pre_intr_info: PreIntrInfo, // offset 424
    /// Global alpha byte for the foreground plane.
    pub fg_global_alpha: u8, // offset 440
    /// Global alpha byte for the background plane.
    pub bg_global_alpha: u8, // offset 441
    /// Extended feature bitfield associated with this request.
    pub feature: RgaFeature, // offset 444
    /// Output clipping ranges for full-CSC conversion.
    pub full_csc_clip: CscClip, // offset 448
    /// Reserved tail padding keeping the struct at 504 bytes on LP64; keep zero.
    pub _reserved_tail: [u8; 48], // kernel reservr[43] + trailing pad → 504 total
}

// Drift guards — MUST match the arm64/LP64 ABI verified via C probe.
const _: () = assert!(core::mem::size_of::<RgaImgInfo>() == 56);
const _: () = assert!(core::mem::size_of::<RgaReq>() == 504);

impl Default for RgaReq {
    fn default() -> Self {
        // SAFETY: all-zero is valid for this repr(C) struct (no pointers/invariants).
        unsafe { core::mem::zeroed() }
    }
}

// ---------------------------------------------------------------------------
// Parsed types
// ---------------------------------------------------------------------------

/// Decoded image buffer reference extracted from `RgaImgInfo`.
///
/// `addr`/`uv_addr` hold the raw values from the ioctl argument — these are dma-buf fds or
/// physical addresses; the kernel layer resolves them before calling `into_operation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgaBufferRef {
    /// Raw luma/RGB address field from the request before fd or handle resolution.
    pub addr: u64,
    /// Raw chroma address field from the request; zero when no separate plane is given.
    pub uv_addr: u64,
    /// Decoded pixel format of the image plane.
    pub format: PixelFormat,
    /// Active width in pixels.
    pub act_w: u32,
    /// Active height in pixels.
    pub act_h: u32,
    /// Horizontal crop or placement offset in pixels.
    pub x_offset: u32,
    /// Vertical crop or placement offset in pixels.
    pub y_offset: u32,
    /// Virtual surface width in pixels; converted to byte stride by `ImageDesc`.
    pub vir_w: u32,
    /// Virtual surface height in pixels; used to derive full luma extent.
    pub vir_h: u32,
}

/// Which operation shape the parsed request maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedKind {
    /// General crop, scale, place, and optional CSC operation.
    Blit,
    /// Solid-color fill of the destination.
    Fill,
    /// Same-size, same-format non-YUV bitblt.
    Copy,
}

/// A fully-parsed and validated `rga_req` ready for `into_operation`.
#[derive(Debug, Clone, Copy)]
pub struct ParsedRgaReq {
    /// Operation shape selected from `render_mode` and image geometry.
    pub kind: ParsedKind,
    /// Decoded source reference; ignored when `kind` is [`ParsedKind::Fill`].
    pub src: RgaBufferRef,
    /// Decoded destination reference.
    pub dst: RgaBufferRef,
    /// CSC standard selected when source and destination cross YUV/RGB.
    pub csc: Option<CscStandard>,
    /// Packed solid-fill color copied from `RgaReq::fg_color`.
    pub fill_color: u32,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn img_ref(i: &RgaImgInfo) -> Result<RgaBufferRef> {
    Ok(RgaBufferRef {
        addr: i.yrgb_addr,
        uv_addr: i.uv_addr,
        format: rk_format_to_pixel(i.format)?,
        act_w: i.act_w as u32,
        act_h: i.act_h as u32,
        x_offset: i.x_offset as u32,
        y_offset: i.y_offset as u32,
        vir_w: i.vir_w as u32,
        vir_h: i.vir_h as u32,
    })
}

/// Select CSC standard when the src/dst format pair crosses YUV↔RGB.
fn csc_for(src: PixelFormat, dst: PixelFormat, _yuv2rgb_mode: u8) -> Option<CscStandard> {
    if src.is_yuv() != dst.is_yuv() {
        Some(CscStandard::Bt601Limited)
    } else {
        None
    }
}

/// Parse a librga `rga_req` into the supported op shape. Rejects rotation, blend/ROP,
/// and unrecognised render modes.
pub fn parse(req: &RgaReq) -> Result<ParsedRgaReq> {
    // Reject only actual rotation. The bundled librga headers are API
    // 1.10.0_[2], and im2d_type.h defines bit 0 as IM_HAL_TRANSFORM_ROT_90;
    // there is no RGA_MODE_ROTATE_0 symbol. The supported MultiRGA v1.3.1
    // ioctl ABI reports rotate_mode=1 for identity on the target board, while
    // older callers use 0. The engine applies the matrix only to other modes.
    if req.rotate_mode > 1 {
        return Err(RgaError::Unsupported);
    }
    if req.alpha_rop_flag != 0 {
        return Err(RgaError::Unsupported);
    }
    // Features the RGA2 op model can't honour and which would silently MIS-RENDER
    // (change the produced pixels, not merely drop a quality hint) if ignored.
    // Reject them so librga gets EINVAL instead of wrong output. `scale_mode` (the
    // scaling-filter quality) and `dither_mode` are quality hints the engine may
    // safely ignore, so they are deliberately NOT gated here.
    if req.color_key_min != 0 || req.color_key_max != 0 {
        return Err(RgaError::Unsupported); // chroma/colour-key compositing
    }
    if req.palette_mode != 0 {
        return Err(RgaError::Unsupported); // indexed / palette colour
    }
    if req.pd_mode != 0 {
        return Err(RgaError::Unsupported); // Porter-Duff alpha blend
    }
    let src = img_ref(&req.src)?;
    let dst = img_ref(&req.dst)?;
    let kind = match req.render_mode {
        RENDER_COLOR_FILL => ParsedKind::Fill,
        RENDER_BITBLT => {
            if src.format == dst.format
                && src.act_w == dst.act_w
                && src.act_h == dst.act_h
                && !src.format.is_yuv()
            {
                ParsedKind::Copy
            } else {
                ParsedKind::Blit
            }
        }
        _ => return Err(RgaError::Unsupported),
    };
    let csc = if matches!(kind, ParsedKind::Blit) {
        csc_for(src.format, dst.format, req.yuv2rgb_mode)
    } else {
        None
    };
    Ok(ParsedRgaReq {
        kind,
        src,
        dst,
        csc,
        fill_color: req.fg_color,
    })
}

// ---------------------------------------------------------------------------
// RgaBufferRef / ParsedRgaReq → RgaOperation
// ---------------------------------------------------------------------------

impl RgaBufferRef {
    fn image_desc(&self, phys: u64, uv_phys: Option<u64>) -> ImageDesc {
        let stride_bytes = self.vir_w * self.format.bytes_per_pixel();
        // Semiplanar YUV (NV12/NV21/NV16) usually arrives as ONE dma-buf: the
        // `uv_addr` in the rga_req is left 0 (or equal to the luma handle), and
        // the chroma plane immediately follows luma. Derive its base the way the
        // hardware expects (`yrgb + luma_extent`) so a single-fd semiplanar source
        // gets a valid chroma base; otherwise `ImageDesc::validate` rejects it for
        // a missing UV base. A genuinely separate chroma plane (distinct base) is
        // honoured as-is.
        let uv_phys_addr = if self.format.is_semiplanar() {
            match uv_phys {
                Some(uv) if uv != phys => Some(uv),
                _ => Some(phys + stride_bytes as u64 * self.vir_h as u64),
            }
        } else {
            uv_phys
        };
        ImageDesc {
            width: self.vir_w,
            height: self.vir_h,
            stride_bytes,
            format: self.format,
            phys_addr: phys,
            uv_phys_addr,
        }
    }

    fn rect(&self) -> Rect {
        Rect {
            x: self.x_offset,
            y: self.y_offset,
            width: self.act_w,
            height: self.act_h,
        }
    }
}

impl ParsedRgaReq {
    /// Build the Phase D op from resolved physical addresses.
    /// `src_phys`/`src_uv` are ignored for `Fill`.
    pub fn into_operation(
        &self,
        src_phys: u64,
        src_uv: Option<u64>,
        dst_phys: u64,
        dst_uv: Option<u64>,
    ) -> Result<RgaOperation> {
        let dst_desc = self.dst.image_desc(dst_phys, dst_uv);
        match self.kind {
            ParsedKind::Fill => Ok(RgaOperation::Fill {
                dst: dst_desc,
                color: self.fill_color,
            }),
            ParsedKind::Copy => {
                let src_desc = self.src.image_desc(src_phys, src_uv);
                Ok(RgaOperation::Copy {
                    src: src_desc,
                    dst: dst_desc,
                })
            }
            ParsedKind::Blit => {
                let src_desc = self.src.image_desc(src_phys, src_uv);
                let op = Blit::new(
                    src_desc,
                    dst_desc,
                    self.src.rect(),
                    self.dst.rect(),
                    self.csc,
                );
                op.validate()?;
                Ok(RgaOperation::Blit(op))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// RK_FORMAT → PixelFormat mapper
// ---------------------------------------------------------------------------

/// Map a `rga_img_info_t.format` value (kernel `RGA_FORMAT_*` enum, NOT shifted) to
/// a core PixelFormat.
///
/// CONFIRM ON BOARD: whether librga passes shifted RK_FORMAT or un-shifted RGA_FORMAT
/// in the kernel rga_req. The current implementation handles both.
pub fn rk_format_to_pixel(format_field: u32) -> Result<PixelFormat> {
    // The kernel RGA_FORMAT values are 0x0..0x3f (un-shifted).
    // librga RK_FORMAT values are shifted left by 8 (0x000..0x3f00).
    // Normalise: if the high byte is set, it's a shifted librga value.
    let code = if format_field > 0xff {
        (format_field >> 8) & 0xff
    } else {
        format_field & 0xff
    };
    match code {
        0x0 => Ok(PixelFormat::Rgba8888),
        0x1 => Ok(PixelFormat::Rgbx8888),
        0x2 => Ok(PixelFormat::Rgb888),
        0x3 => Ok(PixelFormat::Bgra8888),
        0x4 => Ok(PixelFormat::Rgb565),
        0x7 => Ok(PixelFormat::Bgr888),
        // Packed YUV 4:2:2 — format-FIELD codes (kernel enum rga_surf_format), NOT hw registers.
        0x1c => Ok(PixelFormat::Yuyv422), // RGA_FORMAT_YUYV_422
        0x1e => Ok(PixelFormat::Uyvy422), // RGA_FORMAT_UYVY_422
        0x8 => Ok(PixelFormat::Nv16),     // YCbCr_422_SP
        0xa => Ok(PixelFormat::Nv12),     // YCbCr_420_SP
        0xe => Ok(PixelFormat::Nv21),     // YCrCb_420_SP
        _ => Err(RgaError::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation::{CscStandard, Rect, RgaOperation};

    #[test]
    fn rga_req_is_504_bytes() {
        assert_eq!(core::mem::size_of::<RgaReq>(), 504);
    }

    #[test]
    fn key_field_offsets() {
        // Confirmed via C probe against the real kernel struct
        assert_eq!(core::mem::offset_of!(RgaReq, render_mode), 0);
        assert_eq!(core::mem::offset_of!(RgaReq, src), 8);
        assert_eq!(core::mem::offset_of!(RgaReq, dst), 64);
        assert_eq!(core::mem::offset_of!(RgaReq, pat), 120);
        assert_eq!(core::mem::offset_of!(RgaReq, fg_color), 220);
        assert_eq!(core::mem::offset_of!(RgaReq, bg_color), 224);
        assert_eq!(core::mem::offset_of!(RgaReq, gr_color), 228);
        assert_eq!(core::mem::offset_of!(RgaReq, color_fill_mode), 277);
        assert_eq!(core::mem::offset_of!(RgaReq, alpha_rop_flag), 208);
        assert_eq!(core::mem::offset_of!(RgaReq, scale_mode), 210);
        assert_eq!(core::mem::offset_of!(RgaReq, yuv2rgb_mode), 274);
        assert_eq!(core::mem::offset_of!(RgaReq, rotate_mode), 276);
        // Tail offsets, verified against the librga userspace header (csc_coe_t is 12 bytes
        // and full_csc_t is 40, so everything after full_csc sits 8 bytes later than a naive
        // 32-byte full_csc would place it). handle_flag@360 is the field the kernel reads to
        // decide whether src/dst addresses are import handles or raw fds; a wrong offset here
        // silently flips that decision and breaks every handle-based blit.
        assert_eq!(core::mem::offset_of!(RgaReq, full_csc), 308);
        assert_eq!(core::mem::offset_of!(RgaReq, in_fence_fd), 348);
        assert_eq!(core::mem::offset_of!(RgaReq, core), 352);
        assert_eq!(core::mem::offset_of!(RgaReq, out_fence_fd), 356);
        assert_eq!(core::mem::offset_of!(RgaReq, handle_flag), 360);
    }

    #[test]
    fn format_mapping() {
        // Un-shifted kernel RGA_FORMAT values
        assert_eq!(rk_format_to_pixel(0x2), Ok(PixelFormat::Rgb888));
        assert_eq!(rk_format_to_pixel(0xa), Ok(PixelFormat::Nv12));
        // Shifted librga RK_FORMAT values
        assert_eq!(rk_format_to_pixel(0x2 << 8), Ok(PixelFormat::Rgb888));
        assert_eq!(rk_format_to_pixel(0xa << 8), Ok(PixelFormat::Nv12));
        assert_eq!(rk_format_to_pixel(0x7 << 8), Ok(PixelFormat::Bgr888));
        assert_eq!(rk_format_to_pixel(0x99 << 8), Err(RgaError::Unsupported));
    }

    // -----------------------------------------------------------------------
    // E2 tests
    // -----------------------------------------------------------------------

    /// Helper: build an RgaImgInfo with the given RGA_FORMAT code, dimensions and base address.
    fn img(fmt_code: u32, w: u16, h: u16, vir: u16, addr: u64) -> RgaImgInfo {
        RgaImgInfo {
            yrgb_addr: addr,
            format: fmt_code, // un-shifted RGA_FORMAT
            act_w: w,
            act_h: h,
            vir_w: vir,
            vir_h: h,
            ..Default::default()
        }
    }

    #[test]
    fn parse_resize_nv12_to_rgb888_is_blit_with_csc() {
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            src: img(0xa, 1920, 1080, 1920, 0x1000),
            dst: img(0x2, 640, 640, 640, 0x2000),
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        assert_eq!(p.kind, ParsedKind::Blit);
        assert_eq!(p.csc, Some(CscStandard::Bt601Limited));
    }

    #[test]
    fn parse_color_fill_is_fill() {
        let req = RgaReq {
            render_mode: RENDER_COLOR_FILL,
            dst: img(0x2, 640, 640, 640, 0x2000),
            fg_color: 0x727272,
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        assert_eq!(p.kind, ParsedKind::Fill);
        assert_eq!(p.fill_color, 0x727272);
    }

    #[test]
    fn parse_same_rgb_is_copy() {
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            src: img(0x2, 64, 64, 64, 0x1000),
            dst: img(0x2, 64, 64, 64, 0x2000),
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        assert_eq!(p.kind, ParsedKind::Copy);
        assert_eq!(p.csc, None);
    }

    #[test]
    fn parse_rejects_rotation() {
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            // Modern librga uses bit 0 for the identity transform. Values
            // above it describe an actual rotation and remain unsupported.
            rotate_mode: 2,
            src: img(0x2, 64, 64, 64, 0x1000),
            dst: img(0x2, 64, 64, 64, 0x2000),
            ..Default::default()
        };
        assert!(matches!(parse(&req), Err(RgaError::Unsupported)));
    }

    #[test]
    fn parse_rejects_blend() {
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            alpha_rop_flag: 1,
            src: img(0x2, 64, 64, 64, 0x1000),
            dst: img(0x2, 64, 64, 64, 0x2000),
            ..Default::default()
        };
        assert!(matches!(parse(&req), Err(RgaError::Unsupported)));
    }

    #[test]
    fn parse_rejects_unhonourable_features() {
        // Each correctness-changing feature must be rejected, not silently ignored.
        let base = || RgaReq {
            render_mode: RENDER_BITBLT,
            src: img(0x2, 64, 64, 64, 0x1000),
            dst: img(0x2, 64, 64, 64, 0x2000),
            ..Default::default()
        };
        assert!(matches!(
            parse(&RgaReq {
                color_key_min: 1,
                ..base()
            }),
            Err(RgaError::Unsupported)
        ));
        assert!(matches!(
            parse(&RgaReq {
                color_key_max: 1,
                ..base()
            }),
            Err(RgaError::Unsupported)
        ));
        assert!(matches!(
            parse(&RgaReq {
                palette_mode: 1,
                ..base()
            }),
            Err(RgaError::Unsupported)
        ));
        assert!(matches!(
            parse(&RgaReq {
                pd_mode: 1,
                ..base()
            }),
            Err(RgaError::Unsupported)
        ));
        // A scaling-filter hint is NOT a correctness change: a plain copy still parses.
        assert!(
            parse(&RgaReq {
                scale_mode: 1,
                ..base()
            })
            .is_ok()
        );
    }

    #[test]
    fn into_operation_blit_geometry() {
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            src: img(0xa, 1920, 1080, 1920, 0x0100_0000),
            dst: img(0x2, 640, 640, 640, 0x0300_0000),
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        assert_eq!(p.kind, ParsedKind::Blit);

        let src_phys: u64 = 0x0100_0000;
        let src_uv: Option<u64> = Some(0x0200_0000);
        let dst_phys: u64 = 0x0300_0000;

        let op = p
            .into_operation(src_phys, src_uv, dst_phys, None)
            .expect("into_operation failed");
        match op {
            RgaOperation::Blit(b) => {
                assert_eq!(b.src.phys_addr, src_phys);
                assert_eq!(b.src.uv_phys_addr, src_uv);
                assert_eq!(b.src.stride_bytes, 1920);
                assert_eq!(
                    b.dst_rect,
                    Rect {
                        x: 0,
                        y: 0,
                        width: 640,
                        height: 640
                    }
                );
                b.validate().expect("Blit::validate failed");
            }
            _ => panic!("expected Blit, got {:?}", op),
        }
    }

    #[test]
    fn into_operation_fill_uses_fg_color() {
        let req = RgaReq {
            render_mode: RENDER_COLOR_FILL,
            dst: img(0x2, 640, 640, 640, 0x0100_0000),
            fg_color: 0x727272,
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        let op = p
            .into_operation(0, None, 0x0100_0000, None)
            .expect("into_operation failed");
        match op {
            RgaOperation::Fill { color, .. } => assert_eq!(color, 0x727272),
            _ => panic!("expected Fill"),
        }
    }

    #[test]
    fn into_operation_nv12_sets_uv() {
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            src: img(0xa, 640, 480, 640, 0x0100_0000),
            dst: img(0x2, 640, 480, 640, 0x0300_0000),
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        assert_eq!(p.kind, ParsedKind::Blit);

        let src_phys: u64 = 0x0100_0000;
        let uv: u64 = 0x0200_0000;
        let dst_phys: u64 = 0x0300_0000;

        let op = p
            .into_operation(src_phys, Some(uv), dst_phys, None)
            .expect("into_operation failed");
        match op {
            RgaOperation::Blit(b) => {
                assert_eq!(b.src.uv_phys_addr, Some(uv));
            }
            _ => panic!("expected Blit"),
        }
    }

    #[test]
    fn into_operation_nv12_single_fd_derives_uv() {
        // Single-fd NV12 (the common librga handle-mode case): the rga_req carries
        // no separate chroma base (uv == None). image_desc must derive it as
        // `yrgb + stride*height` so validate() accepts the semiplanar source.
        let req = RgaReq {
            render_mode: RENDER_BITBLT,
            src: img(0xa, 640, 480, 640, 0x0100_0000),
            dst: img(0x2, 640, 480, 640, 0x0300_0000),
            ..Default::default()
        };
        let p = parse(&req).expect("parse failed");
        let src_phys: u64 = 0x0100_0000;
        let op = p
            .into_operation(src_phys, None, 0x0300_0000, None)
            .expect("into_operation failed");
        match op {
            RgaOperation::Blit(b) => {
                // stride 640 * 480 rows = luma extent immediately preceding chroma.
                assert_eq!(b.src.uv_phys_addr, Some(src_phys + 640 * 480));
            }
            _ => panic!("expected Blit"),
        }
    }
}

#[test]
fn sub_struct_sizes() {
    // Cross-check against C probe on LP64 (2026-06-24)
    assert_eq!(core::mem::size_of::<RgaImgInfo>(), 56);
    assert_eq!(core::mem::size_of::<RectT>(), 8);
    assert_eq!(core::mem::size_of::<ColorFill>(), 16);
    assert_eq!(core::mem::size_of::<LineDraw>(), 20);
    assert_eq!(core::mem::size_of::<Fading>(), 4);
    assert_eq!(core::mem::size_of::<MmuInfo>(), 24);
    assert_eq!(core::mem::size_of::<FullCsc>(), 40);
    assert_eq!(core::mem::size_of::<CscClip>(), 8);
    assert_eq!(core::mem::size_of::<MosaicInfo>(), 2);
    assert_eq!(core::mem::size_of::<OsdInfo>(), 56);
    assert_eq!(core::mem::size_of::<PreIntrInfo>(), 16);
    assert_eq!(core::mem::size_of::<RgaFeature>(), 4);
}
