//! The fixed display owner drives both the CSF queue and VOP page flips.
//! AS1 reads validated linear image data only. Code, descriptors and
//! both VOP scanout destinations remain private to the display owner.

mod cursor;

use alloc::boxed::Box;
use core::time::Duration;

use axklib::time::{busy_wait, monotonic_nanos};
use rdif_display::transaction::DisplayError;
use rk3588_hdmi::Primary;
use simple_display::{FourCc, Presentation, Presenter, Rect, Scanout, Source};

use super::{DEVICE, MODE};
use crate::display::sealed_aperture;

const ORIGINAL: u32 = 0x3000_0000;

struct Display {
    cursor: Option<cursor::Cursor>,
    plane: Primary,
    active: bool,
    direct: bool,
    frames: u64,
    pixels: u64,
}

/// # Safety
/// The caller owns a sealed, permanent boot display with an initialized
/// aperture. This owner remains the sole writer of the selected VOP plane.
pub(crate) unsafe fn attach(layout: Scanout) -> Option<Box<dyn Presenter>> {
    let size = layout.size();
    let base = ORIGINAL as usize;
    if layout.format() != FourCc::XRGB8888
        || !matches!((size.width, size.height), (1920, 1080) | (1200, 1920))
        || layout.stride() != size.width as usize * 4
        || !sealed_aperture(base..base + layout.len_bytes())
    {
        return None;
    }
    let fdt = rdrive::with_fdt(Clone::clone)?;
    let vop = fdt.get_by_path("/vop@fdd90000")?;
    if fdt
        .get_by_path("/")?
        .as_node()
        .get_property("model")?
        .as_str()?
        != "Rockchip RK3588 SE3588 Board"
        || vop.as_node().get_property("compatible")?.as_str()? != "rockchip,rk3588-vop"
        || !vop
            .as_node()
            .get_property("reg")?
            .get_u32_iter()
            .take(4)
            .eq([0, 0xfdd9_0000, 0, 0x4200])
    {
        return None;
    }
    let regs = axklib::mmio::ioremap_raw(0xfdd9_0000usize.into(), 0x2000).ok()?;
    // SAFETY: The boot handoff owns the powered controller. This permanent
    // mapping and the sealed scanout match the verified SE3588 resources.
    let mut plane = unsafe {
        Primary::claim(regs, size.width, size.height, ORIGINAL, |us| {
            busy_wait(Duration::from_micros(u64::from(us)));
        })
    }
    .map_err(|e| log::warn!("SE3588 Mali primary unavailable: {e:?}"))
    .ok()?;
    let native = fdt
        .get_by_path("/chosen/framebuffer@30000000")
        .and_then(|node| {
            node.as_node()
                .get_property("starry,hdmi0-native")?
                .get_u32()
        })
        == Some(1);
    let cursor = if native && size.width == 1920 {
        // SAFETY: the native HDMI route previously validated the PMU,
        // the sealed physical aperture and exclusive VP0 ownership.
        unsafe { cursor::Cursor::bind(&mut plane) }
    } else {
        None
    };
    let size = mali_csf::Geometry::new(size.width as usize, size.height as usize)?;
    MODE.call_once(|| size);
    Some(Box::new(Display {
        cursor,
        plane,
        active: false,
        direct: false,
        frames: 0,
        pixels: 0,
    }))
}

impl Display {
    fn restore(&mut self) -> Result<(), DisplayError> {
        if self.active {
            self.plane.restore().map_err(|_| DisplayError::DeviceLost)?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            cursor.shutdown(&mut self.plane);
        }
        if self.restore().is_ok()
            && let Some(device) = DEVICE.get()
            && let Some(renderer) = device.lock().take()
        {
            // SAFETY: The original base has latched or the GPU output was
            // never attached. This owner has no concurrent plane or stream
            // user. The renderer pins DMA if the GPU cannot be reset.
            if let Err(error) = unsafe { renderer.shutdown(|| busy_wait(Duration::from_millis(1))) }
            {
                log::warn!("SE3588 Mali shutdown failed: {error:?}");
            }
        }
    }
}

impl Presenter for Display {
    fn cursor_size(&self) -> Option<rdif_display::transaction::Size> {
        self.cursor.as_ref().map(|_| cursor::SIZE)
    }

    fn cursor(&mut self, update: simple_display::CursorUpdate<'_>) -> Result<(), DisplayError> {
        self.cursor
            .as_mut()
            .ok_or(DisplayError::Unsupported)?
            .update(&mut self.plane, update)
    }

