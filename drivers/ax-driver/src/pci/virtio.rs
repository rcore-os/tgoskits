//! PCI enumeration and command ownership for the portable VirtIO transport.

use alloc::{format, sync::Arc};

use ax_sync::RawSpinLock;
use ax_virtio_transport::{Device, DeviceType, pci};
use heapless::Vec;
use pcie::{Bar, CommandRegister};
use rdrive::probe::{
    OnProbeError,
    pci::{Endpoint, EndpointRc, PciAddress},
};

use super::raw_lock;

const COMMAND: u16 = 0x04;
const MAX_CAPTURED: usize = 16;

static CAPTURED: RawSpinLock<Vec<CapturedEndpoint, MAX_CAPTURED>> = RawSpinLock::new(Vec::new());

/// Takes a modern VirtIO PCI transport without enabling INTx delivery.
///
/// The consumer must have resolved direct coherent DMA before calling, and
/// must install its interrupt action before unmasking this function.
pub fn take_virtio_transport_masked(
    endpoint: &mut EndpointRc,
    expected: DeviceType,
) -> Result<Device, OnProbeError> {
    let (_, device, ()) =
        open_virtio_endpoint(endpoint, expected, DmaPolicy::RequireDirect, |_, _| ())?;
    Ok(device)
}

#[cfg(feature = "virtio-input")]
pub(crate) fn take_virtio_input_transport(
    endpoint: &mut EndpointRc,
) -> Result<(Device, VirtioPciIntxControl), OnProbeError> {
    let (address, device, ()) = open_virtio_endpoint(
        endpoint,
        DeviceType::Input,
        DmaPolicy::RequireDirect,
        |_, _| (),
    )?;
    Ok((device, virtio_intx_control(address)?))
}

#[cfg(feature = "virtio-net")]
pub(crate) fn take_virtio_net_transport(endpoint: &mut EndpointRc) -> Result<Device, OnProbeError> {
    let (_, device, ()) = open_virtio_endpoint(
        endpoint,
        DeviceType::Network,
        DmaPolicy::NegotiateAccessPlatform,
        |_, _| (),
    )?;
    Ok(device)
}

/// A virtio device shared-memory region (e.g. a GPU hostmem aperture).
#[cfg(feature = "virtio-gpu-base")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioShmRegion {
    /// Guest-physical base address.
    pub phys: u64,
    /// Size in bytes.
    pub length: u64,
}

#[cfg(feature = "virtio-gpu-base")]
pub(crate) struct TakenVirtioGpu {
    pub transport: Device,
    pub shm: Option<VirtioShmRegion>,
    pub intx: VirtioPciIntxControl,
}

#[cfg(feature = "virtio-gpu-base")]
pub(crate) fn take_virtio_gpu_transport(
    endpoint: &mut EndpointRc,
) -> Result<TakenVirtioGpu, OnProbeError> {
    const HOST_VISIBLE: u8 = 1;
    let (address, transport, shm) = open_virtio_endpoint(
        endpoint,
        DeviceType::GPU,
        DmaPolicy::RequireDirect,
        |caps, bars| {
            caps.shared_memory(bars, HOST_VISIBLE)
                .map(|(phys, length)| VirtioShmRegion { phys, length })
        },
    )?;
    Ok(TakenVirtioGpu {
        transport,
        shm,
        intx: virtio_intx_control(address)?,
    })
}

#[derive(PartialEq, Eq)]
enum DmaPolicy {
    RequireDirect,
    // This frontend selects the DMA domain after feature negotiation.
    #[cfg(feature = "virtio-net")]
    NegotiateAccessPlatform,
}

