//! Allocation-free pixel formats and geometry.
#![no_std]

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

/// Checked linear CPU scanout layout, with byte stride independent of width.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scanout {
    size: Size,
    stride: usize,
    format: FourCc,
}

impl Scanout {
    /// Accepts only packed RGB formats supported by early CPU writers.
    pub fn new(size: Size, stride: usize, format: FourCc, capacity: usize) -> Option<Self> {
        let bytes = match format {
            FourCc::XRGB8888 | FourCc::XBGR8888 => 4,
            FourCc::RGB565 => 2,
            _ => return None,
        };
        let valid = 1..=i32::MAX as u32;
        (valid.contains(&size.width)
            && valid.contains(&size.height)
            && (size.width as usize).checked_mul(bytes)? <= stride
            && stride.is_multiple_of(bytes)
            && stride.checked_mul(size.height as usize)? <= capacity.min(isize::MAX as usize))
        .then_some(Self {
            size,
            stride,
            format,
        })
    }

    /// Visible pixel extent.
    pub const fn size(self) -> Size {
        self.size
    }
    /// Bytes between adjacent scanlines.
    pub const fn stride(self) -> usize {
        self.stride
    }
    /// Pixel packing.
    pub const fn format(self) -> FourCc {
        self.format
    }
    /// Bytes occupied by all rows, including padding.
    pub const fn len_bytes(self) -> usize {
        self.stride * self.size.height as usize
    }
}
