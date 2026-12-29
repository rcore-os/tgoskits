//! Allocation-free, write-only drawing on linear scanout surfaces.
#![no_std]

use embedded_graphics::{pixelcolor::Rgb888, prelude::*, primitives::Rectangle};
pub use rdif_image_core::{FourCc, Scanout, Size as Extent};

/// Pack an XRGB pixel for the specified linear scanout.
pub fn pack(format: FourCc, xrgb: u32) -> u32 {
    match format {
        FourCc::RGB565 => (xrgb >> 8 & 0xf800) | (xrgb >> 5 & 0x7e0) | (xrgb >> 3 & 0x1f),
        FourCc::XBGR8888 => (xrgb & 0xffffff).swap_bytes().rotate_right(8),
        _ => xrgb & 0xffffff,
    }
}

/// A scoped write-only target. The backing owner supplies the actual store.
pub struct Pixels<W> {
    layout: Scanout,
    store: W,
}

impl<W: FnMut(usize, &[u8])> Pixels<W> {
    /// The callback receives byte offsets and little-endian packed pixels.
    pub fn new(layout: Scanout, store: W) -> Self {
        Self { layout, store }
    }
}

impl<W> OriginDimensions for Pixels<W> {
    fn size(&self) -> Size {
        let s = self.layout.size();
        Size::new(s.width, s.height)
    }
}

impl<W: FnMut(usize, &[u8])> DrawTarget for Pixels<W> {
    type Color = Rgb888;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb888>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Self::Error> {
        let bounds = self.bounding_box();
        for Pixel(p, c) in pixels {
            if bounds.contains(p) {
                self.put(p, self.encode(c));
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb888) -> Result<(), Self::Error> {
        let rect = area.intersection(&self.bounding_box());
        let value = self.encode(color);
        let width = self.width_bytes();
        for y in rect.rows() {
            let mut offset = y as usize * self.layout.stride() + rect.top_left.x as usize * width;
            for _ in 0..rect.size.width {
                (self.store)(offset, &value[..width]);
                offset += width;
            }
        }
        Ok(())
    }

    fn fill_contiguous<I: IntoIterator<Item = Rgb888>>(
        &mut self,
        area: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        let rect = area.intersection(&self.bounding_box());
        if rect.size == area.size {
            for (p, c) in rect.points().zip(colors) {
                self.put(p, self.encode(c));
            }
        } else {
            self.draw_iter(area.points().zip(colors).map(|(p, c)| Pixel(p, c)))?;
        }
        Ok(())
    }
}

impl<W: FnMut(usize, &[u8])> Pixels<W> {
    fn width_bytes(&self) -> usize {
        if self.layout.format() == FourCc::RGB565 {
            2
        } else {
            4
        }
    }
    fn encode(&self, c: Rgb888) -> [u8; 4] {
        pack(
            self.layout.format(),
            u32::from_le_bytes([c.b(), c.g(), c.r(), 0]),
        )
        .to_le_bytes()
    }
    fn put(&mut self, p: Point, value: [u8; 4]) {
        let width = self.width_bytes();
        (self.store)(
            p.y as usize * self.layout.stride() + p.x as usize * width,
            &value[..width],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipped_rows_preserve_padding_and_channel_order() {
        let size = Extent {
            width: 1,
            height: 2,
        };
        assert!(Scanout::new(size, 8, FourCc::XRGB8888, 15).is_none());
        for (format, red) in [
            (FourCc::XRGB8888, &[0, 0, 255, 0][..]),
            (FourCc::XBGR8888, &[255, 0, 0, 0][..]),
            (FourCc::RGB565, &[0, 248][..]),
        ] {
            let mut buf = [42; 16];
            let mut target = Pixels::new(Scanout::new(size, 8, format, 16).unwrap(), |i, p| {
                buf[i..i + p.len()].copy_from_slice(p)
            });
            target
                .fill_solid(
                    &Rectangle::new(Point::new(-1, -1), Size::new(4, 5)),
                    Rgb888::RED,
                )
                .unwrap();
            for row in buf.chunks(8) {
                assert_eq!(&row[..red.len()], red);
                assert!(row[red.len()..].iter().all(|b| *b == 42));
            }
        }
    }
    #[test]
    fn clipped_contiguous_rows_keep_source_offsets() {
        let layout = Scanout::new(
            Extent {
                width: 1,
                height: 2,
            },
            8,
            FourCc::XRGB8888,
            16,
        )
        .unwrap();
        let mut buf = [0; 16];
        Pixels::new(layout, |i, p| buf[i..i + p.len()].copy_from_slice(p))
            .fill_contiguous(
                &Rectangle::new(Point::new(-1, 0), Size::new(2, 2)),
                [Rgb888::BLACK, Rgb888::RED, Rgb888::GREEN, Rgb888::BLUE],
            )
            .unwrap();
        assert_eq!(buf, [0, 0, 255, 0, 0, 0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0]);
    }
}
