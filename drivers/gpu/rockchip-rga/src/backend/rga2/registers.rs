//! Minimal RGA register offsets used by the bring-up path.

/// Number of 32-bit words in an RGA2 mode command block.
pub const CMD_BUFFER_WORDS: usize = 0x20;

/// MMIO byte offset of `SYS_CTRL`, controlling reset and command-list run mode.
pub const SYS_CTRL: usize = 0x0000;
/// MMIO byte offset of `CMD_CTRL`; bit 0 starts command-list execution.
pub const CMD_CTRL: usize = 0x0004;
/// MMIO byte offset of `CMD_BASE`, the command-buffer physical byte address.
pub const CMD_BASE: usize = 0x0008;
/// MMIO byte offset of `INT`; status bits 3:0, W1C clears 7:4, enables 10:8.
pub const INT: usize = 0x0010;
/// MMIO byte offset of `STATUS`; bit 0 reports whether the engine is working.
pub const STATUS: usize = 0x000c;
/// MMIO byte offset of `VERSION_INFO`, containing major and minor version fields.
pub const VERSION_INFO: usize = 0x0028;

/// MMIO byte offset of the first word in the RGA2 mode command block.
pub const MODE_BASE: usize = 0x0100;
/// MMIO byte offset of the last word in the RGA2 mode command block.
pub const MODE_MAX: usize = 0x017c;

/// MMIO byte offset of `MODE_CTRL`: render mode bits 2:0 and bitblt mode bit 3.
pub const MODE_CTRL: usize = 0x0100;
/// MMIO byte offset of `SRC_INFO`: format, swaps, CSC, scale mode, and filter.
pub const SRC_INFO: usize = 0x0104;
/// MMIO byte offset of the source luma or RGB plane physical base.
pub const SRC_Y_RGB_BASE_ADDR: usize = 0x0108;
/// MMIO byte offset of the source chroma Cb plane physical base.
pub const SRC_CB_BASE_ADDR: usize = 0x010c;
/// MMIO byte offset of the source chroma Cr plane physical base.
pub const SRC_CR_BASE_ADDR: usize = 0x0110;
/// MMIO byte offset of `SRC_VIR_INFO`, which stores source stride in 32-bit words.
pub const SRC_VIR_INFO: usize = 0x0118;
/// MMIO byte offset of `SRC_ACT_INFO`, which stores width-1 and height-1 fields.
pub const SRC_ACT_INFO: usize = 0x011c;
/// MMIO byte offset of the horizontal 16.16 fixed-point scale factor.
pub const SRC_X_FACTOR: usize = 0x0120;
/// MMIO byte offset of the vertical 16.16 fixed-point scale factor.
pub const SRC_Y_FACTOR: usize = 0x0124;
/// MMIO byte offset of the source background color.
pub const SRC_BG_COLOR: usize = 0x0128;
/// MMIO byte offset of the source foreground color, used for solid fills.
pub const SRC_FG_COLOR: usize = 0x012c;
/// MMIO byte offset of `DST_INFO`: destination/foreground formats, swaps, and CSC.
pub const DST_INFO: usize = 0x0138;
/// MMIO byte offset of the destination luma or RGB plane physical base.
pub const DST_Y_RGB_BASE_ADDR: usize = 0x013c;
/// MMIO byte offset of the destination chroma Cb plane physical base.
pub const DST_CB_BASE_ADDR: usize = 0x0140;
/// MMIO byte offset of the destination chroma Cr plane physical base.
pub const DST_CR_BASE_ADDR: usize = 0x0144;
/// MMIO byte offset of `DST_VIR_INFO`, which stores destination stride in 32-bit words.
pub const DST_VIR_INFO: usize = 0x0148;
/// MMIO byte offset of `DST_ACT_INFO`, which stores 12-bit width-1 and height-1 fields.
pub const DST_ACT_INFO: usize = 0x014c;
/// MMIO byte offset of the first alpha-blending and ROP control register.
pub const ALPHA_CTRL0: usize = 0x0150;
/// MMIO byte offset of the second alpha-blending and ROP control register.
pub const ALPHA_CTRL1: usize = 0x0154;
// FADING_CTRL (cmd 0x58, word 22) and PAT_CON (cmd 0x5c, word 23): the pattern/fading registers
// the vendor `RGA2_set_pat_info` writes UNCONDITIONALLY for every render mode, including color fill
// (rga2_reg_info.c:1009-1030, called before the render-mode switch). Verbatim offsets from
// rga2_reg_info.h:307-308. A solid fill leaves them logically inert, but the vendor still programs
// them from a zeroed `pat` descriptor; our command block's omission of these two words is the SOLE
// deviation from the proven-working reference color-fill block (see encode_fill).
/// MMIO byte offset of `FADING_CTRL`, which controls pattern fading behavior.
pub const FADING_CTRL: usize = 0x0158;
/// MMIO byte offset of `PAT_CON`, which encodes pattern size and offsets.
pub const PAT_CON: usize = 0x015c;
/// MMIO byte offset of `MMU_CTRL1`; zero disables the local RGA2 MMU.
pub const MMU_CTRL1: usize = 0x016c;
/// MMIO byte offset of the source page-table base when the local MMU is enabled.
pub const MMU_SRC_BASE: usize = 0x0170;
/// MMIO byte offset of the source1 page-table base when the local MMU is enabled.
pub const MMU_SRC1_BASE: usize = 0x0174;
/// MMIO byte offset of the destination page-table base when the local MMU is enabled.
pub const MMU_DST_BASE: usize = 0x0178;

