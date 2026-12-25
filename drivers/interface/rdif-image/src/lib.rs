//! Storage layout and geometry shared by portable graphics drivers.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::ops::Range;

pub use dma_api::DmaMapping;
pub use rdif_image_core::{FourCc, ImageFormat, Modifier, PlaneFormat, Point, Rect, Size};
use thiserror::Error;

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
