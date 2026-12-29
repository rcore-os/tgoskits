use alloc::{boxed::Box, sync::Arc, vec::Vec};

use ax_sync::RawSpinLock;
use log::{info, warn};
use pcie::CommandRegister;
use rd_net::{
    DriverGeneric, NetDevice, NetDeviceParts, NetError, NetPollIrqControl, NetQueueCounts,
    NetRearmResult,
};
use rdrive::probe::{
    OnProbeError,
    pci::{EndpointRc, FnOnProbe, ProbePci},
};
use realtek_rtl8125::{ChipVersion, Rtl8125};

use crate::{
    BindingInfo, PciIrqRequirement, binding_info_from_pci, net::PlatformDeviceNet, pci::PciIrqLease,
};

const DRIVER_NAME: &str = "realtek-rtl8125";
const RTL8125_DMA_MASK: u64 = u32::MAX as u64;

crate::model_register!(
    name: "Realtek RTL8125 PCI Network",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe as FnOnProbe
    }],
);

fn probe(mut probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let address = probe.info().address;
    let endpoint = probe.endpoint_mut();
    if !Rtl8125::check_vid_did(endpoint.vendor_id(), endpoint.device_id()) {
        return Err(OnProbeError::NotMatch);
    }

    let revision = endpoint.revision_and_class().revision_id;
    let Some((bar_index, bar)) = first_mmio_bar(endpoint) else {
        warn!("RTL8125 at {address} left unused: no PCI MMIO BAR found");
        return Err(OnProbeError::NotMatch);
    };
    info!(
        "RTL8125 PCI endpoint {address}: revision={revision:#04x}, BAR{bar_index}={:#x}..{:#x}, \
         int_pin={}, int_line={}, command={:?}, status={:?}",
        bar.start,
        bar.end,
        endpoint.interrupt_pin(),
        endpoint.interrupt_line(),
        endpoint.command(),
        endpoint.status()
    );

    let dma = crate::pci::device_dma(&probe, RTL8125_DMA_MASK)?;

    probe.endpoint_mut().update_command(|mut cmd| {
        cmd.insert(CommandRegister::MEMORY_ENABLE | CommandRegister::BUS_MASTER_ENABLE);
        cmd.remove(CommandRegister::INTERRUPT_DISABLE);
        cmd
    });

    let mut dev = Rtl8125::new(
        bar.start as u64,
        bar.count(),
        dma.clone(),
        axklib::mmio::op(),
    )
    .map_err(|err| OnProbeError::other(alloc::format!("failed to create RTL8125: {err:?}")))?;

    let status = dev.status();
    if status.link_up() {
        info!("RTL8125 at {address}: link is up after init, status={status:?}");
    } else {
        warn!(
            "RTL8125 at {address}: link is down after init; registering and checking link again \
             on tx, status={status:?}"
        );
    }

    let info = probe.info();
    if dev.chip_version() == ChipVersion::Rtl8125B && revision == 0x05 {
        // RTL8125B ISR V2 uses non-contiguous table indices. Keep all
        // reserved holes masked and publish only the live bindings.
        match PciIrqLease::allocate(probe.endpoint_mut(), info, 22) {
            Ok(lease) => {
                let all = lease.binding_info();
                let mut sources = Vec::new();
                let requested = NetQueueCounts {
                    rx: 2,
                    tx: if cfg!(feature = "rtl8125-single-tx") {
                        1
                    } else {
                        2
                    },
                };
                let counts = dev
                    .enable_rss(requested)
                    .map_err(|_| OnProbeError::Unsupported("RTL8125B RSS configuration failed"))?;
                for id in [0, 1, 16, 18, 21] {
                    if id == 18 && counts.tx == 1 {
                        continue;
                    }
                    let irq = all
                        .irq_for_source_cloned(id)
                        .ok_or(OnProbeError::Unsupported("missing RTL8125B MSI-X source"))?;
                    sources.push((id, irq));
                }
                info!(
                    "RTL8125B at {address}: RSS RX={} TX={}, MSI-X link 21",
                    counts.rx, counts.tx
                );
                return probe.into_platform_device().register_net_with_info(
                    DRIVER_NAME,
                    MsixNic { dev, lease },
                    dma,
                    BindingInfo::with_irq_sources(sources),
                );
            }
            Err(error) => {
                warn!("RTL8125B at {address}: MSI-X unavailable ({error}), using single INTx queue")
            }
        }
    }
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    probe
        .into_platform_device()
        .register_net_with_info(DRIVER_NAME, dev, dma, binding)
}

struct MsixNic {
    dev: Rtl8125,
    lease: PciIrqLease,
}

impl DriverGeneric for MsixNic {
    fn name(&self) -> &str {
        DRIVER_NAME
    }
}

impl NetDevice for MsixNic {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self { dev, lease } = *self;
        let mut parts = Box::new(dev).into_parts()?;
        let lease = Arc::new(RawSpinLock::new(lease));
        parts.poll_groups = parts
            .poll_groups
            .into_iter()
            .map(|mut group| {
                let sources = group
                    .irq_endpoints
                    .iter()
                    .map(|endpoint| usize::from(endpoint.source_id().get()))
                    .collect();
                group.irq_control = Box::new(MsixControl {
                    lease: lease.clone(),
                    sources,
                    inner: group.irq_control,
                });
                group
            })
            .collect();
        Ok(parts)
    }
}

struct MsixControl {
    lease: Arc<RawSpinLock<PciIrqLease>>,
    sources: Vec<usize>,
    inner: Box<dyn NetPollIrqControl>,
}

impl NetPollIrqControl for MsixControl {
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.inner.quiesce()
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        self.inner.shutdown()
    }

    fn rearm_and_check(&mut self, now_nanos: u64) -> Result<NetRearmResult, NetError> {
        // Only the first rearm programs the platform, after the owner CPU
        // and all IRQ callbacks have been installed. No lock on steady-state RX.
        if !self.sources.is_empty() {
            let lease = self.lease.lock();
            for &source in &self.sources {
                if !lease.try_enable_source(source) {
                    return Err(NetError::InvalidParts);
                }
            }
            self.sources.clear();
        }
        self.inner.rearm_and_check(now_nanos)
    }
}

fn first_mmio_bar(endpoint: &EndpointRc) -> Option<(u8, core::ops::Range<usize>)> {
    (0..6).find_map(|bar| endpoint.bar_mmio(bar).map(|range| (bar, range)))
}
