// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Storage geometry shared by DRM validation and native framebuffer creation.

pub(crate) struct Block {
    pub(crate) bytes: u8,
    pixels: u16,
}

pub(crate) const fn block(bytes: u8, width: u8, height: u8) -> Block {
    assert!(width > 0 && height > 0);
    Block {
        bytes,
        pixels: width as u16 * height as u16,
    }
}

pub(crate) const fn pixel(bytes: u8) -> Block {
    block(bytes, 1, 1)
}

pub struct DrmFormatInfo {
    pub format: u32,
    pub depth: u8,
    subsampling: (u8, u8),
    pub(crate) planes: &'static [Block],
}

pub(crate) const fn layout(
    format: u32,
    depth: u8,
    subsampling: (u8, u8),
    planes: &'static [Block],
) -> DrmFormatInfo {
    assert!(subsampling.0 > 0 && subsampling.1 > 0);
    assert!(!planes.is_empty() && planes.len() <= 4);
    DrmFormatInfo {
        format,
        depth,
        subsampling,
        planes,
    }
}

impl DrmFormatInfo {
    pub fn plane_count(&self) -> usize {
        self.planes.len()
    }

    /// Pixel dimensions after rounding subsampled chroma up at odd edges.
    pub fn plane_size(&self, width: u32, height: u32, plane: usize) -> (u32, u32) {
        if plane >= self.plane_count() {
            return (0, 0);
        }
        if plane == 0 {
            return (width, height);
        }
        (
            width.div_ceil(self.subsampling.0.into()),
            height.div_ceil(self.subsampling.1.into()),
        )
    }

    /// Minimum bytes per row for a width already expressed in plane pixels.
    pub fn min_pitch(&self, plane: usize, width: u32) -> u64 {
        self.planes.get(plane).map_or(0, |block| {
            (u64::from(width) * u64::from(block.bytes)).div_ceil(u64::from(block.pixels))
        })
    }

    /// Legacy GETFB has one integer bpp field and accepts single-plane images.
    pub(crate) fn bits_per_pixel(&self) -> u32 {
        let block = &self.planes[0];
        let bits = u32::from(block.bytes) * 8;
        let pixels = u32::from(block.pixels);
        if bits.is_multiple_of(pixels) {
            bits / pixels
        } else {
            0
        }
    }
}
