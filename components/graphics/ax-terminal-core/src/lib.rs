//! Bounded text screens. Parsing is independent of GPU ownership and TTY policy.
#![no_std]
extern crate alloc;
use alloc::{vec, vec::Vec};

use unicode_width::UnicodeWidthChar;
use vte::{Params, Parser, Perform};
mod keyboard;
pub use keyboard::{Key, Keyboard};

/// One character cell. Zero marks the continuation of a wide glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Character to draw, or `'\0'` for the second cell of a wide glyph.
    pub ch: char,
    /// Foreground color packed as `0xRRGGBB`.
    pub fg: u32,
    /// Background color packed as `0xRRGGBB`.
    pub bg: u32,
}
const BLANK: Cell = Cell {
    ch: ' ',
    fg: 0xdde6ee,
    bg: 0x080e1b,
};
const COLORS: [u32; 16] = [
    0x101820, 0xe26464, 0x45c491, 0xdcb357, 0x639eef, 0xc27be0, 0x5fc9d3, 0xdde6ee, 0x718096,
    0xff8282, 0x71efbc, 0xffd575, 0x87bbff, 0xe3a0ff, 0x79effa, 0xffffff,
];

/// A streaming UTF-8/VT parser and its active screen.
pub struct Terminal {
    parser: Parser,
    screen: Screen,
}

struct Screen {
    width: usize,
    cells: Vec<Cell>,
    cursor: usize,
    saved: usize,
    pending_wrap: bool,
    visible: bool,
    pen: Cell,
    alternate: Option<(Vec<Cell>, usize)>,
    dirty: Option<core::ops::Range<usize>>,
}

impl Terminal {
    /// Reject empty or unreasonably large layouts before allocating.
    pub fn new(columns: usize, rows: usize) -> Option<Self> {
        let count = columns.checked_mul(rows)?;
        if !(1..=65536).contains(&count) {
            return None;
        }
        Some(Self {
            parser: Parser::new(),
            screen: Screen {
                width: columns,
                cells: vec![BLANK; count],
                cursor: 0,
                saved: 0,
                pending_wrap: false,
                visible: true,
                pen: BLANK,
                alternate: None,
                dirty: Some(0..rows),
            },
        })
    }

    /// Escape sequences and UTF-8 characters may cross write boundaries.
    pub fn write(&mut self, bytes: &[u8]) {
        self.screen.mark();
        self.parser.advance(&mut self.screen, bytes);
        self.screen.mark();
    }

    /// Return the screen size in cells as `(columns, rows)`.
    pub fn dimensions(&self) -> (usize, usize) {
        (
            self.screen.width,
            self.screen.cells.len() / self.screen.width,
        )
    }
    /// Mark every row for repainting.
    pub fn invalidate(&mut self) {
        self.screen.all()
    }
    /// Take and clear the half-open range of rows to repaint, if any.
    pub fn take_damage(&mut self) -> Option<core::ops::Range<usize>> {
        self.screen.dirty.take()
    }
    /// Borrow the cells of zero-based row `y`.
    ///
    /// # Panics
    /// Panics if `y` is outside the screen.
    pub fn row(&self, y: usize) -> &[Cell] {
        let w = self.screen.width;
        &self.screen.cells[y * w..(y + 1) * w]
    }
    /// Return the zero-based `(column, row)` of the cursor, or `None` if hidden.
    pub fn cursor(&self) -> Option<(usize, usize)> {
        let s = &self.screen;
        s.visible
            .then_some((s.cursor % s.width, s.cursor / s.width))
    }
}

impl Screen {
    fn mark(&mut self) {
        let y = self.cursor / self.width;
        let r = self.dirty.get_or_insert(y..y + 1);
        r.start = r.start.min(y);
        r.end = r.end.max(y + 1);
    }
    fn all(&mut self) {
        self.dirty = Some(0..self.cells.len() / self.width)
    }
    fn newline(&mut self) {
        self.mark();
        if self.cursor + self.width >= self.cells.len() {
            self.cells.copy_within(self.width.., 0);
            let start = self.cells.len() - self.width;
            self.cells[start..].fill(self.pen);
            self.all();
        } else {
            self.cursor += self.width;
        }
        self.pending_wrap = false;
    }
    fn move_to(&mut self, x: usize, y: usize) {
        self.mark();
        self.cursor = y.min(self.cells.len() / self.width - 1) * self.width + x.min(self.width - 1);
        self.pending_wrap = false;
        self.mark();
    }
}

