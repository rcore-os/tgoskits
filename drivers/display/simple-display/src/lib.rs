//! Fixed-mode scanout. The platform owns the mapping and cache policy.
#![no_std]

extern crate alloc;
mod controller;
pub use controller::{CursorUpdate, FixedOutput, Presentation, Presenter, Source};
pub use rdif_image_core::{FourCc, Point, Rect, Scanout};

/// The only writer to a mapped aperture. No device DMA or IRQ is involved.
pub struct SimpleDisplay {
    base: usize,
    layout: Scanout,
}

impl SimpleDisplay {
    /// # Safety
    /// The caller transfers exclusive write access to a permanent writable
    /// mapping of at least layout.len_bytes() bytes. The scanout may read it
    /// asynchronously. The platform must allow naturally aligned pixel stores
    /// from any CPU, and keep the controller and its aperture stable.
    pub unsafe fn new(base: usize, layout: Scanout) -> Option<Self> {
        let alignment = if layout.format() == FourCc::RGB565 {
            2
        } else {
            4
        };
        base.checked_add(layout.len_bytes())?;
        (base != 0 && base.is_multiple_of(alignment)).then_some(Self { base, layout })
    }

    /// Fixed output format and pitch supplied by the bootloader.
    pub fn layout(&self) -> Scanout {
        self.layout
    }

    // The controller validates all source and destination rectangles before
    // the first store. Both surfaces use the same pixel coordinates.
    fn blit(&mut self, source: rdif_blit::Surface<Option<&controller::View>>) {
        let rect = source.rect;
        let end = rect.end().expect("validated damage");
        for y in rect.origin.y as usize..end.y as usize {
            let row = self.base + y * self.layout.stride();
            for x in rect.origin.x as usize..end.x as usize {
                let color = source.image.map_or(0, |image| image.read(x, y));
                let pixel = ax_raster::pack(self.layout.format(), color);
                // SAFETY: the validated rectangle fits Scanout, whose pitch
                // covers all visible pixels and preserves natural alignment.
                // The constructor retains exclusive access to every row.
                unsafe {
                    if self.layout.format() == FourCc::RGB565 {
                        (row as *mut u16).add(x).write_volatile(pixel as u16);
                    } else {
                        (row as *mut u32).add(x).write_volatile(pixel);
                    }
                }
            }
        }
    }
}
