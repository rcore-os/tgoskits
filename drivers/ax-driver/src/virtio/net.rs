//! VirtIO network probe, IRQ and owner adapters.
extern crate alloc;
use alloc::{boxed::Box, format, sync::Arc, vec, vec::Vec};
use core::hint::spin_loop;

use ax_sync::RawSpinLock;
use ax_virtio_net::{
    Device, Negotiated, QueueInterrupt, QueueNotifier, QueuePair, RegisterLock, Registers,
};
use ax_virtio_pci::PciIsr;
use dma_api::DeviceDma;
use rd_net::{
    DmaBuffer, FixedNetControl, IRxQueue, ITxQueue, NetDevice, NetDeviceInfo, NetDeviceParts,
    NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot,
    NetIrqSourceId, NetOwnerStartup, NetOwnerStartupProgress, NetPollGroupId, NetPollGroupParts,
    NetPollIrqControl, NetQueueId, NetQueuePairParts, NetRearmResult, QueueConfig, RxCompletion,
    SubmitError, TxChecksumCapabilities, TxNetworkProtocol, TxSubmitOptions,
};
use rdrive::{DriverGeneric, PlatformDevice, probe::OnProbeError};
use virtio_drivers::transport::Transport;

use crate::{binding_info_from_fdt, net::PlatformDeviceNet};

