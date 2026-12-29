//! CPU-side access to the retained boot framebuffer.

use alloc::sync::Arc;

use virtio_gpu::render::PixelFormat;

use super::{BootPath, DisplayError, SharedFramebuffer, default_display, native_boot::BootMemory};

/// Geometry of the boot framebuffer. No borrow or address escapes with this
/// metadata; use [`with_boot_framebuffer`] for CPU access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    /// Visible width of the scanout in pixels, the `xres` value a framebuffer
    /// client reads.
    pub width: u32,
    /// Visible height of the scanout in pixels, the `yres` value a framebuffer
    /// client reads.
    pub height: u32,
    /// Byte length of one scanline, the `line_length` value a framebuffer
    /// client reads. The scanout holds exactly `height` lines of this length.
    pub stride: usize,
    /// Pixel encoding of the memory the scanout reads; it fixes both the bytes
    /// per pixel and the channel bit positions for CPU writers.
    pub format: PixelFormat,
    /// Byte length of the framebuffer allocation CPU access may touch, which
    /// is `stride * height` for the boot image.
    pub fb_size: usize,
}

impl DisplayInfo {
    /// Byte length of one scanline. This is [`DisplayInfo::stride`] under the
    /// name framebuffer clients use for it.
    pub const fn line_length(&self) -> usize {
        self.stride
    }
}

/// Read the boot framebuffer geometry without exposing a device buffer handle.
pub fn boot_framebuffer_info() -> Result<DisplayInfo, DisplayError> {
    let owner = default_display().ok_or(DisplayError::NotAvailable)?;
    let runtime = owner.control.lock();
    if let BootPath::Native {
        boot: Some(native),
        events,
    } = &runtime.boot_path
    {
        return (!events.lost)
            .then_some(native.info)
            .ok_or(DisplayError::Io);
    }
    Err(DisplayError::NotAvailable)
}

/// Access the boot framebuffer under its owner lock, without using a
/// display-controller callback as a proxy for CPU access.
///
/// # Safety
///
/// The caller excludes other CPU aliases, including user mappings, and
/// guarantees any prior DMA writes have completed. The callback cannot
/// retain the slice or re-enter the owner.
pub unsafe fn with_boot_framebuffer(
    access: &mut dyn FnMut(&mut [u8], DisplayInfo),
) -> Result<(), DisplayError> {
    let owner = default_display().ok_or(DisplayError::NotAvailable)?;
    if super::GRAPHICS
        .writing
        .load(core::sync::atomic::Ordering::Acquire)
    {
        return Err(DisplayError::Busy);
    }
    let runtime = owner.control.lock();
    let BootPath::Native {
        boot: Some(boot),
        events,
    } = &runtime.boot_path
    else {
        return Err(DisplayError::NotAvailable);
    };
    if events.lost {
        return Err(DisplayError::Io);
    }
    if let BootMemory::Shared(cpu) = &boot.memory
        && runtime.dma.is_none()
    {
        use rdif_display::transaction::CpuImage;

        // The slice API predates shared scanout. Keep its exclusive borrow
        // local even if an application has retained a page mapping. Boot,
        // console and KMS clients use direct pixel access instead.
        let mut bytes = alloc::vec::Vec::new();
        bytes
            .try_reserve_exact(boot.info.fb_size)
            .map_err(|_| super::GpuError::OutOfMemory)?;
        for index in 0..boot.info.fb_size / 4 {
            bytes.extend_from_slice(&cpu.read_pixel(index).to_ne_bytes());
        }
        access(&mut bytes, boot.info);
        let mut target = BootPixels::shared(cpu, boot.info);
        for (index, pixel) in bytes.as_chunks::<4>().0.iter().enumerate() {
            target.write(index * 4, *pixel);
        }
        return Ok(());
    }
    let BootMemory::Exclusive(memory) = &boot.memory else {
        return Err(DisplayError::Unsupported);
    };
    memory
        .with_cpu_bytes(|bytes| access(&mut bytes[..boot.info.fb_size], boot.info))
        .map_err(|error| match error {
            dma_api::DmaAccessError::Busy => DisplayError::Busy,
            _ => DisplayError::Io,
        })
}

