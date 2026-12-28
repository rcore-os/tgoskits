//! Normalized, bounded configuration. Bitmap data stays in the boot archive.
use embedded_graphics::{
    image::Image,
    mono_font::{MonoTextStyle, ascii::FONT_9X15},
    prelude::*,
    text::{Alignment, Text},
};
use tinybmp::Bmp;

use super::{BG, BootAssets, Rectangle, Rgb888};

/// Scalar theme settings safe to retain after archive reclamation.
#[derive(Clone, Copy)]
pub struct Theme {
    pub(super) background: Rgb888,
    pub(super) accent: Option<Rgb888>,
    interval: u64,
    footer: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            background: BG,
            accent: None,
            interval: 75,
            footer: true,
        }
    }
}

impl Theme {
    /// Invalid or unknown settings revert to the built-in palette.
    pub fn from_assets(assets: BootAssets<'_>) -> Self {
        assets.theme().and_then(Self::parse).unwrap_or_default()
    }

    /// Spinner cadence in milliseconds.
    pub fn interval_ms(self) -> u64 {
        self.interval
    }

    fn parse(data: &[u8]) -> Option<Self> {
        let mut fields = core::str::from_utf8(data).ok()?.split_ascii_whitespace();
        let color = |s: &str| {
            if s.len() != 6 {
                return None;
            }
            let v = u32::from_str_radix(s, 16).ok()?;
            Some(Rgb888::new((v >> 16) as u8, (v >> 8) as u8, v as u8))
        };
        let background = color(fields.next()?)?;
        let accent = match fields.next()? {
            "auto" => None,
            v => Some(color(v)?),
        };
        let interval = fields.next()?.parse().ok()?;
        let footer = fields.next()?.parse().ok()?;
        ((30..=500).contains(&interval) && fields.next().is_none()).then_some(Self {
            background,
            accent,
            interval,
            footer,
        })
    }

    /// Erase the spinner before another client takes ownership.
    pub fn clear_animation<D: DrawTarget<Color = Rgb888>>(
        self,
        target: &mut D,
    ) -> Result<Option<Rectangle>, D::Error> {
        let bounds = target.bounding_box();
        if bounds.size.height < 240 || bounds.size.width < 180 {
            return Ok(None);
        }
        let area = Rectangle::with_center(bounds.center() + Point::new(0, 54), Size::new(41, 41));
        target.fill_solid(&area, self.background)?;
        Ok(Some(area))
    }

    pub(super) fn draw_footer<D: DrawTarget<Color = Rgb888>>(
        self,
        target: &mut D,
        assets: BootAssets<'_>,
    ) -> Result<(), D::Error> {
        if !self.footer {
            return Ok(());
        }
        let bounds = target.bounding_box();
        let position = Point::new(
            bounds.center().x,
            bounds.top_left.y + bounds.size.height as i32 - 20,
        );
        if let Some(image) = assets
            .footer()
            .and_then(bitmap)
            .filter(|b| b.size().width <= bounds.size.width && b.size().height <= 32)
        {
            Image::with_center(&image, position).draw(target)?;
        } else {
            Text::with_alignment(
                "Powered by TGOSKITS",
                position,
                MonoTextStyle::new(&FONT_9X15, Rgb888::new(147, 165, 191)),
                Alignment::Center,
            )
            .draw(target)?;
        }
        Ok(())
    }
}

/// Only the canonical 24-bit Windows DIB produced by the packer is accepted.
pub(super) fn bitmap(bytes: &[u8]) -> Option<Bmp<'_, Rgb888>> {
    let word = |offset: usize| {
        Some(u32::from_le_bytes(
            bytes.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let width = word(18)?;
    let height = word(22)?;
    if bytes.get(..2)? != b"BM"
        || word(2)? as usize != bytes.len()
        || word(10)? != 54
        || word(14)? != 40
        || !(1..=1024).contains(&width)
        || !(1..=1024).contains(&height)
        || word(26)? != 0x00180001
        || word(30)? != 0
        || word(46)? != 0
        || bytes.len() != 54 + ((width * 3).next_multiple_of(4) * height) as usize
    {
        return None;
    }
    Bmp::from_slice(bytes).ok()
}
