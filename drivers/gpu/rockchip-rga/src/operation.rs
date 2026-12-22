//! Typed, validated RGA operations (PR-1 scope: Copy and Fill on a single contiguous plane).
use crate::error::{Result, RgaError};

/// Minimum accepted image width or height in pixels.
pub const MIN_DIMENSION: u32 = 2;
/// Maximum accepted image plane width or height in pixels.
pub const MAX_DIMENSION: u32 = 8192;
/// RGA2 destination max (smaller than src's 8192 — the DST_ACT_INFO field is 12-bit). CONFIRM ON BOARD.
pub const DST_MAX_DIMENSION: u32 = 4096;

/// Pixel layout of one RGA image plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Packed 32-bit RGBA in byte order R, G, B, A.
    Rgba8888,
    /// Packed 32-bit RGBX in byte order R, G, B, unused.
    Rgbx8888,
    /// Packed 32-bit BGRA in byte order B, G, R, A.
    Bgra8888,
    /// Packed 32-bit ABGR in byte order A, B, G, R.
    Abgr8888,
    /// Packed 24-bit RGB in byte order R, G, B.
    Rgb888,
    /// Packed 24-bit BGR in byte order B, G, R.
    Bgr888,
    /// Packed 16-bit RGB565 with 5:6:5 channel bits.
    Rgb565,
    /// Semiplanar 4:2:0 YCbCr with an interleaved Cb/Cr chroma plane.
    Nv12,
    /// Semiplanar 4:2:0 YCrCb with an interleaved Cr/Cb chroma plane.
    Nv21,
    /// Semiplanar 4:2:2 YCbCr with a full-height interleaved Cb/Cr plane.
    Nv16,
    /// Packed YUV 4:2:2, byte order Y0:Cb0:Y1:Cr0. Single-plane, interleaved.
    /// RGA2 hw format 0x7, cbcr_swp=0, rb_swp=1 (kernel rga2_reg_info.c:268).
    Yuyv422,
    /// Packed YUV 4:2:2, byte order Cb0:Y0:Cr0:Y1.
    Uyvy422,
}

impl PixelFormat {
    /// Bytes per pixel of the luma/packed plane (row-stride + base-offset math).
    /// Semiplanar YUV reports its Y-plane bpp (1).
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgba8888 | Self::Rgbx8888 | Self::Bgra8888 | Self::Abgr8888 => 4,
            Self::Rgb888 | Self::Bgr888 => 3,
            Self::Rgb565 | Self::Yuyv422 | Self::Uyvy422 => 2,
            Self::Nv12 | Self::Nv21 | Self::Nv16 => 1,
        }
    }

    /// Returns `true` for semiplanar or packed YUV formats.
    pub const fn is_yuv(self) -> bool {
        matches!(
            self,
            Self::Nv12 | Self::Nv21 | Self::Nv16 | Self::Yuyv422 | Self::Uyvy422
        )
    }

    /// Semiplanar YUV (separate interleaved CbCr plane) — requires a UV plane base.
    pub const fn is_semiplanar(self) -> bool {
        matches!(self, Self::Nv12 | Self::Nv21 | Self::Nv16)
    }

    /// Packed YUV (single-plane, interleaved) — no separate UV plane.
    pub const fn is_packed_yuv(self) -> bool {
        matches!(self, Self::Yuyv422 | Self::Uyvy422)
    }

    /// Vertical chroma subsampling factor for semiplanar YUV: 2 for 4:2:0 (NV12/NV21),
    /// 1 for 4:2:2 (NV16). The chroma plane addresses luma row `y` at row `y / factor`, so a
    /// cropped/placed rect's CbCr row offset must divide `y` by this. Returns 1 for formats
    /// without vertical chroma subsampling (the safe identity for non-semiplanar callers).
    pub const fn chroma_v_subsampling(self) -> u32 {
        match self {
            Self::Nv12 | Self::Nv21 => 2,
            _ => 1,
        }
    }
}

