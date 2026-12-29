//! Overlay 帧缓冲结构。

use bitflags::bitflags;

/// 帧缓冲像素格式。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FbufFormat {
    /// Framebuffer width, in pixels.
    pub width: u32,
    /// Framebuffer height, in lines.
    pub height: u32,
    /// FourCC pixel-format code.
    pub pixelformat: u32,
    /// Raw `V4L2_FIELD_*` field-layout value.
    pub field: u32,
    /// Row stride in bytes.
    pub bytesperline: u32,
    /// Total image size, in bytes.
    pub sizeimage: u32,
    /// Raw `V4L2_COLORSPACE_*` color-space value.
    pub colorspace: u32,
    /// Driver-private framebuffer data.
    pub priv_: u32,
}

/// 帧缓冲。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Framebuffer {
    /// Overlay capabilities supported by the video device.
    pub capability: FbufCap, // [out] 帧缓冲能力（只读）
    /// Current overlay rendering flags.
    pub flags: FbufFlags, // [inout] 帧缓冲标志
    /// Physical base address of the framebuffer memory.
    pub base: usize, // [in] 帧缓冲物理地址
    /// Pixel format and geometry of the framebuffer.
    pub fmt: FbufFormat, // [inout] 帧缓冲像素格式
}

// ── 帧缓冲能力标志 ─────────────────────────────────────────────

bitflags! {
    /// Overlay framebuffer capabilities supported by the video device.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FbufCap: u32 {
        /// Device supports an externally allocated overlay buffer.
        const EXTERN_OVERLAY   = 0x0001;
        /// Device supports chroma-key transparency.
        const CHROMAKEY        = 0x0002;
        /// Device supports bitmap-based clipping.
        const BITMAP_CLIPPING  = 0x0004;
        /// Device supports list-based clipping rectangles.
        const LIST_CLIPPING    = 0x0008;
        /// Device supports per-pixel alpha blending.
        const LOCAL_ALPHA      = 0x0010;
        /// Device supports one alpha value for the whole overlay.
        const GLOBAL_ALPHA     = 0x0020;
        /// Device supports inverted per-pixel alpha blending.
        const LOCAL_INV_ALPHA  = 0x0040;
        /// Device supports chroma-key transparency in the video source.
        const SRC_CHROMAKEY    = 0x0080;
    }
}

// ── 帧缓冲标志 ─────────────────────────────────────────────────

bitflags! {
    /// Rendering modes enabled for an overlay framebuffer.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FbufFlags: u32 {
        /// Framebuffer is displayed as the primary video plane.
        const PRIMARY         = 0x0001;
        /// Framebuffer is composited as an overlay plane.
        const OVERLAY         = 0x0002;
        /// Chroma-key transparency is enabled.
        const CHROMAKEY       = 0x0004;
        /// Per-pixel alpha blending is enabled.
        const LOCAL_ALPHA     = 0x0008;
        /// Global alpha blending is enabled.
        const GLOBAL_ALPHA    = 0x0010;
        /// Inverted per-pixel alpha blending is enabled.
        const LOCAL_INV_ALPHA = 0x0020;
        /// Chroma-keying is applied to the video source.
        const SRC_CHROMAKEY   = 0x0040;
    }
}
