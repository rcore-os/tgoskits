//! Storage layout and geometry shared by portable graphics drivers.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::ops::Range;

pub use dma_api::DmaMapping;
use thiserror::Error;

/// A pixel format encoded as the four little-endian bytes of a FourCC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCc(pub u32);

impl FourCc {
    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_le_bytes(bytes))
    }

    pub const RGB565: Self = Self::from_bytes(*b"RG16");
    pub const RGB888: Self = Self::from_bytes(*b"RG24");
    pub const BGR888: Self = Self::from_bytes(*b"BG24");
    pub const XRGB8888: Self = Self::from_bytes(*b"XR24");
    pub const ARGB8888: Self = Self::from_bytes(*b"AR24");
    pub const XBGR8888: Self = Self::from_bytes(*b"XB24");
    pub const ABGR8888: Self = Self::from_bytes(*b"AB24");
    pub const RGBA8888: Self = Self::from_bytes(*b"RA24");
    pub const BGRA8888: Self = Self::from_bytes(*b"BA24");
    pub const NV12: Self = Self::from_bytes(*b"NV12");
    pub const NV21: Self = Self::from_bytes(*b"NV21");
    pub const NV16: Self = Self::from_bytes(*b"NV16");
    pub const YUYV: Self = Self::from_bytes(*b"YUYV");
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
    pub block_width: u8,
    pub block_height: u8,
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
pub struct Modifier(pub u64);

impl Modifier {
    pub const LINEAR: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageFormat {
    pub fourcc: FourCc,
    pub modifier: Modifier,
}

impl ImageFormat {
    pub const fn linear(fourcc: FourCc) -> Self {
        Self {
            fourcc,
            modifier: Modifier::LINEAR,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub origin: Point,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    Unchanged,
    Full,
    Regions(Vec<Rect>),
}

/// One ordered image plane relative to a backing memory object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneLayout {
    pub memory_index: u32,
    pub offset: u64,
    pub stride: u32,
}

/// Storage description only; it neither owns memory nor proves a valid DMA mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLayout {
    pub size: Size,
    pub format: ImageFormat,
    pub planes: Vec<PlaneLayout>,
}

/// Whether the consumer may touch padding after the last row's visible blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowPadding {
    VisibleExtent,
    FullStride,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LayoutError {
    #[error("empty image")]
    Empty,
    #[error("unsupported linear pixel format")]
    UnsupportedFormat,
    #[error("non-linear image requires device layout validation")]
    NonLinear,
    #[error("incorrect image plane count")]
    PlaneCount,
    #[error("invalid plane memory index")]
    MemoryIndex,
    #[error("plane stride is too short")]
    Stride,
    #[error("plane byte range overflows")]
    Overflow,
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
    pub layout: ImageLayout,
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
