//! Fixed-mode scanout. The platform owns the mapping and cache policy.
#![no_std]

extern crate alloc;
mod controller;
pub use controller::FixedOutput;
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

    /// Copy changed pixels from a tightly packed XRGB8888 shadow. The source
    /// callback receives a pixel index. Reject invalid regions before writing.
    pub fn blit(&mut self, rect: Rect, mut read: impl FnMut(usize) -> u32) -> bool {
        let Some(end) = rect.end() else { return false };
        let size = self.layout.size();
        if rect.origin.x < 0
            || rect.origin.y < 0
            || end.x as u32 > size.width
            || end.y as u32 > size.height
        {
            return false;
        }
        for y in rect.origin.y as usize..end.y as usize {
            let row = self.base + y * self.layout.stride();
            for x in rect.origin.x as usize..end.x as usize {
                let pixel =
                    ax_raster::pack(self.layout.format(), read(y * size.width as usize + x));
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
        true
    }
}