struct RegisterGate<T: Transport>(RawSpinLock<Registers<T>>);
// SAFETY: each gate owns exactly one register window for its lifetime.
// IRQ-save guards serialize all register accesses. IRQ readers never wait.
unsafe impl<T: Transport> RegisterLock<T> for RegisterGate<T> {
    fn new(value: Registers<T>) -> Self {
        Self(RawSpinLock::new(value))
    }
    fn with<R>(&self, f: impl FnOnce(&mut Registers<T>) -> R) -> R {
        f(&mut self.0.lock_irqsave())
    }
    fn try_with<R>(&self, f: impl FnOnce(&mut Registers<T>) -> R) -> Option<R> {
        Some(f(&mut *self.0.try_lock_irqsave()?))
    }
}
type NetInner<T> = QueuePair<T, RegisterGate<T>>;
/// Time the shutdown path gives the device to confirm its reset.
const SHUTDOWN_CONFIRM_NANOS: u64 = 100_000_000;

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
    let (net, binding) = interrupts.bind(net)?;
    probe
        .into_platform_device()
        .register_net_with_info("virtio-net", net, dma, binding)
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
    plat_dev.register_net_with_info("virtio-net", net, dma, binding)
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
    cells: Vec<Arc<NetCell<T>>>,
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
            .prepare::<RegisterGate<T>>(&dma)
            .map_err(init_error)?;
        let Routing {
            dedicated,
            isr,
            notifiers,
        } = routing;
        let mut notifiers = notifiers.into_iter();
        let cells = prepared
            .pairs
            .into_iter()
            .map(|mut inner| {
                if let Some(notify) = notifiers.next() {
                    inner.set_notifier(notify);
                }
                Arc::new(NetCell {
                    id: inner.id(),
                    dedicated,
                    device: prepared.device.clone(),
                    inner: RawSpinLock::new(inner),
                })
            })
            .collect();
        Ok((
            Self {
                mac: prepared.mac,
                cells,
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
            cells,
            mut isr,
        } = *self;
        // For a shared wired source, install pair zero first so
        // the ISR is acknowledged before any group checks its own used ring.
        let poll_groups = cells
            .into_iter()
            .map(|cell| {
                let interrupt = cell
                    .with_task(|pair| pair.interrupt())
                    .ok_or(NetError::InvalidParts)?;
                Ok(NetPollGroupParts {
                    id: NetPollGroupId::new(cell.id),
                    queues: NetQueuePairParts {
                        tx: Some(Box::new(TxQueue { cell: cell.clone() })),
                        rx: Some(Box::new(RxQueue { cell: cell.clone() })),
                    },
                    irq_control: Box::new(IrqControl { cell: cell.clone() }),
                    owner_startup: Some(Box::new(OwnerStartup { cell: cell.clone() })),
                    irq_endpoints: vec![NetHardIrqEndpoint::new(
                        if cell.dedicated {
                            NetIrqSourceId::new(cell.id)
                        } else {
                            IRQ_SOURCE0
                        },
                        Box::new(IrqHandler {
                            source: if cell.dedicated || cell.id != 0 {
                                Source::Queue
                            } else if let Some(isr) = isr.take() {
                                Source::Intx(isr)
                            } else {
                                Source::Mmio(cell.device.clone())
                            },
                            interrupt,
                        }),
                    )],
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

/// Only one pair's endpoints serialize on this lock. In particular, packet
/// processing and ring access never require the transport register lock.
struct NetCell<T: Transport> {
    id: u16,
    dedicated: bool,
    device: Arc<Device<T, RegisterGate<T>>>,
    inner: RawSpinLock<NetInner<T>>,
}

impl<T: Transport> NetCell<T> {
    fn with_task<R>(&self, f: impl FnOnce(&mut NetInner<T>) -> R) -> R {
        f(&mut self.inner.lock_irqsave())
    }

    fn shutdown(&self) -> Result<(), NetError> {
        let started = axklib::time::monotonic_nanos();
        loop {
            // Wait with interrupts enabled and release the packet pool outside
            // the queue lock. A timeout leaves every allocation in the owner.
            if let Some(backing) = self.with_task(NetInner::stop) {
                drop(backing);
                return Ok(());
            }
            if axklib::time::monotonic_nanos().wrapping_sub(started) >= SHUTDOWN_CONFIRM_NANOS {
                return Err(NetError::DmaShutdownUnconfirmed);
            }
            spin_loop();
        }
    }
}

struct TxQueue<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> ITxQueue for TxQueue<T> {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(self.cell.id)
    }

    fn config(&self) -> QueueConfig {
        let mut config = NetInner::<T>::queue_config();
        let caps = self.checksum_capabilities();
        if caps.supports_tso(TxNetworkProtocol::Ipv4) || caps.supports_tso(TxNetworkProtocol::Ipv6)
        {
            config.buf_size = 8192;
        }
        config
    }

    fn checksum_capabilities(&self) -> TxChecksumCapabilities {
        self.cell.with_task(|inner| inner.tx_capabilities())
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.submit_with_options(buffer, TxSubmitOptions::default())
    }

    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        self.cell
            .with_task(|inner| inner.submit_tx(buffer, options))
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        self.cell.with_task(NetInner::reclaim_tx)
    }
}

struct RxQueue<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> IRxQueue for RxQueue<T> {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(self.cell.id)
    }

    fn config(&self) -> QueueConfig {
        NetInner::<T>::queue_config()
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.cell.with_task(|inner| inner.submit_rx(buffer))
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        self.cell.with_task(NetInner::reclaim_rx)
    }
}

/// Publishes `DRIVER_OK` from the owner CPU once the runtime owns the device.
///
/// The probe leaves the device programmed but not started, so this is the only place
/// that lets it consume descriptors. It runs after the IRQ endpoints are registered,
/// the packet pools are admitted and the owner is pinned, and every step before it can
/// still cancel instead of reaching it. Cancellation owes the same proof a shutdown
/// owes, so an exit on either side of this point has an owner that can reach a
/// confirmed stop.
struct OwnerStartup<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> NetOwnerStartup for OwnerStartup<T> {
    fn start(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        self.cell.device.start(now_nanos)
    }

    fn advance(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        self.start(now_nanos)
    }

    fn cancel(&mut self) -> Result<(), NetError> {
        self.cell.shutdown()
    }
}

enum Source<T: Transport> {
    Queue,
    Intx(PciIsr),
    Mmio(Arc<Device<T, RegisterGate<T>>>),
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

struct IrqControl<T: Transport> {
    cell: Arc<NetCell<T>>,
}

impl<T: Transport + Send + 'static> NetPollIrqControl for IrqControl<T> {
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.cell.with_task(|inner| inner.suppress_interrupts());
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        self.cell.shutdown()
    }

    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let pending = self.cell.with_task(|inner| {
            if !inner.running() {
                return Err(NetError::Stopped);
            }
            Ok(inner.rearm())
        })?;
        Ok(match pending {
            Some(snapshot) => NetRearmResult::WorkPending(snapshot),
            None => NetRearmResult::Idle,
        })
    }
}
