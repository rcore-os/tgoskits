//! Storage layout and geometry shared by portable graphics drivers.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::ops::Range;

pub use dma_api::DmaMapping;
use thiserror::Error;

/// A pixel format encoded as the four little-endian bytes of a FourCC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCc(
    /// The four format bytes packed little-endian into one word.
    pub u32,
);

impl FourCc {
    /// Packs the four bytes in written order, so `*b"AR24"` names [`Self::ARGB8888`].
    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_le_bytes(bytes))
    }

    /// `DRM_FORMAT_RGB565`: one 16-bit pixel of 5 red, 6 green and 5 blue bits.
    pub const RGB565: Self = Self::from_bytes(*b"RG16");
    /// `DRM_FORMAT_RGB888`: three bytes per pixel, red in the highest bits.
    pub const RGB888: Self = Self::from_bytes(*b"RG24");
    /// `DRM_FORMAT_BGR888`: three bytes per pixel, blue in the highest bits.
    pub const BGR888: Self = Self::from_bytes(*b"BG24");
    /// `DRM_FORMAT_XRGB8888`: red, green and blue in the low 24 bits, one byte unused.
    pub const XRGB8888: Self = Self::from_bytes(*b"XR24");
    /// `DRM_FORMAT_ARGB8888`: alpha in the highest bits, then red, green and blue.
    pub const ARGB8888: Self = Self::from_bytes(*b"AR24");
    /// `DRM_FORMAT_XBGR8888`: blue, green and red in the low 24 bits, one byte unused.
    pub const XBGR8888: Self = Self::from_bytes(*b"XB24");
    /// `DRM_FORMAT_ABGR8888`: alpha in the highest bits, then blue, green and red.
    pub const ABGR8888: Self = Self::from_bytes(*b"AB24");
    /// `DRM_FORMAT_RGBA8888`: red, green and blue, with alpha in the lowest bits.
    pub const RGBA8888: Self = Self::from_bytes(*b"RA24");
    /// `DRM_FORMAT_BGRA8888`: blue, green and red, with alpha in the lowest bits.
    pub const BGRA8888: Self = Self::from_bytes(*b"BA24");
    /// `DRM_FORMAT_NV12`: full luma plane, then interleaved CbCr at half width and height.
    pub const NV12: Self = Self::from_bytes(*b"NV12");
    /// `DRM_FORMAT_NV21`: full luma plane, then interleaved CrCb at half width and height.
    pub const NV21: Self = Self::from_bytes(*b"NV21");
    /// `DRM_FORMAT_NV16`: full luma plane, then interleaved CbCr at half width only.
    pub const NV16: Self = Self::from_bytes(*b"NV16");
    /// `DRM_FORMAT_YUYV`: byte pairs Y0, Cb, Y1, Cr sharing one chroma pair per two pixels.
    pub const YUYV: Self = Self::from_bytes(*b"YUYV");
    /// `DRM_FORMAT_UYVY`: byte pairs Cb, Y0, Cr, Y1 sharing one chroma pair per two pixels.
    pub const UYVY: Self = Self::from_bytes(*b"UYVY");

    /// Metadata for the linear packing of a format known to this crate.
    pub const fn linear_planes(self) -> Option<&'static [PlaneFormat]> {
        const PACKED_16: [PlaneFormat; 1] = [PlaneFormat::new(1, 1, 2)];
        const PACKED_24: [PlaneFormat; 1] = [PlaneFormat::new(1, 1, 3)];
        const PACKED_32: [PlaneFormat; 1] = [PlaneFormat::new(1, 1, 4)];
        const YUV_422: [PlaneFormat; 1] = [PlaneFormat::new(2, 1, 4)];
        const LUMA: PlaneFormat = PlaneFormat::new(1, 1, 1);
        const CHROMA_420: PlaneFormat = PlaneFormat::new(2, 2, 2);
        const CHROMA_422: PlaneFormat = PlaneFormat::new(2, 1, 2);
        match self {
            Self::RGB565 => Some(&PACKED_16),
            Self::RGB888 | Self::BGR888 => Some(&PACKED_24),
            Self::XRGB8888
            | Self::ARGB8888
            | Self::XBGR8888
            | Self::ABGR8888
            | Self::RGBA8888
            | Self::BGRA8888 => Some(&PACKED_32),
            Self::YUYV | Self::UYVY => Some(&YUV_422),
            Self::NV12 | Self::NV21 => Some(&[LUMA, CHROMA_420]),
            Self::NV16 => Some(&[LUMA, CHROMA_422]),
            _ => None,
        }
    }
}

