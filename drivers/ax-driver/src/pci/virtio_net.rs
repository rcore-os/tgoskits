//! PCI resources retained from network probe until IRQ synchronization and
//! queue shutdown. Only the probe writes the queue selector or MSI-X mapping.

use alloc::{boxed::Box, format, sync::Arc, vec::Vec};

use ax_virtio_net::QueueNotifier;
use ax_virtio_pci::Pci;
use rd_net::{NetError, NetInterruptGate};
use rdrive::probe::{
    OnProbeError,
    pci::{EndpointRc, PciInfo},
};
use virtio_drivers::transport::DeviceType;

use super::{
    EndpointConfigAccess, PciIrqLease, VirtioPciIntxControl, probe, remember_taken_endpoint_config,
    take_virtio_pci_endpoint,
};
use crate::{
    BindingInfo, PciIrqRequirement, binding_info_from_pci, net::interrupts::NetMsix,
    virtio::net::Routing,
};

pub(crate) struct VirtioNetInterrupts {
    access: EndpointConfigAccess,
    info: PciInfo,
    bars: [Option<(u64, u64)>; 6],
    lease: Option<PciIrqLease>,
}

pub(crate) fn take_virtio_net_transport(
    endpoint: &mut EndpointRc,
    info: PciInfo,
) -> Result<(Pci, VirtioNetInterrupts), OnProbeError> {
    let bars = probe::probe_memory_bars(endpoint)?;
    probe::select_intx(endpoint)?;
    let (bdf, access) = take_virtio_pci_endpoint(endpoint, DeviceType::Network)?;
    // SAFETY: The matched function has been taken out of enumeration with DMA,
    // MSI and INTx disabled. Its original BARs were restored after sizing and
    // the owning device mappings outlive the last doorbell and ISR access.
    let transport = unsafe {
        Pci::new(
            DeviceType::Network,
            &access,
            bdf,
            bars,
            axklib::mmio::ioremap,
        )
    }
    .map_err(|err| OnProbeError::other(format!("VirtIO network PCI function {bdf}: {err}")))?;
    Ok((
        transport,
        VirtioNetInterrupts {
            access,
            info,
            bars,
            lease: None,
        },
    ))
}

impl VirtioNetInterrupts {
    /// Called after reset and feature selection but before enabling any queue.
    pub(crate) fn configure(
        &mut self,
        transport: &mut Pci,
        pairs: u16,
    ) -> Result<(Routing, Vec<QueueNotifier>), OnProbeError> {
        let end = pairs
            .checked_mul(2)
            .filter(|&n| n != 0)
            .ok_or_else(|| OnProbeError::other("invalid VirtIO queue count"))?;
        let mut notifiers: Vec<QueueNotifier> = Vec::with_capacity(usize::from(pairs));
        let mut bell = |index| {
            transport.doorbell(index).ok_or_else(|| {
                OnProbeError::other(format!("missing VirtIO doorbell for queue {index}"))
            })
        };
        for rx in (0..end).step_by(2) {
            let bells = [bell(rx)?, bell(rx + 1)?];
            notifiers.push(Box::new(move |queue| {
                debug_assert_eq!(queue / 2, rx / 2);
                bells[usize::from(queue % 2)].notify();
            }));
        }
        // No config handle has been published yet. In particular no raw lock
        // is held across allocation, mapping, or the MSI provider's calls.
        let endpoint = Arc::get_mut(&mut self.access.endpoint)
            .ok_or_else(|| OnProbeError::other("shared VirtIO PCI probe"))?
            .get_mut();
        let bar = |_: &pcie::Endpoint, slot: u8| {
            let (base, len) = self.bars[usize::from(slot)]?;
            Some(usize::try_from(base).ok()?..usize::try_from(base.checked_add(len)?).ok()?)
        };
        // Only data queues request interrupts. Retry with one shared vector
        // while all queues are disabled and the device cannot initiate DMA.
        let mut count = pairs;
        let routing = loop {
            match PciIrqLease::allocate_with_bar(endpoint, self.info, count, bar) {
                Ok(lease) => {
                    if !lease.vector_indices().into_iter().eq(0..count) {
                        return Err(OnProbeError::other("non-contiguous VirtIO MSI-X sources"));
                    }
                    let routing = if count == pairs {
                        Routing::PerPair
                    } else {
                        Routing::Shared
                    };
                    for queue in 0..end {
                        transport
                            .set_queue_vector(queue, if count == pairs { queue / 2 } else { 0 })
                            .map_err(|err| {
                                OnProbeError::other(format!(
                                    "VirtIO queue {queue} MSI-X mapping: {err}"
                                ))
                            })?;
                    }
                    self.lease = Some(lease);
                    break routing;
                }
                Err(err) => {
                    probe::select_intx(endpoint)?;
                    log::debug!(
                        "VirtIO network at {} cannot allocate {count} MSI-X vectors: {err}",
                        self.info.address
                    );
                    if count == 1 {
                        break Routing::Intx(
                            transport
                                .take_isr()
                                .ok_or_else(|| OnProbeError::other("missing VirtIO INTx ISR"))?,
                        );
                    }
                    count = 1;
                }
            }
        };
        if !probe::set_bus_master(endpoint, true) {
            return Err(OnProbeError::other(
                "VirtIO network bus mastering was refused",
            ));
        }
        Ok((routing, notifiers))
    }

    pub(crate) fn bind(self) -> Result<(Box<dyn NetInterruptGate>, BindingInfo), OnProbeError> {
        if let Some(lease) = self.lease {
            let binding = lease.binding_info();
            remember_taken_endpoint_config(&self.access);
            Ok((Box::new(NetMsix::new(lease, &binding)), binding))
        } else {
            let binding = binding_info_from_pci(self.info, PciIrqRequirement::Required)?;
            remember_taken_endpoint_config(&self.access);
            Ok((Box::new(VirtioPciIntxControl(self.access)), binding))
        }
    }
}

impl NetInterruptGate for VirtioPciIntxControl {
    fn enable(&mut self) -> Result<(), NetError> {
        self.set_enabled(true)
            .then_some(())
            .ok_or(NetError::IrqUnavailable)
    }

    fn disable(&mut self) -> Result<(), NetError> {
        self.set_enabled(false)
            .then_some(())
            .ok_or(NetError::IrqUnavailable)
    }
}
