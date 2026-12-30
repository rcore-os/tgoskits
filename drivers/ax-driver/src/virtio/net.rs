//! VirtIO network probe, IRQ and owner adapters.
extern crate alloc;
use alloc::{boxed::Box, format, sync::Arc, vec, vec::Vec};

use ax_virtio_net::{Device, Negotiated, QueueInterrupt, QueueNotifier, QueuePair, Registers};
use ax_virtio_pci::PciIsr;
use dma_api::DeviceDma;
use rd_net::{
    FixedNetControl, NetDevice, NetDeviceInfo, NetDeviceParts, NetError, NetHardIrqEndpoint,
    NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot, NetIrqSourceId, NetPollGroupId,
    NetPollGroupParts,
};
use rdrive::{DriverGeneric, PlatformDevice, probe::OnProbeError};
use virtio_drivers::transport::Transport;

use super::RegisterGate;
use crate::{binding_info_from_fdt, net::register_net};

const IRQ_SOURCE0: NetIrqSourceId = NetIrqSourceId::new(0);

crate::model_register!(
    name: "VirtIO Net",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci { on_probe: probe_pci }],
);

fn probe_pci(mut probe: rdrive::probe::pci::ProbePci<'_>) -> Result<(), OnProbeError> {
    use virtio_drivers::transport::DeviceType;
    if crate::pci::virtio_endpoint_type(probe.endpoint()) != Some(DeviceType::Network) {
        return Err(OnProbeError::NotMatch);
    }
    let info = probe.info();
    let (transport, mut interrupts) =
        crate::pci::take_virtio_net_transport(probe.endpoint_mut(), info)?;
    let (net, dma) = VirtioNet::new(
        transport,
        |platform| {
            if platform {
                return crate::pci::device_dma(&probe, u64::MAX);
            }
            if info.iommu.is_some() || !info.dma_coherent {
                return Err(OnProbeError::other(
                    "virtio-net requires coherent guest RAM without ACCESS_PLATFORM",
                ));
            }
            super::bind_guest_dma("virtio-net")
        },
        |transport, pairs| {
            let dedicated = interrupts.configure(transport, pairs)?;
            let notifiers = (0..pairs)
                .map(|id| {
                    interrupts
                        .notifier(id)
                        .map(|notify| Box::new(notify) as QueueNotifier)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| OnProbeError::other("missing VirtIO network queue notifier"))?;
            let isr = if dedicated {
                None
            } else {
                Some(
                    transport
                        .take_isr()
                        .ok_or_else(|| OnProbeError::other("missing VirtIO INTx ISR"))?,
                )
            };
            Ok(Routing {
                dedicated,
                isr,
                notifiers,
            })
        },
    )?;
    let (gate, binding) = interrupts.bind()?;
    register_net(
        probe.into_platform_device(),
        "virtio-net",
        net,
        dma,
        binding,
        Some(Box::new(gate)),
    )
}

/// Registers a VirtIO network transport discovered from an FDT node.
///
/// The FDT node supplies the interrupt binding and the DMA addressing, which
/// the shared VirtIO MMIO resolver turns into the requester the device uses.
/// At least one wired IRQ source is required.
///
/// # Errors
///
/// Returns [`OnProbeError`] if the network device cannot be initialized, the
/// FDT interrupt binding cannot be resolved, or the DMA binding is refused.
pub(super) fn register_fdt_transport<T: Transport + Send + 'static>(
    info: &rdrive::register::FdtInfo<'_>,
    plat_dev: PlatformDevice,
    transport: T,
) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(info)?;
    if binding.irq_sources().is_empty() {
        return Err(OnProbeError::other("virtio-net requires a wired IRQ"));
    }
    use crate::binding_resolver::{VirtioAddressing, bind_virtio_mmio_dma};
    let legacy = transport.requires_legacy_layout();
    let (net, dma) = VirtioNet::new(
        transport,
        |platform| {
            let addressing = if platform || legacy {
                VirtioAddressing::Platform
            } else {
                VirtioAddressing::GuestPhysical
            };
            bind_virtio_mmio_dma(info, addressing)
        },
        |_, _| Ok(Routing::default()),
    )?;
    register_net(plat_dev, "virtio-net", net, dma, binding, None)
}

// Host protocol tests have no kernel context provider.
#[cfg(all(feature = "host-test", feature = "virtio-net"))]
mod host_context_ops {
    struct HostContextOps;