/// Packing of one plane's storage blocks in image pixels and bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneFormat {
    /// Pixels a storage block covers horizontally.
    pub block_width: u8,
    /// Pixels a storage block covers vertically.
    pub block_height: u8,
    /// Size of one storage block in bytes.
    pub bytes_per_block: u8,
}

impl PlaneFormat {
    const fn new(block_width: u8, block_height: u8, bytes_per_block: u8) -> Self {
        Self {
            block_width,
            block_height,
            bytes_per_block,
        }
    }
}

/// A standard modifier encoding. Unknown and vendor-defined values are not linear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Modifier(
    /// The raw modifier value as encoded by the DRM format modifier definitions.
    pub u64,
);

impl Modifier {
    /// No modifier (`DRM_FORMAT_MOD_LINEAR`): rows follow each other at the plane stride.
    pub const LINEAR: Self = Self(0);
}

/// Pixel encoding together with the layout modifier its storage uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageFormat {
    /// How pixel values are encoded.
    pub fourcc: FourCc,
    /// How planes are laid out; this crate lays out only [`Modifier::LINEAR`] images.
    pub modifier: Modifier,
}

impl ImageFormat {
    /// Describes `fourcc` stored with [`Modifier::LINEAR`].
    pub const fn linear(fourcc: FourCc) -> Self {
        Self {
            fourcc,
            modifier: Modifier::LINEAR,
        }
    }
}

/// Extent in pixels, measured from the top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    /// Horizontal extent in pixels.
    pub width: u32,
    /// Vertical extent in pixels.
    pub height: u32,
}

/// Pixel coordinate relative to the top-left corner of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    /// Horizontal coordinate in pixels; negative values lie left of the image.
    pub x: i32,
    /// Vertical coordinate in pixels; negative values lie above the image.
    pub y: i32,
}

/// Axis-aligned rectangle in pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Top-left corner of the rectangle.
    pub origin: Point,
    /// Extent of the rectangle in pixels.
    pub size: Size,
}

impl Rect {
    /// Exclusive right/bottom coordinates, without narrowing a dimension to `i32`.
    pub fn end(self) -> Option<Point> {
        fn end(origin: i32, size: u32) -> Option<i32> {
            i32::try_from(i64::from(origin) + i64::from(size)).ok()
        }
        Some(Point {
            x: end(self.origin.x, self.size.width)?,
            y: end(self.origin.y, self.size.height)?,
        })
    }
}

/// Part of a surface whose content changed since the consumer last looked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    /// No pixel changed, so the consumer has nothing new to read.
    Unchanged,
    /// Any part of the surface may have changed.
    Full,
    /// Only the listed rectangles changed, in surface pixel coordinates.
    Regions(
        /// Changed rectangles, each inside the surface.
        Vec<Rect>,
    ),
}

/// One ordered image plane relative to a backing memory object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneLayout {
    /// Index of the plane's backing memory among the image's memory objects.
    pub memory_index: u32,
    /// Byte offset of the plane inside that backing memory.
    pub offset: u64,
    /// Bytes between the starts of two consecutive rows.
    pub stride: u32,
}

/// Storage description only; it neither owns memory nor proves a valid DMA mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLayout {
    /// Visible extent of the image in pixels.
    pub size: Size,
    /// Pixel encoding and layout modifier shared by every plane.
    pub format: ImageFormat,
    /// One entry per plane the format defines, in format order.
    pub planes: Vec<PlaneLayout>,
}

/// Whether the consumer may touch padding after the last row's visible blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowPadding {
    /// The last row ends after its last visible block; trailing padding is untouched.
    VisibleExtent,
    /// The last row extends to the full stride, so its trailing padding is touched too.
    FullStride,
}

/// Failure of a linear image layout or bounds check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LayoutError {
    /// The image has a zero width or height.
    #[error("empty image")]
    Empty,
    /// The format is not a linear format this crate knows how to lay out.
    #[error("unsupported linear pixel format")]
    UnsupportedFormat,
    /// The modifier is not [`Modifier::LINEAR`]; only the device can check such storage.
    #[error("non-linear image requires device layout validation")]
    NonLinear,
    /// The plane list does not have one entry per plane of the format.
    #[error("incorrect image plane count")]
    PlaneCount,
    /// A plane names a backing memory the caller did not supply.
    #[error("invalid plane memory index")]
    MemoryIndex,
    /// A plane stride is shorter than one row of visible blocks.
    #[error("plane stride is too short")]
    Stride,
    /// A plane's byte extent does not fit in `u64`.
    #[error("plane byte range overflows")]
    Overflow,
    /// A plane's byte range ends past the end of its backing memory.
    #[error("plane byte range exceeds its backing memory")]
    OutOfBounds,
}