/// A windowed region within a surface (mirrors librga `im_rect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Horizontal pixel offset of the rectangle's left edge within the surface.
    pub x: u32,
    /// Vertical pixel offset of the rectangle's top edge within the surface.
    pub y: u32,
    /// Rectangle width in pixels; must be non-zero.
    pub width: u32,
    /// Rectangle height in pixels; must be non-zero.
    pub height: u32,
}

/// YUV↔RGB colour-space standard. Maps to RGA2 SRC_INFO.csc_mode 1/2/3.
/// CONFIRM ON BOARD: the csc_mode value↔standard map (vendor/TRM ambiguous).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CscStandard {
    /// BT.601 limited-range (MPEG) YUV conversion.
    Bt601Limited,
    /// BT.601 full-range (JPEG) YUV conversion.
    Bt601Full,
    /// BT.709 limited-range YUV conversion.
    Bt709Limited,
}

/// One contiguous image plane backed by a DMA buffer (physical base supplied at submit time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDesc {
    /// Visible width of the plane in pixels.
    pub width: u32,
    /// Visible height of the plane in pixels.
    pub height: u32,
    /// Row pitch in bytes; at least `width * bytes_per_pixel` and 4-byte aligned.
    pub stride_bytes: u32,
    /// Pixel layout used to interpret the plane bytes.
    pub format: PixelFormat,
    /// Device (bus) physical address of the plane. 32-bit reachable (DMA mask = u32::MAX in PR-1).
    pub phys_addr: u64,
    /// Chroma plane base for semiplanar YUV formats (NV12/NV21/NV16). Must be `None` for packed formats.
    pub uv_phys_addr: Option<u64>,
}

/// Byte extents an image addresses from each plane's base, derived from stride and height.
/// Used to bound-check every plane against its imported buffer before an MMU-off submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneExtents {
    /// Bytes addressed from the luma/RGB plane base ([`ImageDesc::phys_addr`]).
    pub y: u64,
    /// Bytes addressed from the chroma plane base ([`ImageDesc::uv_phys_addr`]); semiplanar only.
    pub uv: Option<u64>,
}

impl ImageDesc {
    /// Packed single-plane (RGB/RGBA) surface.
    pub fn rgb(
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: PixelFormat,
        phys_addr: u64,
    ) -> Self {
        Self {
            width,
            height,
            stride_bytes,
            format,
            phys_addr,
            uv_phys_addr: None,
        }
    }

    /// Contiguous NV12 surface: CbCr plane immediately follows the Y plane.
    pub fn nv12(width: u32, height: u32, stride_bytes: u32, y_phys: u64) -> Self {
        Self {
            width,
            height,
            stride_bytes,
            format: PixelFormat::Nv12,
            phys_addr: y_phys,
            uv_phys_addr: Some(y_phys + (stride_bytes as u64) * (height as u64)),
        }
    }