/// The mappable framebuffer selected by the boot display owner.
pub fn shared_boot_framebuffer() -> Option<Arc<SharedFramebuffer>> {
    let owner = default_display()?;
    if super::GRAPHICS
        .writing
        .load(core::sync::atomic::Ordering::Acquire)
    {
        return None;
    }
    let runtime = owner.control.lock();
    let BootPath::Native {
        boot: Some(boot),
        events,
    } = &runtime.boot_path
    else {
        return None;
    };
    if events.lost {
        return None;
    }
    match &boot.memory {
        BootMemory::Shared(shared) => Some(shared.clone()),
        BootMemory::Exclusive(_) => None,
    }
}

/// A scoped, write-only view of a boot image. No CPU address escapes.
pub struct BootPixels<'a> {
    storage: PixelStorage<'a>,
    info: DisplayInfo,
}

enum PixelStorage<'a> {
    Exclusive(&'a mut [u8]),
    Shared(&'a SharedFramebuffer),
}

impl<'a> BootPixels<'a> {
    pub(super) fn shared(storage: &'a SharedFramebuffer, info: DisplayInfo) -> Self {
        Self {
            storage: PixelStorage::Shared(storage),
            info,
        }
    }

    pub(super) fn exclusive(bytes: &'a mut [u8], info: DisplayInfo) -> Self {
        Self {
            storage: PixelStorage::Exclusive(bytes),
            info,
        }
    }

    /// Geometry of this view, independent of the registry.
    pub fn info(&self) -> DisplayInfo {
        self.info
    }

    /// Write one XRGB8888 pixel, ignoring offsets outside the image.
    pub fn write(&mut self, offset: usize, pixel: [u8; 4]) {
        if !offset.is_multiple_of(4)
            || offset
                .checked_add(4)
                .is_none_or(|end| end > self.info.fb_size)
        {
            return;
        }
        match &mut self.storage {
            PixelStorage::Exclusive(bytes) => bytes[offset..offset + 4].copy_from_slice(&pixel),
            PixelStorage::Shared(storage) => {
                // SAFETY: the page owner retains an aligned contiguous run covering
                // fb_size. The boot writer excludes other CPU aliases until release.
                // Coherent scanout may read the bytes, so never form a mutable slice.
                unsafe {
                    storage
                        .cpu_address()
                        .as_ptr()
                        .add(offset)
                        .cast::<u32>()
                        .write_volatile(u32::from_ne_bytes(pixel))
                };
            }
        }
    }
}

/// Exclusive admission to the boot image before application publication.
pub struct BootWriter {
    pub(super) retained: bool,
    pub(super) memory: BootMemory,
    pub(super) info: DisplayInfo,
}

impl BootMemory {
    pub(super) fn draw<R>(
        &self,
        info: DisplayInfo,
        draw: impl FnOnce(&mut BootPixels<'_>) -> R,
    ) -> Result<R, DisplayError> {
        match self {
            Self::Exclusive(mapping) => mapping
                .with_cpu_bytes(|bytes| draw(&mut BootPixels::exclusive(bytes, info)))
                .map_err(|_| DisplayError::Busy),
            Self::Shared(shared) => Ok(draw(&mut BootPixels::shared(shared, info))),
        }
    }
}

impl BootWriter {
    /// Complete one CPU update before submitting its refresh.
    pub fn paint(
        &mut self,
        draw: impl FnOnce(&mut BootPixels<'_>) -> Option<rdif_image::Rect>,
    ) -> Result<bool, DisplayError> {
        if self.retained {
            return Err(DisplayError::Busy);
        }
        boot_framebuffer_info()?;
        let damage = self.memory.draw(self.info, draw)?;
        let Some(rect) = damage else {
            return Ok(false);
        };
        // No CPU access remains while waiting for the transaction. An
        // unconfirmed transfer keeps admission closed even after task exit.
        let result =
            super::submit_boot_scanout(false, rdif_image::Damage::Regions(alloc::vec![rect]));
        self.retained = matches!(result, Err(DisplayError::Gpu(super::GpuError::TimedOut)));
        result.map(|()| true)
    }
}

impl Drop for BootWriter {
    fn drop(&mut self) {
        if self.retained {
            return;
        }
        super::GRAPHICS
            .writing
            .store(false, core::sync::atomic::Ordering::Release);
    }
}