    fn present(
        &mut self,
        source: Option<Source<'_>>,
        damage: &[Rect],
    ) -> Result<Presentation, DisplayError> {
        let Some(device) = DEVICE.get() else {
            return Ok(Presentation::Cpu);
        };
        let mut owner = device.lock();
        let Some(renderer) = owner.as_mut() else {
            return Ok(Presentation::Cpu);
        };
        let size = renderer.geometry();
        let width = size.width();
        let height = size.height();
        let mapping = source
            .as_ref()
            .filter(|s| s.offset == 0 && s.pitch == width)
            .and_then(|s| s.image.dma_read_view());
        // Rebuild the CPU staging copy after any directly presented image.
        let rebuild = !self.active || self.direct != mapping.is_some();
        let mut rows = height..0;
        if !rebuild {
            for r in damage {
                if r.size.width != 0 && r.size.height != 0 {
                    let y = r.origin.y as usize;
                    rows.start = rows.start.min(y);
                    rows.end = rows.end.max(y + r.size.height as usize);
                }
            }
            if rows.is_empty() {
                return Ok(Presentation::Presented);
            }
        } else {
            // The alternate image contains diagnostic pixels until the first
            // complete upload. Never present a partial first frame.
            rows = 0..height;
        }
        // The previous front cannot be rendered into until VOP2 has latched
        // its replacement. Both DMA allocations stay pinned on any failure.
        let queued = monotonic_nanos();
        if let Err(error) = self.plane.retire() {
            log::warn!("SE3588 Mali scanout failed: {error:?}");
            self.restore()?;
            return Ok(Presentation::Fallback);
        }
        let first = !self.active;
        let start = monotonic_nanos();
        let mut submitted = start;
        let result = if let Some(mapping) = mapping {
            renderer.render_dma(rows, mapping, || busy_wait(Duration::from_micros(50)))
        } else {
            renderer.render(
                rows.clone(),
                |pixels| {
                    if let Some(src) = source {
                        let mut copy = |x: usize, y: usize, len: usize| {
                            let off = (y - rows.start) * width + x;
                            src.image.read_pixels(
                                src.offset + y * src.pitch + x,
                                &mut pixels[off..off + len],
                            );
                        };
                        if rebuild {
                            for y in 0..height {
                                copy(0, y, width);
                            }
                        } else {
                            for rect in damage {
                                if rect.size.width == 0 || rect.size.height == 0 {
                                    continue;
                                }
                                let y = rect.origin.y as usize;
                                for line in y..y + rect.size.height as usize {
                                    copy(rect.origin.x as usize, line, rect.size.width as usize);
                                }
                            }
                        }
                    } else {
                        pixels.fill(0);
                    }
                    submitted = monotonic_nanos();
                },
                || busy_wait(Duration::from_micros(200)),
            )
        };
        drop(owner);
        let done = monotonic_nanos();
        let (address, dispatched) = match result {
            Ok((bus, count)) => match u32::try_from(bus.as_u64()) {
                Ok(address) => (address, count),
                Err(_) => {
                    log::warn!("SE3588 Mali output outside VOP address range");
                    self.restore()?;
                    return Ok(Presentation::Fallback);
                }
            },
            Err(error) => {
                log::warn!("SE3588 Mali frame failed: {error:#x?}");
                self.restore()?;
                return Ok(Presentation::Fallback);
            }
        };
        if mapping.is_some() && !self.direct {
            log::info!("SE3588 Mali GBM direct read {width}x{height}");
        }
        self.direct = mapping.is_some();
        self.active = true;
        // SAFETY: The board binds Mali and VOP2 to the same physical bus.
        // Both full-sized linear images are owned by the renderer below
        // 4 GiB. The shader and cache flush have completed. VOP2 retirement
        // above precedes all reuse and both images stay pinned on timeout.
        if let Err(error) = unsafe { self.plane.present(address) } {
            log::warn!("SE3588 Mali scanout failed: {error:?}");
            self.restore()?;
            return Ok(Presentation::Fallback);
        }
        if first {
            if let Err(error) = self.plane.retire() {
                log::warn!("SE3588 Mali scanout failed: {error:?}");
                self.restore()?;
                return Ok(Presentation::Fallback);
            }
            log::info!("SE3588 Mali-G610 VOP2 primary active {width}x{height} buffers=2");
        }
        self.frames += 1;
        self.pixels += (dispatched * width) as u64;
        if self.frames.is_power_of_two() {
            log::info!(
                "SE3588 Mali display frames={} pixels={} rows={} stage_us={} gpu_us={} \
                 retire_us={} direct={}",
                self.frames,
                self.pixels,
                dispatched,
                submitted.saturating_sub(start) / 1000,
                done.saturating_sub(submitted) / 1000,
                start.saturating_sub(queued) / 1000,
                self.direct
            );
        }
        Ok(Presentation::Presented)
    }
}
