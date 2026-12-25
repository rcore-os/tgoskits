//! Stateless boot artwork. The caller owns time, scanout and presentation.
#![no_std]

mod theme;
pub use ax_newc::BootAssets;
pub use embedded_graphics::{draw_target::DrawTarget, pixelcolor::Rgb888, primitives::Rectangle};
use embedded_graphics::{
    mono_font::{MonoTextStyle, ascii::FONT_10X20},
    prelude::*,
    primitives::{Circle, PrimitiveStyle, Triangle},
    text::{Alignment, Text},
};
pub use rdif_image_core::{FourCc, Scanout, Size as Extent};
pub use theme::Theme;

/// Product selected by the final boot target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Product {
    /// ArceOS application.
    ArceOS,
    /// StarryOS kernel.
    StarryOS,
    /// Axvisor host.
    Axvisor,
}

const BG: Rgb888 = Rgb888::new(8, 14, 27);

impl Product {
    /// Draw a full frame before the first display commit.
    pub fn draw<D: DrawTarget<Color = Rgb888>>(self, target: &mut D) -> Result<(), D::Error> {
        self.draw_assets(target, BootAssets::default(), Theme::default())
    }

    /// Render a validated optional theme without borrowing it beyond this frame.
    pub fn draw_assets<D: DrawTarget<Color = Rgb888>>(
        self,
        target: &mut D,
        assets: BootAssets<'_>,
        theme: Theme,
    ) -> Result<(), D::Error> {
        let bounds = target.bounding_box();
        target.clear(theme.background)?;
        let center = bounds.center();
        let (name, color) = self.brand();
        if bounds.size.width >= 180 && bounds.size.height >= 240 {
            let max_height = (bounds.size.height / 2).saturating_sub(28);
            if let Some(bmp) = assets
                .logo(name)
                .and_then(theme::bitmap)
                .filter(|b| b.size().width <= bounds.size.width && b.size().height <= max_height)
            {
                embedded_graphics::image::Image::with_center(
                    &bmp,
                    center - Point::new(0, 22 + bmp.size().height as i32 / 2),
                )
                .draw(target)?;
            } else {
                self.mark(target, center - Point::new(0, 55), color, theme.background)?;
            }
            theme.draw_footer(target, assets)?;
        }
        Text::with_alignment(
            name,
            center + Point::new(0, 8),
            MonoTextStyle::new(&FONT_10X20, Rgb888::WHITE),
            Alignment::Center,
        )
        .draw(target)?;
        Ok(())
    }

    /// Paint just the spinner. The clock can skip frames without accumulating drift.
    pub fn animate<D: DrawTarget<Color = Rgb888>>(
        self,
        target: &mut D,
        elapsed_ms: u64,
    ) -> Result<Option<Rectangle>, D::Error> {
        self.animate_themed(target, elapsed_ms, Theme::default())
    }

    /// Update the spinner using the retained scalar settings.
    pub fn animate_themed<D: DrawTarget<Color = Rgb888>>(
        self,
        target: &mut D,
        elapsed_ms: u64,
        theme: Theme,
    ) -> Result<Option<Rectangle>, D::Error> {
        let Some(area) = theme.clear_animation(target)? else {
            return Ok(None);
        };
        let center = area.center();
        let color = theme.accent.unwrap_or(self.brand().1);
        const RING: [(i32, i32); 16] = [
            (0, -16),
            (6, -15),
            (11, -11),
            (15, -6),
            (16, 0),
            (15, 6),
            (11, 11),
            (6, 15),
            (0, 16),
            (-6, 15),
            (-11, 11),
            (-15, 6),
            (-16, 0),
            (-15, -6),
            (-11, -11),
            (-6, -15),
        ];
        for i in 0..6 {
            let (x, y) = RING[((elapsed_ms / theme.interval_ms() + i) % 16) as usize];
            let fade = |v: u8| (u64::from(v) * (i + 1) / 6) as u8;
            let tint = Rgb888::new(fade(color.r()), fade(color.g()), fade(color.b()));
            Circle::with_center(center + Point::new(x, y), 3 + i as u32 / 2)
                .into_styled(PrimitiveStyle::with_fill(tint))
                .draw(target)?;
        }
        Ok(Some(area))
    }

