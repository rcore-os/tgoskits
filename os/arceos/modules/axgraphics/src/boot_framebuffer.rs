//! CPU-side access to the retained boot framebuffer.

use alloc::sync::Arc;

use super::{
    Backing, BootPath, DisplayError, GpuRuntime, MappableBacking, PixelFormat, SharedFramebuffer,
    default_display, native_boot::BootMemory, notify_completions, service_pending,
};

/// Geometry of the boot framebuffer. No borrow or address escapes with this
/// metadata; use [`with_boot_framebuffer`] for CPU access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub fb_size: usize,
}

impl DisplayInfo {
    pub const fn line_length(&self) -> usize {
        self.stride
    }
}

fn boot_framebuffer(runtime: &GpuRuntime) -> Result<(DisplayInfo, &MappableBacking), DisplayError> {
    runtime.ensure_running()?;
    let framebuffer = runtime
        .default_scanout
        .as_ref()
        .and_then(|state| state.framebuffer.as_ref())
        .ok_or(DisplayError::NotAvailable)?;
    let mapping = runtime
        .default_mapping
        .as_deref()
        .ok_or(DisplayError::NotAvailable)?;
    let stride = framebuffer.stride as usize;
    let fb_size = stride
        .checked_mul(framebuffer.height as usize)
        .filter(|&size| size <= mapping.backing.len())
        .ok_or(DisplayError::InvalidState)?;
    Ok((
        DisplayInfo {
            width: framebuffer.width,
            height: framebuffer.height,
            stride,
            format: framebuffer.format,
            fb_size,
        },
        mapping,
    ))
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
    Ok(boot_framebuffer(&runtime)?.0)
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
    let mut runtime = owner.control.lock();
    let result = (|| {
        if let BootPath::Native {
            boot: Some(native),
            events,
        } = &runtime.boot_path
        {
            if events.lost {
                return Err(DisplayError::Io);
            }
            let info = native.info;
            let BootMemory::Exclusive(memory) = &native.memory else {
                return Err(DisplayError::Unsupported);
            };
            return memory
                .with_cpu_bytes(|bytes| access(&mut bytes[..info.fb_size], info))
                .map_err(|error| match error {
                    dma_api::DmaAccessError::Busy => DisplayError::Busy,
                    _ => DisplayError::Io,
                });
        }
        service_pending(&owner, &mut runtime)?;
        let (info, mapping) = boot_framebuffer(&runtime)?;
        // SAFETY: the caller excludes aliases and prior DMA writes. The
        // owner lock prevents any new device work during the CPU borrow.
        unsafe {
            mapping
                .backing
                .with_cpu_bytes(&mut |bytes| access(&mut bytes[..info.fb_size], info))?;
        }
        Ok(())
    })();
    drop(runtime);
    notify_completions();
    result
}

/// Retain boot framebuffer memory without exposing its scanout handle.
pub fn boot_framebuffer_mapping() -> Result<Arc<MappableBacking>, DisplayError> {
    let owner = default_display().ok_or(DisplayError::NotAvailable)?;
    let runtime = owner.control.lock();
    runtime.ensure_running()?;
    runtime
        .default_mapping
        .clone()
        .ok_or(DisplayError::NotAvailable)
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