    /// Validates dimensions, stride, plane layout, and 32-bit DMA reachability.
    ///
    /// The width and height must be in [`MIN_DIMENSION`]`..=[`MAX_DIMENSION`], the stride must
    /// hold one row and be a multiple of four bytes, and luma/RGB and chroma extents must end at
    /// or below `u32::MAX`. Non-semiplanar formats must not set `uv_phys_addr`; semiplanar
    /// formats require it, and 4:2:0 formats require an even height. Returns [`RgaError::Invalid`]
    /// for violations and [`RgaError::Overflow`] if checked extent arithmetic overflows.
    pub fn validate(self) -> Result<()> {
        if !(MIN_DIMENSION..=MAX_DIMENSION).contains(&self.width)
            || !(MIN_DIMENSION..=MAX_DIMENSION).contains(&self.height)
        {
            return Err(RgaError::Invalid);
        }
        let min_stride = self
            .width
            .checked_mul(self.format.bytes_per_pixel())
            .ok_or(RgaError::Overflow)?;
        if self.stride_bytes < min_stride || !self.stride_bytes.is_multiple_of(4) {
            return Err(RgaError::Invalid);
        }
        // Total byte extent must not overflow 32-bit reachable space (PR-1 contiguous + 32-bit mask).
        let extent = (self.stride_bytes as u64)
            .checked_mul(self.height as u64)
            .ok_or(RgaError::Overflow)?;
        let end = self
            .phys_addr
            .checked_add(extent)
            .ok_or(RgaError::Overflow)?;
        if end > u32::MAX as u64 {
            return Err(RgaError::Invalid);
        }

        // Packed YUV: single-plane, no UV base required.
        if self.format.is_packed_yuv() && self.uv_phys_addr.is_some() {
            return Err(RgaError::Invalid); // packed format must not carry a UV base
        }

        // Semiplanar YUV requires a chroma plane base; its extent must also fit 32-bit.
        if self.format.is_semiplanar() {
            let uv = self.uv_phys_addr.ok_or(RgaError::Invalid)?;
            // 4:2:0 chroma is half-height; height must be even so chroma rows are exact.
            if !matches!(self.format, PixelFormat::Nv16) && !self.height.is_multiple_of(2) {
                return Err(RgaError::Invalid);
            }
            let uv_rows = self.height / self.format.chroma_v_subsampling();
            let uv_extent = (self.stride_bytes as u64)
                .checked_mul(uv_rows as u64)
                .ok_or(RgaError::Overflow)?;
            let uv_end = uv.checked_add(uv_extent).ok_or(RgaError::Overflow)?;
            if uv_end > u32::MAX as u64 {
                return Err(RgaError::Invalid);
            }
        } else if self.uv_phys_addr.is_some() {
            return Err(RgaError::Invalid); // packed format must not carry a UV base
        }

        Ok(())
    }

    /// Byte extents the engine may address from each plane base — the full virtual plane
    /// (`stride_bytes * height` for luma/RGB, `stride_bytes * chroma_rows` for semiplanar
    /// chroma). The caller checks these against the imported buffer length so a plane cannot
    /// DMA past its buffer. Uses the same formulas as [`Self::validate`].
    pub fn plane_extents(&self) -> Result<PlaneExtents> {
        let y = (self.stride_bytes as u64)
            .checked_mul(self.height as u64)
            .ok_or(RgaError::Overflow)?;
        let uv = if self.format.is_semiplanar() {
            let uv_rows = self.height / self.format.chroma_v_subsampling();
            Some(
                (self.stride_bytes as u64)
                    .checked_mul(uv_rows as u64)
                    .ok_or(RgaError::Overflow)?,
            )
        } else {
            None
        };
        Ok(PlaneExtents { y, uv })
    }
}

fn rect_within(r: &Rect, w: u32, h: u32) -> Result<()> {
    if r.width == 0 || r.height == 0 {
        return Err(RgaError::Invalid);
    }
    let x_end = r.x.checked_add(r.width).ok_or(RgaError::Overflow)?;
    let y_end = r.y.checked_add(r.height).ok_or(RgaError::Overflow)?;
    if x_end > w || y_end > h {
        return Err(RgaError::Invalid);
    }
    Ok(())
}

fn check_scale(src_dim: u32, dst_dim: u32) -> Result<()> {
    if dst_dim > src_dim.saturating_mul(16) || src_dim > dst_dim.saturating_mul(16) {
        return Err(RgaError::Unsupported);
    }
    Ok(())
}

/// General single-pass blit: crop (`src_rect`) → scale → place (`dst_rect`), with optional CSC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blit {
    /// Source image whose `src_rect` window is read.
    pub src: ImageDesc,
    /// Destination image into which the scaled result is written at `dst_rect`.
    pub dst: ImageDesc,
    /// Source crop window in pixels; must lie inside `src`.
    pub src_rect: Rect,
    /// Destination placement window in pixels; must lie inside `dst`.
    pub dst_rect: Rect,
    /// `Some` only when the format pair crosses YUV↔RGB.
    pub csc: Option<CscStandard>,
}

impl Blit {
    /// Creates a blit from explicit source/destination windows and an optional CSC standard.
    ///
    /// This constructor does not validate its inputs; call [`Self::validate`] or submit the
    /// operation through [`crate::RgaCore::start`].
    pub fn new(
        src: ImageDesc,
        dst: ImageDesc,
        src_rect: Rect,
        dst_rect: Rect,
        csc: Option<CscStandard>,
    ) -> Self {
        Self {
            src,
            dst,
            src_rect,
            dst_rect,
            csc,
        }
    }

