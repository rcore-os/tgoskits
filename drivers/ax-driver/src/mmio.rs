use core::ptr::NonNull;

use rdrive::probe::OnProbeError;

/// Maps the physical address range `[addr, addr + size)` into kernel MMIO
/// space.
///
/// `size` is measured in bytes. The returned pointer remains valid for the
/// lifetime of the kernel mapping.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the platform cannot map the requested range.
pub fn iomap(addr: usize, size: usize) -> Result<NonNull<u8>, OnProbeError> {
    axklib::mmio::ioremap_raw(addr.into(), size)
        .map_err(|err| OnProbeError::Other(alloc::format!("{err:?}").into()))
        .map(|mmio| mmio.as_nonnull_ptr())
}
