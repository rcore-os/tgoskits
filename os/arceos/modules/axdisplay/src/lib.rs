//! Screen output access through the GPU runtime's single device owner.

#![no_std]

pub use ax_graphics::{DisplayError, DisplayInfo, render::PixelFormat};

/// Result type for display operations, defaulting to unit on success.
pub type DisplayResult<T = ()> = Result<T, DisplayError>;

/// Whether the registered device has a CPU-mappable boot framebuffer.
pub fn has_display() -> bool {
    framebuffer_info().is_ok()
}

/// Returns the boot framebuffer geometry and size.
pub fn framebuffer_info() -> DisplayResult<DisplayInfo> {
    ax_graphics::boot_framebuffer_info()
}

/// Accesses framebuffer bytes while holding the GPU control lock.
///
/// # Safety
///
/// The caller must exclude every other CPU alias, including userspace mmap,
/// for the callback's duration, and wait for any GPU write completion first.
/// The callback must not retain the slice or re-enter GPU/display APIs.
pub unsafe fn with_framebuffer(access: &mut dyn FnMut(&mut [u8], DisplayInfo)) -> DisplayResult {
    // SAFETY: the caller follows the runtime's aliasing and DMA completion
    // prerequisites, and the callback is passed through unchanged.
    unsafe { ax_graphics::with_boot_framebuffer(access) }
}

/// Refresh the boot framebuffer if it is still active.
pub fn framebuffer_flush() -> DisplayResult {
    ax_graphics::update_boot_scanout(false)
}

/// Restore the boot framebuffer after a separate modeset.
pub fn framebuffer_restore_scanout() -> DisplayResult {
    ax_graphics::update_boot_scanout(true)
}