    /// Full-surface src → full-surface dst (resize if dims differ), no CSC.
    pub fn resize(src: ImageDesc, dst: ImageDesc) -> Self {
        Self::new(
            src,
            dst,
            Rect {
                x: 0,
                y: 0,
                width: src.width,
                height: src.height,
            },
            Rect {
                x: 0,
                y: 0,
                width: dst.width,
                height: dst.height,
            },
            None,
        )
    }

    /// `src_rect` window → full dst.
    pub fn crop(src: ImageDesc, src_rect: Rect, dst: ImageDesc) -> Self {
        Self::new(
            src,
            dst,
            src_rect,
            Rect {
                x: 0,
                y: 0,
                width: dst.width,
                height: dst.height,
            },
            None,
        )
    }

    /// Validates both images, rectangles, scaling bounds, and color-space compatibility.
    ///
    /// Destination dimensions may not exceed [`DST_MAX_DIMENSION`], and each scaled axis must
    /// stay within a 16x ratio. Packed YUV destinations are unsupported. A YUV/RGB format
    /// crossing requires `csc`, while RGB-to-RGB and YUV-to-YUV operations must omit it. Returns
    /// [`RgaError::Unsupported`] for disallowed format pairs or scale ratios, and
    /// [`RgaError::Invalid`] or [`RgaError::Overflow`] for invalid geometry.
    pub fn validate(&self) -> Result<()> {
        self.src.validate()?;
        self.dst.validate()?;
        if self.dst.width > DST_MAX_DIMENSION || self.dst.height > DST_MAX_DIMENSION {
            return Err(RgaError::Invalid);
        }
        rect_within(&self.src_rect, self.src.width, self.src.height)?;
        rect_within(&self.dst_rect, self.dst.width, self.dst.height)?;
        check_scale(self.src_rect.width, self.dst_rect.width)?;
        check_scale(self.src_rect.height, self.dst_rect.height)?;
        let s = self.src.format;
        let d = self.dst.format;
        // Packed YUV (YUYV/UYVY) as a blit DESTINATION uses different RGA2 hw register
        // codes than as a source (0xe/0xc vs 0x7 — rga2_reg_info.c dst-info path). Our
        // hw_format is src-only. Reject until the dst path is implemented (PR scope is
        // YUYV→RGB, not RGB→YUYV).
        if d.is_packed_yuv() {
            return Err(RgaError::Unsupported);
        }
        let crosses = s.is_yuv() != d.is_yuv();
        match (s.is_yuv(), d.is_yuv()) {
            (false, false) => {}
            (true, false) | (false, true) => {}
            (true, true) if s == d => {}
            (true, true) => return Err(RgaError::Unsupported),
        }
        if crosses && self.csc.is_none() {
            return Err(RgaError::Invalid);
        }
        if !crosses && self.csc.is_some() {
            return Err(RgaError::Invalid);
        }
        Ok(())
    }
}

/// A 2D image operation submitted to an RGA core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RgaOperation {
    /// Same-size, same-format blit.
    Copy {
        /// Source image; dimensions and format must match `dst`.
        src: ImageDesc,
        /// Destination image; dimensions and format must match `src`.
        dst: ImageDesc,
    },
    /// Solid-color rectangle fill of the whole destination. `color` is packed in dst format order.
    Fill {
        /// Destination surface filled across its full width and height.
        dst: ImageDesc,
        /// Packed color in destination channel order, written to every destination pixel.
        color: u32,
    },
    /// General blit: crop/scale/place with optional CSC (encoding implemented in Phase D Task D4).
    Blit(
        /// Crop, scale, placement, and optional color-space conversion parameters.
        Blit,
    ),
}