impl Perform for Screen {
    fn print(&mut self, ch: char) {
        let n = ch.width().unwrap_or(1).min(self.width);
        if n == 0 {
            return;
        }
        if self.pending_wrap || self.cursor % self.width + n > self.width {
            self.cursor -= self.cursor % self.width;
            self.newline();
        }
        self.mark();
        self.cells[self.cursor] = Cell { ch, ..self.pen };
        if n == 2 {
            self.cells[self.cursor + 1] = Cell {
                ch: '\0',
                ..self.pen
            };
        }
        self.pending_wrap = (self.cursor + n).is_multiple_of(self.width);
        self.cursor += n - usize::from(self.pending_wrap);
    }
    fn execute(&mut self, byte: u8) {
        let (x, y) = (self.cursor % self.width, self.cursor / self.width);
        match byte {
            b'\r' => self.move_to(0, y),
            b'\n' | 11 | 12 => self.newline(),
            8 => self.move_to(x.saturating_sub(1), y),
            b'\t' => self.move_to((x / 8 + 1) * 8, y),
            _ => {}
        }
    }
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        let mut args = params.iter().map(|v| usize::from(v[0]));
        let a = args.next().unwrap_or(0);
        if intermediates == b"?" && matches!(action, 'h' | 'l') {
            let enable = action == 'h';
            match a {
                25 => self.visible = enable,
                1049 if enable && self.alternate.is_none() => {
                    let new = vec![BLANK; self.cells.len()];
                    self.alternate = Some((core::mem::replace(&mut self.cells, new), self.cursor));
                    self.cursor = 0;
                    self.all();
                }
                1049 if !enable => {
                    if let Some((cells, cursor)) = self.alternate.take() {
                        self.cells = cells;
                        self.cursor = cursor;
                        self.all()
                    }
                }
                _ => {}
            }
            self.pending_wrap = false;
            return;
        }
        if !intermediates.is_empty() {
            return;
        }
        let (x, y) = (self.cursor % self.width, self.cursor / self.width);
        let n = a.max(1);
        match action {
            'A' => self.move_to(x, y.saturating_sub(n)),
            'B' => self.move_to(x, y + n),
            'C' => self.move_to(x + n, y),
            'D' => self.move_to(x.saturating_sub(n), y),
            'G' => self.move_to(n - 1, y),
            'd' => self.move_to(x, n - 1),
            'H' | 'f' => self.move_to(args.next().unwrap_or(1).saturating_sub(1), n - 1),
            's' => self.saved = self.cursor,
            'u' => self.move_to(self.saved % self.width, self.saved / self.width),
            'K' | 'J' => {
                let (lo, hi) = if action == 'K' {
                    (y * self.width, (y + 1) * self.width)
                } else {
                    (0, self.cells.len())
                };
                match a {
                    0 => self.cells[self.cursor..hi].fill(self.pen),
                    1 => self.cells[lo..=self.cursor].fill(self.pen),
                    2 => self.cells[lo..hi].fill(self.pen),
                    _ => return,
                }
                self.all();
            }
            'm' => {
                for p in core::iter::once(a).chain(args) {
                    match p {
                        0 => self.pen = BLANK,
                        30..=37 => self.pen.fg = COLORS[p - 30],
                        40..=47 => self.pen.bg = COLORS[p - 40],
                        90..=97 => self.pen.fg = COLORS[p - 90 + 8],
                        100..=107 => self.pen.bg = COLORS[p - 100 + 8],
                        39 => self.pen.fg = BLANK.fg,
                        49 => self.pen.bg = BLANK.bg,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