fn open_virtio_endpoint<T>(
    endpoint: &mut EndpointRc,
    expected: DeviceType,
    dma_policy: DmaPolicy,
    inspect: impl FnOnce(&pci::Capabilities, &pci::MemoryBars) -> T,
) -> Result<(PciAddress, Device, T), OnProbeError> {
    if virtio_endpoint_type(endpoint) != Some(expected) {
        return Err(OnProbeError::NotMatch);
    }
    let address = endpoint.address();
    if dma_policy == DmaPolicy::RequireDirect
        && rdrive::probe::pci::bound_iommu_domain(address).is_some()
    {
        return Err(OnProbeError::Unsupported(
            "this VirtIO PCI device requires direct DMA",
        ));
    }
    if !(1..=4).contains(&endpoint.interrupt_pin()) {
        return Err(OnProbeError::Unsupported(
            "VirtIO PCI requires a valid INTx pin",
        ));
    }

    let decode = CommandRegister::IO_ENABLE | CommandRegister::MEMORY_ENABLE;
    let dma = CommandRegister::BUS_MASTER_ENABLE;
    let masked = CommandRegister::INTERRUPT_DISABLE;
    // BAR sizing writes config space; disable decoding and DMA first.
    set_command(endpoint, masked, decode | dma)?;
    let caps = pci::Capabilities::read(|offset| endpoint.read(offset))
        .map_err(|error| pci_error(address, "read capabilities", error))?;
    let bars = memory_bars(endpoint);
    set_command(
        endpoint,
        masked | CommandRegister::MEMORY_ENABLE,
        CommandRegister::IO_ENABLE | dma,
    )?;
    // SAFETY: The PCI probe owns the matched endpoint, decoding and INTx
    // mask were confirmed, DMA is disabled and the mapper uses device memory.
    let mut device = unsafe { pci::probe(expected, &caps, &bars, axklib::mmio::ioremap) }
        .map_err(|error| pci_error(address, "map registers", error))?;
    // A firmware-configured queue must not regain DMA when command is updated.
    device
        .reset()
        .map_err(|error| pci_error(address, "reset", error))?;
    // Inspect the same capability and BAR snapshots before command handoff.
    let extra = inspect(&caps, &bars);
    capture_endpoint(endpoint, address)?;
    Ok((address, device, extra))
}

/// The retained PCI function control for delivery on a shared INTx line.
///
/// This is independent of device registers and must stay in the task/adapter
/// path, not in a hard IRQ callback. Dropping it masks only this function.
pub struct VirtioPciIntxControl(Arc<RawSpinLock<Endpoint>>);

/// Takes a captured function's native INTx control once.
/// Call after taking the VirtIO transport, before installing its action.
pub fn virtio_intx_control(address: PciAddress) -> Result<VirtioPciIntxControl, OnProbeError> {
    let mut captured = raw_lock(&CAPTURED);
    let entry = captured
        .iter_mut()
        .find(|entry| entry.address == address && !entry.control_taken)
        .ok_or(OnProbeError::NotMatch)?;
    entry.control_taken = true;
    Ok(VirtioPciIntxControl(entry.endpoint.clone()))
}

pub(crate) fn virtio_endpoint_type(endpoint: &Endpoint) -> Option<DeviceType> {
    pci::device_type(
        endpoint.vendor_id(),
        endpoint.device_id(),
        endpoint.subsystem_id(),
    )
}

fn pci_error(
    address: PciAddress,
    operation: &str,
    error: ax_virtio_transport::Error,
) -> OnProbeError {
    OnProbeError::other(format!(
        "VirtIO PCI {address}: could not {operation}: {error:?}"
    ))
}

fn memory_bars(endpoint: &Endpoint) -> pci::MemoryBars {
    endpoint.bars().map(|bar| match bar {
        Some(Bar::Memory32 { address, size, .. }) => Some((address.into(), size.into())),
        Some(Bar::Memory64 { address, size, .. }) => Some((address, size)),
        _ => None,
    })
}

fn capture_endpoint(endpoint: &mut EndpointRc, address: PciAddress) -> Result<(), OnProbeError> {
    let mut captured = raw_lock(&CAPTURED);
    if captured.is_full() || captured.iter().any(|entry| entry.address == address) {
        return Err(OnProbeError::other(format!(
            "cannot capture VirtIO PCI {address} interrupt control",
        )));
    }
    if let Err(error) = set_command(
        endpoint,
        CommandRegister::BUS_MASTER_ENABLE
            | CommandRegister::MEMORY_ENABLE
            | CommandRegister::INTERRUPT_DISABLE,
        CommandRegister::IO_ENABLE,
    ) {
        if let Err(rollback) = set_command(
            endpoint,
            CommandRegister::INTERRUPT_DISABLE,
            CommandRegister::BUS_MASTER_ENABLE,
        ) {
            log::error!("VirtIO PCI {address}: could not restore masked command: {rollback}");
        }
        return Err(error);
    }
    let entry = CapturedEndpoint {
        address,
        endpoint: Arc::new(RawSpinLock::new_initialized(endpoint.take())),
        control_taken: false,
    };
    // The capacity was checked above while holding the same lock.
    assert!(captured.push(entry).is_ok());
    Ok(())
}