impl RgaOperation {
    /// Validates the operation against its shape-specific constraints.
    ///
    /// Copy requires identical dimensions and formats; fill validates only its destination; blit
    /// delegates to [`Blit::validate`]. Returns [`RgaError::Invalid`] or [`RgaError::Overflow`]
    /// for invalid geometry and [`RgaError::Unsupported`] for unsupported format conversions.
    pub fn validate(&self) -> Result<()> {
        match self {
            RgaOperation::Copy { src, dst } => {
                src.validate()?;
                dst.validate()?;
                if src.width != dst.width || src.height != dst.height {
                    return Err(RgaError::Invalid);
                }
                if src.format != dst.format {
                    return Err(RgaError::Unsupported); // CSC/format-convert is a later PR
                }
                Ok(())
            }
            RgaOperation::Fill { dst, .. } => dst.validate(),
            RgaOperation::Blit(b) => b.validate(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: u32, h: u32, fmt: PixelFormat, addr: u64) -> ImageDesc {
        ImageDesc::rgb(w, h, w * fmt.bytes_per_pixel(), fmt, addr)
    }

    #[test]
    fn copy_same_size_same_format_ok() {
        let op = RgaOperation::Copy {
            src: img(64, 48, PixelFormat::Rgba8888, 0x1000),
            dst: img(64, 48, PixelFormat::Rgba8888, 0x9000),
        };
        assert_eq!(op.validate(), Ok(()));
    }

    #[test]
    fn copy_size_mismatch_is_invalid() {
        let op = RgaOperation::Copy {
            src: img(64, 48, PixelFormat::Rgba8888, 0x1000),
            dst: img(80, 48, PixelFormat::Rgba8888, 0x9000),
        };
        assert_eq!(op.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn copy_format_mismatch_is_unsupported() {
        let op = RgaOperation::Copy {
            src: img(64, 48, PixelFormat::Rgba8888, 0x1000),
            dst: img(64, 48, PixelFormat::Bgra8888, 0x9000),
        };
        assert_eq!(op.validate(), Err(RgaError::Unsupported));
    }

    #[test]
    fn zero_dimension_is_invalid() {
        let mut d = img(64, 48, PixelFormat::Rgb888, 0x1000);
        d.width = 0;
        assert_eq!(d.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn stride_below_row_is_invalid() {
        let d = ImageDesc {
            width: 64,
            height: 48,
            stride_bytes: 128,
            format: PixelFormat::Rgba8888,
            phys_addr: 0x1000,
            uv_phys_addr: None,
        };
        assert_eq!(d.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn extent_beyond_32bit_is_invalid() {
        let d = ImageDesc {
            width: 64,
            height: 48,
            stride_bytes: 256,
            format: PixelFormat::Rgba8888,
            phys_addr: 0xFFFF_FF00,
            uv_phys_addr: None,
        };
        assert_eq!(d.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn plane_extents_match_geometry() {
        // Packed RGBA: one plane, extent = stride * height, no chroma.
        let rgba = ImageDesc::rgb(64, 64, 64 * 4, PixelFormat::Rgba8888, 0x1000);
        let e = rgba.plane_extents().unwrap();
        assert_eq!((e.y, e.uv), (64 * 4 * 64, None));

        // NV12: chroma is half-height (4:2:0).
        let nv12 = ImageDesc::nv12(64, 64, 64, 0x1000);
        let e = nv12.plane_extents().unwrap();
        assert_eq!((e.y, e.uv), (64 * 64, Some(64 * 32)));

        // NV16: chroma is full-height (4:2:2).
        let nv16 = ImageDesc {
            width: 64,
            height: 64,
            stride_bytes: 64,
            format: PixelFormat::Nv16,
            phys_addr: 0x1000,
            uv_phys_addr: Some(0x1000 + 64 * 64),
        };
        assert_eq!(nv16.plane_extents().unwrap().uv, Some(64 * 64));
    }

    #[test]
    fn bytes_per_pixel_and_yuv_helpers() {
        assert_eq!(PixelFormat::Rgb888.bytes_per_pixel(), 3);
        assert_eq!(PixelFormat::Rgb565.bytes_per_pixel(), 2);
        assert_eq!(PixelFormat::Nv12.bytes_per_pixel(), 1);
        assert_eq!(PixelFormat::Yuyv422.bytes_per_pixel(), 2);
        assert_eq!(PixelFormat::Uyvy422.bytes_per_pixel(), 2);
        assert!(PixelFormat::Nv12.is_semiplanar() && PixelFormat::Nv12.is_yuv());
        assert!(!PixelFormat::Nv12.is_packed_yuv());
        assert!(PixelFormat::Yuyv422.is_packed_yuv() && PixelFormat::Yuyv422.is_yuv());
        assert!(!PixelFormat::Yuyv422.is_semiplanar());
        assert!(!PixelFormat::Rgb888.is_yuv());
    }

    #[test]
    fn nv12_constructor_derives_uv_base() {
        let d = ImageDesc::nv12(64, 48, 64, 0x4000_0000);
        assert_eq!(d.uv_phys_addr, Some(0x4000_0000 + 64 * 48));
        assert_eq!(d.validate(), Ok(()));
    }

    #[test]
    fn semiplanar_without_uv_base_is_invalid() {
        let mut d = ImageDesc::nv12(64, 48, 64, 0x4000_0000);
        d.uv_phys_addr = None;
        assert_eq!(d.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn packed_with_uv_base_is_invalid() {
        let mut d = ImageDesc::rgb(64, 48, 64 * 4, PixelFormat::Rgba8888, 0x4000_0000);
        d.uv_phys_addr = Some(0x5000_0000);
        assert_eq!(d.validate(), Err(RgaError::Invalid));
    }

    fn rgb(w: u32, h: u32, a: u64) -> ImageDesc {
        ImageDesc::rgb(w, h, w * 4, PixelFormat::Rgba8888, a)
    }

    #[test]
    fn blit_resize_rgb_ok() {
        assert_eq!(
            Blit::resize(rgb(1920, 1080, 0x1000), rgb(640, 360, 0x9000)).validate(),
            Ok(())
        );
    }

    #[test]
    fn blit_dst_over_4096_invalid() {
        assert_eq!(
            Blit::resize(rgb(64, 64, 0x1000), rgb(5000, 64, 0x9000)).validate(),
            Err(RgaError::Invalid)
        );
    }

    #[test]
    fn blit_scale_beyond_16x_unsupported() {
        assert_eq!(
            Blit::resize(rgb(16, 16, 0x1000), rgb(512, 16, 0x9000)).validate(),
            Err(RgaError::Unsupported)
        );
    }

    #[test]
    fn blit_src_rect_out_of_bounds_invalid() {
        let mut b = Blit::resize(rgb(64, 64, 0x1000), rgb(64, 64, 0x9000));
        b.src_rect = Rect {
            x: 40,
            y: 0,
            width: 40,
            height: 64,
        };
        assert_eq!(b.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn blit_yuv_to_rgb_requires_csc() {
        let src = ImageDesc::nv12(640, 480, 640, 0x1000);
        let dst = rgb(640, 480, 0x9000);
        let mut b = Blit::resize(src, dst);
        assert_eq!(b.validate(), Err(RgaError::Invalid));
        b.csc = Some(CscStandard::Bt601Limited);
        assert_eq!(b.validate(), Ok(()));
    }

    #[test]
    fn blit_rgb_to_rgb_with_csc_invalid() {
        let mut b = Blit::resize(rgb(64, 64, 0x1000), rgb(64, 64, 0x9000));
        b.csc = Some(CscStandard::Bt601Limited);
        assert_eq!(b.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn imagedesc_odd_height_nv12_invalid() {
        let d = ImageDesc::nv12(64, 47, 64, 0x4000_0000); // odd height
        assert_eq!(d.validate(), Err(RgaError::Invalid));
    }

    #[test]
    fn blit_packed_yuv_dst_is_unsupported() {
        // YUYV as dst uses different hw dst codes (0xe/0xc) which we don't encode yet.
        let src = ImageDesc::rgb(640, 480, 640 * 4, PixelFormat::Rgba8888, 0x1000);
        let dst = ImageDesc {
            width: 640,
            height: 480,
            stride_bytes: 640 * 2,
            format: PixelFormat::Yuyv422,
            phys_addr: 0x9000,
            uv_phys_addr: None,
        };
        assert_eq!(
            Blit::resize(src, dst).validate(),
            Err(RgaError::Unsupported)
        );
    }
}
