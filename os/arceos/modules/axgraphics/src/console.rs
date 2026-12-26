//! The private text image never backs a framebuffer mapping.
use core::sync::atomic::Ordering;

use super::{
    BootPath, BootPixels, DisplayError, DisplayInfo, GRAPHICS, default_display,
    native_boot::BootMemory,
};

/// Ask the next text update to bind the private image. No GPU waits here.
pub fn request_console() {
    if let Some(graphics) = GRAPHICS.get()
        && graphics.leased.load(Ordering::Acquire)
    {
        graphics.restore.store(true, Ordering::Release);
    }
}

/// A single CPU writer for the private scanout, independent of DRM master.
pub struct ConsoleLease {
    memory: BootMemory,
    info: DisplayInfo,
    retained: bool,
}

impl ConsoleLease {
    /// Called by application policy after the startup writer has joined.
    pub fn acquire() -> Result<Self, DisplayError> {
        let owner = default_display().ok_or(DisplayError::NotAvailable)?;
        let runtime = owner.control.lock();
        let BootPath::Native {
            boot: Some(boot),
            events,
        } = &runtime.boot_path
        else {
            return Err(DisplayError::NotAvailable);
        };
        let console = boot.console.as_ref().ok_or(DisplayError::NotAvailable)?;
        if events.lost
            || GRAPHICS.writing.load(Ordering::Acquire)
            || GRAPHICS.leased.swap(true, Ordering::AcqRel)
        {
            return Err(DisplayError::Busy);
        }
        request_console();
        Ok(Self {
            memory: console.memory.clone(),
            info: console.info,
            retained: false,
        })
    }

    pub fn info(&self) -> DisplayInfo {
        self.info
    }

    /// Follow the actual primary plane, including failed or pending flips.
    pub fn visible() -> bool {
        let Some(owner) = default_display() else {
            return false;
        };
        let mut runtime = owner.control.lock();
        let super::GpuRuntime {
            device, boot_path, ..
        } = &mut *runtime;
        let BootPath::Native {
            boot: Some(boot),
            events,
        } = boot_path
        else {
            return false;
        };
        !events.lost
            && boot
                .console
                .as_ref()
                .is_some_and(|c| device.native_display().is_some_and(|d| c.visible(d)))
    }

    /// Repaint on a requested rebind even if the text grid is unchanged.
    pub fn needs_restore(&self) -> bool {
        GRAPHICS.restore.load(Ordering::Acquire)
    }

    pub fn paint(&mut self, draw: impl FnOnce(&mut BootPixels<'_>)) -> Result<(), DisplayError> {
        self.paint_damage(rdif_image::Damage::Full, draw)
    }

    /// Refresh only the rows redrawn by the text renderer.
    pub fn paint_damage(
        &mut self,
        damage: rdif_image::Damage,
        draw: impl FnOnce(&mut BootPixels<'_>),
    ) -> Result<(), DisplayError> {
        if self.retained {
            return Err(DisplayError::Busy);
        }
        self.memory.draw(self.info, draw)?;
        let result = super::submit_scanout(true, false, damage);
        self.retained = matches!(result, Err(DisplayError::Gpu(super::GpuError::TimedOut)));
        result
    }
}

impl Drop for ConsoleLease {
    fn drop(&mut self) {
        if !self.retained {
            GRAPHICS.leased.store(false, Ordering::Release);
        }
    }
}