    /// Erase the moving region at handoff without redrawing the logo.
    pub fn clear_animation<D: DrawTarget<Color = Rgb888>>(
        target: &mut D,
    ) -> Result<Option<Rectangle>, D::Error> {
        Theme::default().clear_animation(target)
    }

    fn brand(self) -> (&'static str, Rgb888) {
        match self {
            Self::ArceOS => ("ArceOS", Rgb888::new(56, 226, 185)),
            Self::StarryOS => ("StarryOS", Rgb888::new(164, 143, 255)),
            Self::Axvisor => ("Axvisor", Rgb888::new(74, 178, 255)),
        }
    }

    fn mark<D: DrawTarget<Color = Rgb888>>(
        self,
        target: &mut D,
        c: Point,
        color: Rgb888,
        background: Rgb888,
    ) -> Result<(), D::Error> {
        let mut triangle = |a: (i32, i32), b: (i32, i32), d: (i32, i32), fill| {
            Triangle::new(c + Point::from(a), c + Point::from(b), c + Point::from(d))
                .into_styled(PrimitiveStyle::with_fill(fill))
                .draw(target)
        };
        match self {
            Self::ArceOS => {
                triangle((0, -34), (-36, 28), (36, 28), color)?;
                triangle((0, -9), (-19, 29), (19, 29), background)
            }
            Self::StarryOS => {
                triangle((0, -36), (-10, 0), (10, 0), color)?;
                triangle((0, 36), (-10, 0), (10, 0), color)?;
                triangle((-36, 0), (0, -10), (0, 10), color)?;
                triangle((36, 0), (0, -10), (0, 10), color)
            }
            Self::Axvisor => {
                for y in [-26, -2] {
                    triangle((-35, y), (0, y + 30), (0, y + 12), color)?;
                    triangle((35, y), (0, y + 30), (0, y + 12), color)?;
                }
                Ok(())
            }
        }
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
        let size = self.size();
        for Pixel(p, c) in pixels {
            if p.x as u32 >= size.width || p.y as u32 >= size.height {
                continue;
            }
            let row = p.y as usize * self.layout.stride();
            let x = p.x as usize;
            let (r, g, b) = (c.r(), c.g(), c.b());
            match self.layout.format() {
                FourCc::RGB565 => {
                    let v =
                        (u16::from(r >> 3) << 11) | (u16::from(g >> 2) << 5) | u16::from(b >> 3);
                    (self.store)(row + x * 2, &v.to_le_bytes());
                }
                FourCc::XBGR8888 => (self.store)(row + x * 4, &[r, g, b, 0]),
                _ => (self.store)(row + x * 4, &[b, g, r, 0]),
            }
        }
        Ok(())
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
    fn animated_frame_matches_direct_seek() {
        let layout = Scanout::new(
            Extent {
                width: 200,
                height: 260,
            },
            800,
            FourCc::XRGB8888,
            208000,
        )
        .unwrap();
        for product in [Product::ArceOS, Product::StarryOS, Product::Axvisor] {
            let render = |times: &[u64], clear: bool| {
                let mut buf = [0; 208000];
                let mut target = Pixels::new(layout, |i, p| buf[i..i + p.len()].copy_from_slice(p));
                product.draw(&mut target).unwrap();
                for &time in times {
                    product.animate(&mut target, time).unwrap().unwrap();
                }
                if clear {
                    Product::clear_animation(&mut target).unwrap();
                }
                buf
            };
            assert!(render(&[], false) == render(&[300], true));
            assert!(render(&[0], false) != render(&[300], false));
            assert!(render(&[0, 300], false) == render(&[1500], false));
        }
    }
}