pub(super) fn update_captured_command(
    address: PciAddress,
    update: impl FnOnce(CommandRegister) -> CommandRegister,
) -> Result<(), OnProbeError> {
    let endpoint = {
        let captured = raw_lock(&CAPTURED);
        captured
            .iter()
            .find(|entry| entry.address == address)
            .ok_or(OnProbeError::NotMatch)?
            .endpoint
            .clone()
    };
    let endpoint = raw_lock(&endpoint);
    let old = CommandRegister::from_bits_retain(endpoint.read(COMMAND) as u16);
    let new = update(old);
    set_command(&endpoint, new - old, old - new)
}

impl Drop for VirtioPciIntxControl {
    fn drop(&mut self) {
        self.disable();
    }
}

impl VirtioPciIntxControl {
    #[cfg(any(feature = "virtio-input", feature = "virtio-gpu-base"))]
    pub(crate) fn enable(&mut self) {
        if let Err(error) = self.set_masked(false) {
            log::error!("VirtIO PCI INTx unmask failed: {error}");
        }
    }

    pub(crate) fn disable(&mut self) {
        if let Err(error) = self.set_masked(true) {
            log::error!("VirtIO PCI INTx mask failed: {error}");
        }
    }

    /// Changes INTx delivery and confirms the command bit, preserving other
    /// command bits. Only unmask after the OS has enabled its IRQ action.
    pub fn set_masked(&mut self, masked: bool) -> Result<(), OnProbeError> {
        let bit = CommandRegister::INTERRUPT_DISABLE;
        let (set, clear) = if masked {
            (bit, CommandRegister::empty())
        } else {
            (CommandRegister::empty(), bit)
        };
        set_command(&raw_lock(&self.0), set, clear)
    }
}

fn set_command(
    endpoint: &Endpoint,
    set: CommandRegister,
    clear: CommandRegister,
) -> Result<(), OnProbeError> {
    let before = endpoint.read(COMMAND);
    if before == u32::MAX {
        return Err(OnProbeError::other(format!(
            "PCI {} is unavailable",
            endpoint.address()
        )));
    }
    let after = command_word(before, set, clear);
    endpoint.write(COMMAND, after);
    let observed = endpoint.read(COMMAND);
    let readback = CommandRegister::from_bits_retain(observed as u16);
    if observed == u32::MAX || !readback.contains(set) || readback.intersects(clear) {
        return Err(OnProbeError::other(format!(
            "PCI {} command update did not take effect: {readback:?}",
            endpoint.address(),
        )));
    }
    Ok(())
}

fn command_word(before: u32, set: CommandRegister, clear: CommandRegister) -> u32 {
    // The upper half is PCI Status and includes write-one-to-clear bits.
    u32::from((before as u16 | set.bits()) & !clear.bits())
}

struct CapturedEndpoint {
    address: PciAddress,
    endpoint: Arc<RawSpinLock<Endpoint>>,
    control_taken: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_mask_write_preserves_unrelated_command_and_does_not_ack_pci_status() {
        let command = CommandRegister::MEMORY_ENABLE | CommandRegister::BUS_MASTER_ENABLE;
        let before = 0xf900_0000 | u32::from(command.bits()) | 0x8000;
        let masked = command_word(
            before,
            CommandRegister::INTERRUPT_DISABLE,
            CommandRegister::empty(),
        );
        assert_eq!(
            masked,
            0x8000 | u32::from((command | CommandRegister::INTERRUPT_DISABLE).bits())
        );
        let unmasked = command_word(
            masked,
            CommandRegister::empty(),
            CommandRegister::INTERRUPT_DISABLE,
        );
        assert_eq!(unmasked, before & 0xffff);
    }
}
