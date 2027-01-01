//! FDT registration for the portable VirtIO block controller.

use alloc::format;

use ax_virtio_transport::Device;
use rdrive::{PlatformDevice, probe::OnProbeError};

use crate::{
    binding_info_from_fdt,
    binding_resolver::{VirtioAddressing, bind_virtio_mmio_dma},
    block::PlatformDeviceBlock,
};

/// Registers a VirtIO MMIO block controller using its resolved requester.
///
/// # Safety
/// `device` must be the live block function described by `info`, and `platform`
/// must be the registration destination from the same probe. The caller
/// transfers the sole queue-programming access to this function, including
/// during shutdown.
pub unsafe fn register_fdt_transport(
    info: &rdrive::register::FdtInfo<'_>,
    platform: PlatformDevice,
    device: Device,
) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(info)?;
    if binding.irq().is_none() {
        return Err(OnProbeError::other("virtio-blk requires a wired IRQ"));
    }
    // The block frontend refuses ACCESS_PLATFORM. Modern queues use guest
    // physical addresses; the legacy PFN retains platform address limits.
    let addressing = if device.legacy() {
        VirtioAddressing::Platform
    } else {
        VirtioAddressing::GuestPhysical
    };
    let dma = bind_virtio_mmio_dma(info, addressing)?;
    // SAFETY: The caller transfers the unique function identified by this
    // probe, and the resolver bound DMA to that same requester and layout.
    let controller = unsafe { ax_virtio_blk::Block::new(device, dma) }
        .map_err(|error| OnProbeError::other(format!("virtio-blk initialization: {error:?}")))?;
    platform.register_block_with_info(controller, binding);
    Ok(())
}
