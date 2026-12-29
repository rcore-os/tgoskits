pub use ax_graphics::DisplayInfo as AxDisplayInfo;
pub use ax_graphics::DisplayError as AxDisplayError;

/// Gets the framebuffer information.
pub fn ax_framebuffer_info() -> Result<AxDisplayInfo, AxDisplayError> {
    ax_graphics::boot_framebuffer_info()
}

/// Flushes the framebuffer, i.e. show on the screen.
pub fn ax_framebuffer_flush() -> Result<(), AxDisplayError> {
    ax_graphics::update_boot_scanout(false)
}

/// Accesses framebuffer bytes only for the lifetime of this callback.
///
/// # Safety
///
/// Exclude concurrent CPU and userspace mmap access and wait for GPU writes.
pub unsafe fn ax_with_framebuffer(
    access: &mut dyn FnMut(&mut [u8], AxDisplayInfo),
) -> Result<(), AxDisplayError> {
    unsafe { ax_graphics::with_boot_framebuffer(access) }
}
