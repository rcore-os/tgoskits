use alloc::{boxed::Box, vec::Vec};

use log::{info, warn};
use pcie::CommandRegister;
use rd_net::{NetError, NetInterruptGate, NetQueueCounts};
use rdrive::probe::{
    OnProbeError,
    pci::{FnOnProbe, ProbePci},
};
use realtek_rtl8125::{ChipVersion, Rtl8125};

use super::interrupts::NetMsix;
use crate::{
    BindingInfo, PciIrqRequirement, binding_info_from_pci,
    net::register_net,
    pci::{
        PciIrqLease,
        probe::{probe_memory_bars, select_intx, set_bus_master},
    },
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
    let bars = probe_memory_bars(endpoint)?;
    let Some((bar_index, (base, size))) = bars
        .iter()
        .copied()
        .enumerate()
        .find_map(|(id, bar)| bar.map(|bar| (id, bar)))
    else {
        warn!("RTL8125 at {address} left unused: no PCI MMIO BAR found");
        return Err(OnProbeError::NotMatch);
    };
    info!(
        "RTL8125 PCI endpoint {address}: revision={revision:#04x}, BAR{bar_index}={:#x}..{:#x}, \
         int_pin={}, int_line={}, command={:?}, status={:?}",
        base,
        base + size,
        endpoint.interrupt_pin(),
        endpoint.interrupt_line(),
        endpoint.command(),
        endpoint.status()
    );

    let dma = crate::pci::device_dma(&probe, RTL8125_DMA_MASK)?;

    select_intx(probe.endpoint_mut())?;
    let mut dev = Rtl8125::new(
        base,
        usize::try_from(size).map_err(|_| OnProbeError::Unsupported("RTL8125 BAR too large"))?,
        dma.clone(),
        axklib::mmio::op(),
    )
    .map_err(|err| OnProbeError::other(alloc::format!("failed to create RTL8125: {err:?}")))?;

    let status = dev.status();
    if status.link_up() {
        info!("RTL8125 at {address}: link is up after init, status={status:?}");
    } else {
        warn!("RTL8125 at {address}: link is down after init, status={status:?}");
    }

    let info = probe.info();
    if dev.chip_version() == ChipVersion::Rtl8125B && revision == 0x05 {
        // RTL8125B ISR V2 uses non-contiguous table indices. Keep all
        // reserved holes masked and publish only the live bindings.
        match PciIrqLease::allocate_with_bar(probe.endpoint_mut(), info, 22, |_, slot| {
            let (start, size) = bars[usize::from(slot)]?;
            Some(usize::try_from(start).ok()?..usize::try_from(start.checked_add(size)?).ok()?)
        }) {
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
                let binding = BindingInfo::with_irq_sources(sources);
                let gate = RealtekPci {
                    endpoint: probe.take_endpoint(),
                    msix: Some(NetMsix::new(lease, &binding)),
                };
                return register_net(
                    probe.into_platform_device(),
                    DRIVER_NAME,
                    dev,
                    dma,
                    binding,
                    Some(Box::new(gate)),
                );
            }
            Err(error) => {
                // A partially programmed MSI-X function cannot safely share INTx.
                select_intx(probe.endpoint_mut())?;
                warn!("RTL8125B at {address}: MSI-X unavailable ({error}), using single INTx queue")
            }
        }
    }
    let binding = binding_info_from_pci(info, PciIrqRequirement::Required)?;
    let gate = RealtekPci {
        endpoint: probe.take_endpoint(),
        msix: None,
    };
    register_net(
        probe.into_platform_device(),
        DRIVER_NAME,
        dev,
        dma,
        binding,
        Some(Box::new(gate)),
    )
}

/// DMA is permitted only while the pinned queue owners own live routes.
struct RealtekPci {
    endpoint: pcie::Endpoint,
    msix: Option<NetMsix>,
}

impl NetInterruptGate for RealtekPci {
    fn enable(&mut self) -> Result<(), NetError> {
        if let Some(msix) = &mut self.msix {
            msix.enable()?;
        } else {
            let command = self.endpoint.command() - CommandRegister::INTERRUPT_DISABLE;
            self.endpoint.write(4, command.bits().into());
            if self
                .endpoint
                .command()
                .contains(CommandRegister::INTERRUPT_DISABLE)
            {
                return Err(NetError::IrqUnavailable);
            }
        }
        set_bus_master(&mut self.endpoint, true)
            .then_some(())
            .ok_or(NetError::InvalidParts)
    }

    fn disable(&mut self) -> Result<(), NetError> {
        // Like rtl8169_down, flush PCI bus-master disable before MAC cleanup.
        // Always attempt both fences, even when the first one fails.
        let stopped = set_bus_master(&mut self.endpoint, false);
        if let Some(msix) = &mut self.msix {
            msix.disable()?;
        } else {
            let command = self.endpoint.command() | CommandRegister::INTERRUPT_DISABLE;
            self.endpoint.write(4, command.bits().into());
            if !self
                .endpoint
                .command()
                .contains(CommandRegister::INTERRUPT_DISABLE)
            {
                return Err(NetError::IrqUnavailable);
            }
        }
        stopped
            .then_some(())
            .ok_or(NetError::DmaShutdownUnconfirmed)
    }
}
