//! PCI resources retained from network probe until IRQ synchronization and
//! queue shutdown. Only the probe writes the queue selector or MSI-X mapping.

use alloc::{format, sync::Arc, vec::Vec};

use ax_virtio_pci::{Doorbell, Pci};
use pcie::CommandRegister;
use rd_net::NetDevice;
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
    BindingInfo, PciIrqRequirement, binding_info_from_pci,
    net::interrupts::{Interrupts, RoutedNic},
};

pub(crate) struct VirtioNetInterrupts {
    access: EndpointConfigAccess,
    info: PciInfo,
    bars: [Option<(u64, u64)>; 6],
    bells: Vec<[Doorbell; 2]>,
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
            bells: Vec::new(),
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
    ) -> Result<bool, OnProbeError> {
        if pairs == 0 || !self.bells.is_empty() {
            return Err(OnProbeError::other("invalid VirtIO queue configuration"));
        }
        let end = pairs
            .checked_mul(2)
            .ok_or_else(|| OnProbeError::other("too many VirtIO queues"))?;
        for rx in (0..end).step_by(2) {
            let mut bell = |index| {
                transport.doorbell(index).ok_or_else(|| {
                    OnProbeError::other(format!("missing VirtIO doorbell for queue {index}"))
                })
            };
            self.bells.push([bell(rx)?, bell(rx + 1)?]);
        }
        // No config handle has been published yet. In particular no raw lock
        // is held across allocation, mapping, or the MSI provider's calls.
        let endpoint = Arc::get_mut(&mut self.access.endpoint)
            .ok_or_else(|| OnProbeError::other("shared VirtIO PCI probe"))?
            .get_mut();
        if pairs > 1 {
            let bar = |_: &pcie::Endpoint, slot: u8| {
                let (base, len) = self.bars[usize::from(slot)]?;
                Some(usize::try_from(base).ok()?..usize::try_from(base.checked_add(len)?).ok()?)
            };
            match PciIrqLease::allocate_with_bar(endpoint, self.info, pairs, bar) {
                Ok(lease) => {
                    let indices = lease.vector_indices();
                    if !indices.iter().copied().eq(0..pairs) {
                        return Err(OnProbeError::other("non-contiguous VirtIO MSI-X sources"));
                    }
                    for queue in 0..end {
                        transport
                            .set_queue_vector(queue, queue / 2)
                            .map_err(|err| {
                                OnProbeError::other(format!(
                                    "VirtIO queue {queue} MSI-X mapping: {err}"
                                ))
                            })?;
                    }
                    self.lease = Some(lease);
                }
                Err(err) => {
                    // A wired line is a valid shared affinity domain. Verify
                    // that no MSI/MSI-X delivery survived a partial allocation.
                    probe::select_intx(endpoint)?;
                    log::info!(
                        "VirtIO network at {} shares INTx ({err})",
                        self.info.address
                    );
                }
            }
        }
        let command = endpoint.command() | CommandRegister::BUS_MASTER_ENABLE;
        endpoint.write(4, command.bits().into());
        if !endpoint
            .command()
            .contains(CommandRegister::BUS_MASTER_ENABLE)
        {
            return Err(OnProbeError::other(
                "VirtIO network bus mastering was refused",
            ));
        }
        Ok(self.lease.is_some())
    }

    pub(crate) fn notifier(&self, pair: u16) -> Option<impl Fn(u16) + Send + Sync + 'static> {
        let [rx, tx] = self.bells.get(usize::from(pair))?.clone();
        Some(move |queue| {
            debug_assert_eq!(queue / 2, pair);
            if queue % 2 == 0 {
                rx.notify()
            } else {
                tx.notify()
            }
        })
    }

    pub(crate) fn bind<D: NetDevice>(
        self,
        dev: D,
    ) -> Result<(RoutedNic<D>, BindingInfo), OnProbeError> {
        let (interrupts, binding) = if let Some(lease) = self.lease {
            let binding = lease.binding_info();
            let sources = binding
                .irq_sources()
                .iter()
                .map(|source| source.source_id)
                .collect();
            (Interrupts::Msix { lease, sources }, binding)
        } else {
            let binding = binding_info_from_pci(self.info, PciIrqRequirement::Required)?;
            (
                Interrupts::Intx(VirtioPciIntxControl(self.access.clone_for_handoff())),
                binding,
            )
        };
        remember_taken_endpoint_config(&self.access);
        Ok((RoutedNic { dev, interrupts }, binding))
    }
}