impl ImageLayout {
    /// Check linear plane bounds against actual backing lengths in bytes.
    ///
    /// Multiple planes may refer to the same backing or to independent objects.
    /// This checks byte ranges, not access permissions, addressing, or any
    /// stricter device alignment and aliasing constraints.
    pub fn validate_linear(
        &self,
        memory_lengths: &[u64],
        padding: RowPadding,
    ) -> Result<(), LayoutError> {
        self.validate_linear_with(padding, |index| memory_lengths.get(index).copied())
    }

    fn validate_linear_with(
        &self,
        padding: RowPadding,
        memory_len: impl Fn(usize) -> Option<u64>,
    ) -> Result<(), LayoutError> {
        let formats = linear_formats(self.size, self.format)?;
        if formats.len() != self.planes.len() {
            return Err(LayoutError::PlaneCount);
        }
        for (format, plane) in formats.iter().zip(&self.planes) {
            let index =
                usize::try_from(plane.memory_index).map_err(|_| LayoutError::MemoryIndex)?;
            let limit = memory_len(index).ok_or(LayoutError::MemoryIndex)?;
            if plane_range(self.size, *format, *plane, padding)?.end > limit {
                return Err(LayoutError::OutOfBounds);
            }
        }
        Ok(())
    }
}

/// Image storage described by mappings retained on behalf of one consumer.
/// No hardware address may be published without the device owner's access lease.
#[derive(Debug, Clone)]
pub struct ImageMapping {
    /// Storage description the retained mappings were resolved for.
    pub layout: ImageLayout,
    /// Mappings of the image's memory objects, indexed by [`PlaneLayout::memory_index`].
    pub memories: Vec<DmaMapping>,
}

impl ImageMapping {
    /// Check plane extents against the lengths of the actual retained mappings.
    /// The device must separately check mapping ownership, direction and limits.
    pub fn validate_linear(&self, padding: RowPadding) -> Result<(), LayoutError> {
        self.layout.validate_linear_with(padding, |index| {
            self.memories
                .get(index)
                .and_then(|memory| u64::try_from(memory.len().get()).ok())
        })
    }
}

/// Return the touched byte range for one plane of a packed, linear image.
pub fn packed_linear_range(
    size: Size,
    format: FourCc,
    plane: PlaneLayout,
    padding: RowPadding,
) -> Result<Range<u64>, LayoutError> {
    let [plane_format] = linear_formats(size, ImageFormat::linear(format))? else {
        return Err(LayoutError::PlaneCount);
    };
    plane_range(size, *plane_format, plane, padding)
}

fn linear_formats(size: Size, format: ImageFormat) -> Result<&'static [PlaneFormat], LayoutError> {
    if format.modifier != Modifier::LINEAR {
        return Err(LayoutError::NonLinear);
    }
    if size.width == 0 || size.height == 0 {
        return Err(LayoutError::Empty);
    }
    format
        .fourcc
        .linear_planes()
        .ok_or(LayoutError::UnsupportedFormat)
}

/// Return a single linear plane's byte range, without checking the backing size.
pub fn linear_plane_range(
    size: Size,
    format: ImageFormat,
    plane_index: usize,
    plane: PlaneLayout,
    padding: RowPadding,
) -> Result<Range<u64>, LayoutError> {
    let format = linear_formats(size, format)?
        .get(plane_index)
        .ok_or(LayoutError::PlaneCount)?;
    plane_range(size, *format, plane, padding)
}

fn plane_range(
    size: Size,
    format: PlaneFormat,
    plane: PlaneLayout,
    padding: RowPadding,
) -> Result<Range<u64>, LayoutError> {
    let blocks = u64::from(size.width).div_ceil(u64::from(format.block_width));
    let rows = u64::from(size.height).div_ceil(u64::from(format.block_height));
    let row_bytes = blocks * u64::from(format.bytes_per_block);
    let stride = u64::from(plane.stride);
    if stride < row_bytes {
        return Err(LayoutError::Stride);
    }
    let last_row = match padding {
        RowPadding::VisibleExtent => row_bytes,
        RowPadding::FullStride => stride,
    };
    let end = (rows - 1)
        .checked_mul(stride)
        .and_then(|prefix| prefix.checked_add(last_row))
        .and_then(|extent| plane.offset.checked_add(extent))
        .ok_or(LayoutError::Overflow)?;
    Ok(plane.offset..end)
}
