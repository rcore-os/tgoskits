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

/// The mappable framebuffer selected by a native display owner.
pub fn shared_boot_framebuffer() -> Option<Arc<SharedFramebuffer>> {
    let owner = default_display()?;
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
