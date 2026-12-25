//! Render a terminal to any RGB888 embedded-graphics target.
#![no_std]
extern crate alloc;

use alloc::{collections::BTreeMap, vec::Vec};

pub use ax_terminal_core::{Key, Keyboard, Terminal};
use embedded_graphics::{
    mono_font::{MonoTextStyle, ascii::FONT_8X13},
    pixelcolor::Rgb888,
    prelude::*,
    primitives::Rectangle,
    text::{Baseline, Text},
};

/// Owned PSF2 glyphs; the original boot archive can be reclaimed.
pub struct Font {
    width: usize,
    height: usize,
    glyphs: Vec<u8>,
    indices: Option<BTreeMap<char, usize>>,
}

impl Font {
    /// Accept fixed-size bitmap glyphs and single-codepoint Unicode mappings.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let field =
            |i: usize| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?) as usize);
        if field(0)? != 0x864ab572 || field(4)? != 0 || field(8)? < 32 || field(12)? > 1 {
            return None;
        }
        let (count, len, height, width) = (field(16)?, field(20)?, field(24)?, field(28)?);
        if !(1..=8192).contains(&count)
            || !(4..=16).contains(&width)
            || !(8..=32).contains(&height)
            || len != height * width.div_ceil(8)
        {
            return None;
        }
        let end = field(8)?.checked_add(count * len)?;
        let glyphs = bytes.get(field(8)?..end)?;
        let indices = if field(12)? == 1 {
            let mut table = bytes.get(end..)?;
            if table.len() > 65536 {
                return None;
            }
            let mut indices = BTreeMap::new();
            for i in 0..count {
                let n = table.iter().position(|b| *b == 255)?;
                let chars = table[..n].split(|b| *b == 254).next()?;
                for ch in core::str::from_utf8(chars).ok()?.chars() {
                    indices.insert(ch, i);
                }
                table = &table[n + 1..];
            }
            if !table.is_empty() {
                return None;
            }
            Some(indices)
        } else {
            None
        };
        Some(Self {
            width,
            height,
            glyphs: glyphs.to_vec(),
            indices,
        })
    }
    fn glyph(&self, ch: char) -> Option<&[u8]> {
        let index = match &self.indices {
            Some(map) => *map.get(&ch)?,
            None => ch as usize,
        };
        let n = self.height * self.width.div_ceil(8);
        self.glyphs.get(index * n..(index + 1) * n)
    }
}

/// Cell dimensions in physical pixels.
pub fn cell_size(font: Option<&Font>) -> (usize, usize) {
    font.map_or((8, 13), |f| (f.width, f.height))
}

fn color(rgb: u32) -> Rgb888 {
    Rgb888::new((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// Paint complete damaged rows, including the previous cursor position.
pub fn draw<D: DrawTarget<Color = Rgb888>>(
    term: &Terminal,
    rows: core::ops::Range<usize>,
    font: Option<&Font>,
    target: &mut D,
) -> Result<(), D::Error> {
    let (w, h) = cell_size(font);
    for y in rows {
        for (x, cell) in term.row(y).iter().enumerate() {
            let point = Point::new((x * w) as i32, (y * h) as i32);
            let rect = Rectangle::new(point, Size::new(w as u32, h as u32));
            let (mut fg, mut bg) = (color(cell.fg), color(cell.bg));
            if term.cursor() == Some((x, y)) {
                core::mem::swap(&mut fg, &mut bg);
            }
            if matches!(cell.ch, ' ' | '\0') {
                target.fill_solid(&rect, bg)?;
            } else if let Some(font) = font {
                let bitmap = font.glyph(cell.ch).or_else(|| font.glyph('?'));
                target.fill_contiguous(
                    &rect,
                    (0..w * h).map(|i| {
                        let x = i % w;
                        if bitmap.is_some_and(|bits| {
                            bits[i / w * w.div_ceil(8) + x / 8] & (128 >> (x % 8)) != 0
                        }) {
                            fg
                        } else {
                            bg
                        }
                    }),
                )?;
            } else {
                let mut style = MonoTextStyle::new(&FONT_8X13, fg);
                style.background_color = Some(bg);
                Text::with_baseline(
                    cell.ch.encode_utf8(&mut [0; 4]),
                    point,
                    style,
                    Baseline::Top,
                )
                .draw(target)?;
            }
        }
    }
    Ok(())
}