/// Render-mode value selecting the bitblt path for copy and general blit operations.
pub const MODE_RENDER_BITBLT: u32 = 0;
/// Render-mode value selecting solid rectangle fill.
pub const MODE_RENDER_RECTANGLE_FILL: u32 = 2;
/// Bitblt-direction value selecting source-to-destination rendering.
pub const MODE_BITBLT_SRC_TO_DST: u32 = 0;

/// Legacy color-fill format value for ABGR8888 (`0`).
pub const COLOR_FMT_ABGR8888: u32 = 0;
/// Color-fill selector disabling channel swaps (`0`).
pub const COLOR_NONE_SWAP: u32 = 0;

/// `MMU_CTRL1` bit enabling the local MMU for the source plane.
pub const MMU_SRC_ENABLE: u32 = 1 << 0; // sw_src_mmu_en
/// `MMU_CTRL1` bit enabling the local MMU for the source1/foreground plane.
pub const MMU_SRC1_ENABLE: u32 = 1 << 4; // sw_src1_mmu_en
/// `MMU_CTRL1` bit enabling the local MMU for the destination plane.
pub const MMU_DST_ENABLE: u32 = 1 << 8; // sw_dst_mmu_en

// SRC_INFO/DST_INFO format codes (bits[3:0]). Board-validated 2026-06-24 — run 12
// copy+resize produce correct pixels on RGA2 (OrangePi-5-Plus).
/// `SRC_INFO`/`DST_INFO` format code for packed RGBA8888.
pub const FMT_RGBA8888: u32 = 0x0;
/// `SRC_INFO`/`DST_INFO` format code for packed RGBX8888.
pub const FMT_RGBX8888: u32 = 0x1;
/// `SRC_INFO`/`DST_INFO` format code for packed RGB888.
pub const FMT_RGB888: u32 = 0x2;
/// `SRC_INFO`/`DST_INFO` format code for packed RGB565.
pub const FMT_RGB565: u32 = 0x4;
/// Two-plane 4:2:0 YCbCr format code (`NV12`, interleaved Cb/Cr).
pub const FMT_YCBCR_420_SP: u32 = 0xa; // NV12
/// Two-plane 4:2:0 YCrCb format code (`NV21`, interleaved Cr/Cb).
pub const FMT_YCRCB_420_SP: u32 = 0xe; // NV21
/// Two-plane 4:2:2 YCbCr format code (`NV16`).
pub const FMT_YCBCR_422_SP: u32 = 0x8; // NV16
/// Packed YUV 4:2:2 — single plane, interleaved. Format code 0x7 per kernel
/// rga2_reg_info.c:266-269. The byte-order variants (YUYV/UYVY/VYUY/YVYU) are
/// distinguished by cbcr_swap / rb_swap flags in SRC_INFO, set in `hw_format`.
pub const FMT_YUV422_PACKED: u32 = 0x7;
// SRC_INFO modifier bits. R/B+alpha swaps validated (copy+resize correct pixels, run 12).
// YUYV swap (rb_swp=1, cbcr_swp via INFO_UVSWAP) NOT YET board-tested.
/// `INFO_*` bit swapping the R and B channel order.
pub const INFO_RBSWAP: u32 = 1 << 4;
/// `INFO_*` bit swapping the alpha channel position.
pub const INFO_ALPHA_SWAP: u32 = 1 << 5;
/// `INFO_*` bit swapping Cb and Cr order (`cbcr_swp`).
pub const INFO_UVSWAP: u32 = 1 << 6; // aka cbcr_swp — swap Cb/Cr order
// DST_INFO SRC1 (foreground constant / second-source) format field. A color FILL feeds fg_color
// through the SRC1 path; the vendor sets its format/swap from `msg->src1.format` into DST_INFO, NOT
// into SRC_INFO (rga2_reg_info.c RGA2_set_reg_dst_info, lines 446-448; color_fill dispatch at 1084
// calls dst_info but never src_info). Masks (rga2_reg_info.h:137-152):
//   SW_SRC1_FMT       0x7<<7   SW_SRC1_RB_SWP 0x1<<10   SW_SRC1_ALPHA_SWP 0x1<<11
/// Bit position of the 3-bit SRC1/foreground format code in `DST_INFO`.
pub const DST_INFO_SRC1_FMT_SHIFT: u32 = 7;
/// Unshifted 3-bit mask for the SRC1/foreground format code.
pub const DST_INFO_SRC1_FMT_MASK: u32 = 0x7;
/// `DST_INFO` bit swapping R and B in the SRC1/foreground color.
pub const DST_INFO_SRC1_RB_SWAP: u32 = 1 << 10;
/// `DST_INFO` bit swapping alpha in the SRC1/foreground color.
pub const DST_INFO_SRC1_ALPHA_SWAP: u32 = 1 << 11;
// SRC_INFO csc_mode (bits[9:8]) — YUV→RGB. CONFIRM ON BOARD value↔standard map.
/// Bit position of the 2-bit YUV-to-RGB CSC mode in `SRC_INFO`.
pub const SRC_INFO_CSC_SHIFT: u32 = 8;
/// CSC mode value for BT.601 limited-range conversion.
pub const CSC_BT601_LIMITED: u32 = 1;
/// CSC mode value for BT.601 full-range conversion.
pub const CSC_BT601_FULL: u32 = 2;
/// CSC mode value for BT.709 limited-range conversion.
pub const CSC_BT709_LIMITED: u32 = 3;
// DST_INFO dst_csc (bits[17:16]) — RGB→YUV. CONFIRM ON BOARD.
/// Bit position of the 2-bit RGB-to-YUV CSC mode in `DST_INFO`.
pub const DST_INFO_CSC_SHIFT: u32 = 16;
// SRC_INFO scale mode: HSCL=bits[15:14], VSCL=bits[17:16]; 00=none,01=down,10=up
// (vendor rga2_reg_info.h m_RGA2_SRC_INFO_SW_SW_SRC_HSCL_MODE=0x3<<14, VSCL=0x3<<16; mode value
// from RGA2_reg_get_param x_flag/y_flag: 1=down, 2=up). The shifts were previously transposed
// (HSCL=16, VSCL=14); harmless for a symmetric square resize but wrong for any axis-asymmetric scale.
/// Bit position of the 2-bit horizontal scale mode in `SRC_INFO`.
pub const SRC_INFO_HSCL_SHIFT: u32 = 14;
/// Bit position of the 2-bit vertical scale mode in `SRC_INFO`.
pub const SRC_INFO_VSCL_SHIFT: u32 = 16;
/// Scale-mode value disabling scaling on an axis.
pub const SCL_NONE: u32 = 0;
/// Scale-mode value selecting downscaling on an axis.
pub const SCL_DOWN: u32 = 1;
/// Scale-mode value selecting upscaling on an axis.
pub const SCL_UP: u32 = 2;
// SRC_INFO scaler filter (SCL_FILTER bits[25:24] = scale_bicu_mode). Vendor bring-up uses bicubic
// (=2) for any scaling op (rga2_drv.c req.scale_bicu_mode=2); 0 = bypass.
/// Bit position of the 2-bit scaler filter field in `SRC_INFO`.
pub const SRC_INFO_SCL_FILTER_SHIFT: u32 = 24;
/// Scaler-filter value selecting bicubic filtering.
pub const SCL_FILTER_BICUBIC: u32 = 2;
// Width alignment required for the RGA path. CONFIRM ON BOARD (bench gates on %16).
// Not enforced in validate() yet — the 4-vs-16 requirement is board-confirmed first (the bench's %16 is conservative).
/// Recommended RGA2 width alignment in pixels; validation does not enforce it yet.
pub const WIDTH_ALIGN: u32 = 16;