    // SAFETY: this host fixture does not run kernel preemption or IRQ handling.
    // No external CPU state is changed; every simulated enter has a paired exit.
    #[ax_sync::impl_extern_trait]
    unsafe impl ax_sync::context::ContextOps for HostContextOps {
        fn enter(_context: u8) -> ax_sync::context::ContextState {
            ax_sync::context::ContextState::new(0, 0)
        }

        unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
    }
}

#[derive(Default)]
struct Routing {
    dedicated: bool,
    isr: Option<PciIsr>,
    notifiers: Vec<QueueNotifier>,
}

/// One registered network device.
struct VirtioNet<T: Transport> {
    mac: [u8; 6],
    pairs: Vec<QueuePair<T, RegisterGate<Registers<T>>>>,
    dedicated: bool,
    isr: Option<PciIsr>,
}

impl<T: Transport> VirtioNet<T> {
    fn new(
        transport: T,
        bind: impl FnOnce(bool) -> Result<DeviceDma, OnProbeError>,
        configure: impl FnOnce(&mut T, u16) -> Result<Routing, OnProbeError>,
    ) -> Result<(Self, DeviceDma), OnProbeError> {
        let init_error =
            |error| OnProbeError::other(format!("virtio-net initialization: {error:?}"));

        let cpus = u16::try_from(ax_percpu::cpu_num()).unwrap_or(u16::MAX);
        let limit = core::num::NonZeroU16::new(cpus)
            .ok_or_else(|| OnProbeError::other("no CPU available for VirtIO network"))?;
        let mut negotiated = Negotiated::new(transport, limit).map_err(init_error)?;
        let dma = bind(negotiated.access_platform())?;
        let routing = negotiated.configure(configure)?;
        let prepared = negotiated
            .prepare::<RegisterGate<Registers<T>>>(&dma)
            .map_err(init_error)?;
        let Routing {
            dedicated,
            isr,
            notifiers,
        } = routing;
        let mut pairs = prepared.pairs;
        for (pair, notify) in pairs.iter_mut().zip(notifiers) {
            pair.set_notifier(notify);
        }
        Ok((
            Self {
                mac: prepared.mac,
                pairs,
                dedicated,
                isr,
            },
            dma,
        ))
    }
}
impl<T: Transport + Send + 'static> DriverGeneric for VirtioNet<T> {
    fn name(&self) -> &str {
        "virtio-net"
    }
}

impl<T: Transport + Send + 'static> NetDevice for VirtioNet<T> {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self {
            mac,
            pairs,
            dedicated,
            mut isr,
        } = *self;
        // For a shared wired source, install pair zero first so
        // the ISR is acknowledged before any group checks its own used ring.
        let poll_groups = pairs
            .into_iter()
            .map(|pair| {
                let id = pair.id();
                let interrupt = pair.interrupt().ok_or(NetError::InvalidParts)?;
                Ok(NetPollGroupParts {
                    id: NetPollGroupId::new(id),
                    irq_endpoints: vec![NetHardIrqEndpoint::new(
                        if dedicated {
                            NetIrqSourceId::new(id)
                        } else {
                            IRQ_SOURCE0
                        },
                        Box::new(IrqHandler {
                            source: if dedicated || id != 0 {
                                Source::Queue
                            } else if let Some(isr) = isr.take() {
                                Source::Intx(isr)
                            } else {
                                Source::Mmio(pair.device().clone())
                            },
                            interrupt,
                        }),
                    )],
                    owner: Box::new(pair),
                })
            })
            .collect::<Result<_, NetError>>()?;
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new("virtio-net", mac),
            control: Box::new(FixedNetControl::new(mac)),
            wifi_control: None,
            poll_groups,
        })
    }
}

enum Source<T: Transport> {
    Queue,
    Intx(PciIsr),
    Mmio(Arc<Device<T, RegisterGate<Registers<T>>>>),
}

struct IrqHandler<T: Transport> {
    source: Source<T>,
    interrupt: QueueInterrupt,
}

impl<T: Transport + Send + 'static> NetHardIrqHandler for IrqHandler<T> {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        match &mut self.source {
            Source::Queue => {}
            Source::Intx(isr) => {
                isr.ack();
            }
            // The MMIO status and ack registers belong to the transport.
            // Leave the level asserted on contention instead of spinning.
            Source::Mmio(device) if !device.try_ack() => return NetHardIrqResult::ProbeDeferred,
            Source::Mmio(_) => {}
        }
        if !self.interrupt.claim() {
            return NetHardIrqResult::Spurious;
        }
        NetHardIrqResult::Schedule(NetIrqSnapshot::all_queue_work())
    }
}
