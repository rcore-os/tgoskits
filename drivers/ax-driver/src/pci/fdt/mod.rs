extern crate alloc;

use alloc::{format, vec::Vec};

use fdt_edit::{Fdt, NodeType, PciInterruptMap, PciRange, PciSpace, Phandle};
use log::{debug, trace, warn};
use rdif_pcie::{PciIommuMap, PciIommuMapEntry};
use rdrive::{
    probe::{
        OnProbeError,
        pci::{PciInfo, PciIntxRoute, PciMem32, PciMem64, PcieController},
    },
    register::{FdtInfo, ProbeFdt},
};

use crate::{BindingIrq, binding_resolver::dma_coherency_from_fdt};

/// Firmware facts one enumerated endpoint owns, as the device tree states them.
///
/// The reader is compiled for the crate tests and for the PCI controllers that
/// resolve a requester's DMA, so its rules are exercised by the tests that run in
/// the plain `pci` profile.
#[cfg(any(test, pci_dma))]
pub(crate) mod endpoint;
#[cfg(feature = "rk3588-pcie")]
mod rk3588;

crate::model_register!(
    name: "Generic PCIe Controller Driver",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["pci-host-ecam-generic"],
            on_probe: probe_generic_ecam
        }
    ],
);

fn probe_generic_ecam(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let NodeType::Pci(node) = info.node else {
        return Err(OnProbeError::NotMatch);
    };

    let regs = node.regs();
    for reg in &regs {
        trace!(
            "pcie reg: {:#x}, bus: {:#x}",
            reg.address, reg.child_bus_address
        );
    }

    let reg = regs
        .first()
        .ok_or_else(|| OnProbeError::other("PCIe controller has no regs"))?;
    let mmio_base = reg.address as usize;
    let mmio_size = reg.size.unwrap_or(0x1000) as usize;
    let segment = pci_segment(info.node)?;
    let (bus_start, bus_end) = pci_bus_range(node.bus_range())?;
    let driver = pcie::PcieGeneric::new(mmio_base, mmio_size, axklib::mmio::op())
        .and_then(|driver| driver.with_bus_range(bus_start, bus_end))
        .map_err(|e| OnProbeError::other(format!("failed to create PCIe controller: {e:?}")))?;
    let mut drv = PcieController::new(driver);
    drv.set_segment(segment);
    drv.set_bus_range(bus_start, bus_end);
    drv.set_dma_coherent(matches!(
        dma_coherency_from_fdt(&info)?,
        dma_api::DmaCoherency::Coherent
    ));
    if let Some(map) = pci_iommu_map(&info)? {
        drv.set_iommu_map(map);
    }

    for range in node.ranges().unwrap_or_default() {
        debug!("pcie range {range:?}");
        set_pcie_mem_range(&mut drv, &range);
    }
    register_fdt_legacy_irq(&info, &drv);

    plat_dev.register_pcie(drv);

    Ok(())
}

fn pci_segment(node: NodeType<'_>) -> Result<u16, OnProbeError> {
    let Some(property) = node.as_node().get_property("linux,pci-domain") else {
        return Ok(0);
    };
    let bytes: [u8; 4] = property
        .data
        .as_slice()
        .try_into()
        .map_err(|_| OnProbeError::other("invalid PCI domain length"))?;
    u16::try_from(u32::from_be_bytes(bytes))
        .map_err(|_| OnProbeError::other("PCI domain exceeds u16"))
}

fn pci_bus_range(range: Option<core::ops::Range<u32>>) -> Result<(u8, u8), OnProbeError> {
    Ok(match range {
        Some(range) => {
            if range.start > range.end {
                return Err(OnProbeError::other(format!(
                    "PCIe bus-range start {:#x} exceeds end {:#x}",
                    range.start, range.end
                )));
            }
            let start = u8::try_from(range.start).map_err(|_| {
                OnProbeError::other(format!(
                    "PCIe bus-range start {:#x} exceeds u8",
                    range.start
                ))
            })?;
            let end = u8::try_from(range.end).map_err(|_| {
                OnProbeError::other(format!("PCIe bus-range end {:#x} exceeds u8", range.end))
            })?;
            (start, end)
        }
        None => (0, u8::MAX),
    })
}

fn pci_iommu_map(info: &FdtInfo<'_>) -> Result<Option<PciIommuMap>, OnProbeError> {
    parse_root_iommu_map(info.node, &|phandle| info.get_by_phandle(phandle))
}

/// Parses and validates a PCI host bridge's `iommu-map` and optional
/// `iommu-map-mask` against the loaded device tree.
pub(super) fn parse_root_iommu_map<'a>(
    root: NodeType<'a>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<PciIommuMap>, OnProbeError> {
    let node = root.as_node();
    let Some(property) = node.get_property("iommu-map") else {
        if node.get_property("iommu-map-mask").is_some() {
            return Err(OnProbeError::other(
                "PCIe iommu-map-mask is present without iommu-map",
            ));
        }
        return Ok(None);
    };

    if property.data.is_empty() || property.data.len() % 16 != 0 {
        return Err(OnProbeError::other("invalid PCIe iommu-map length"));
    }
    let mask = match node.get_property("iommu-map-mask") {
        Some(property) => property
            .get_u32()
            .ok_or_else(|| OnProbeError::other("invalid PCIe iommu-map-mask length"))?,
        None => u32::MAX,
    };

    let mut entries = Vec::with_capacity(property.data.len() / 16);
    for cells in property.data.as_chunks::<16>().0 {
        let read_cell = |offset: usize| {
            u32::from_be_bytes([
                cells[offset],
                cells[offset + 1],
                cells[offset + 2],
                cells[offset + 3],
            ])
        };
        let rid_base = read_cell(0);
        let provider_phandle = read_cell(4);
        let stream_base = read_cell(8);
        let length = read_cell(12);
        let provider = by_phandle(Phandle::from(provider_phandle)).ok_or_else(|| {
            OnProbeError::other(format!(
                "PCIe iommu-map references unknown phandle {provider_phandle:#x}"
            ))
        })?;
        if provider
            .as_node()
            .get_property("#iommu-cells")
            .and_then(|prop| prop.get_u32())
            != Some(1)
        {
            return Err(OnProbeError::other(format!(
                "PCIe iommu-map provider {provider_phandle:#x} must have #iommu-cells = 1"
            )));
        }
        entries.push(PciIommuMapEntry {
            rid_base,
            iommu_phandle: provider_phandle,
            stream_base,
            length,
        });
    }
    PciIommuMap::new(mask, entries)
        .map(Some)
        .map_err(|error| OnProbeError::other(format!("invalid PCIe iommu-map: {error:?}")))
}

pub(super) fn set_pcie_mem_range(drv: &mut PcieController, range: &PciRange) {
    match range.space {
        PciSpace::Memory32 => {
            drv.set_mem32(
                PciMem32 {
                    address: range.cpu_address as _,
                    size: range.size as _,
                },
                range.prefetchable,
            );
        }
        PciSpace::Memory64 => {
            drv.set_mem64(
                PciMem64 {
                    address: range.cpu_address,
                    size: range.size,
                },
                range.prefetchable,
            );
        }
        PciSpace::IO => {}
    }
}

pub(super) fn register_fdt_legacy_irq(info: &FdtInfo<'_>, controller: &PcieController) {
    let Some(interrupt) = info
        .interrupts()
        .into_iter()
        .find(|interrupt| interrupt.name.as_deref() == Some("legacy"))
    else {
        return;
    };
    let Some(parent) = info.phandle_to_device_id(interrupt.interrupt_parent) else {
        warn!(
            "failed to resolve PCIe legacy IRQ parent phandle {}",
            interrupt.interrupt_parent
        );
        return;
    };

    let Ok(intc) = rdrive::get::<rdif_intc::Intc>(parent) else {
        warn!(
            "failed to get PCIe legacy IRQ parent device {:?} for phandle {}",
            parent, interrupt.interrupt_parent
        );
        return;
    };
    let Ok(intc) = intc.lock() else {
        warn!(
            "failed to lock PCIe legacy IRQ parent device {:?} for phandle {}",
            parent, interrupt.interrupt_parent
        );
        return;
    };

    let irq = intc
        .translate_fdt(&interrupt.specifier)
        .map(|translation| translation.id)
        .ok();
    let (start, end) = controller.bus_range();
    super::register_segment_legacy_irq_route(
        controller.segment(),
        start,
        end,
        BindingIrq::fdt_interrupt_with_controller(parent, interrupt.specifier),
        irq.and_then(axklib::irq::legacy_irq_raw),
    );
}

pub fn fdt_irq_for_endpoint(info: PciInfo) -> Result<Option<BindingIrq>, OnProbeError> {
    let Some(result) = rdrive::with_fdt(|fdt| resolve_pci_irq_from_fdt(fdt, info)) else {
        return Ok(None);
    };
    result.map(Some)
}

pub(super) fn pci_host_for_endpoint(
    fdt: &Fdt,
    info: PciInfo,
) -> Result<fdt_edit::PciNodeView<'_>, OnProbeError> {
    let bus = u32::from(info.address.bus());
    let mut candidates = Vec::new();
    let mut range_matches = Vec::new();

    for node in fdt.all_nodes() {
        let NodeType::Pci(pci) = node else {
            continue;
        };
        if pci_segment(node)? != info.address.segment() {
            continue;
        }
        match pci.bus_range() {
            // fdt-edit preserves the two firmware cells as `start..end`, but
            // the DT bus-range upper cell is inclusive. Do not use
            // `Range::contains` or add one to `end`, which can overflow.
            Some(range) if range.start <= bus && bus <= range.end => {
                range_matches.push(pci);
                candidates.push(pci);
            }
            Some(_) => {}
            None => candidates.push(pci),
        }
    }

    if range_matches.len() == 1 {
        Ok(range_matches[0])
    } else if range_matches.len() > 1 {
        Err(OnProbeError::other(format!(
            "multiple PCI host nodes in FDT match endpoint {} with the same bus-range",
            info.address
        )))
    } else if candidates.len() == 1 {
        Ok(candidates[0])
    } else if candidates.is_empty() {
        Err(OnProbeError::other(format!(
            "no PCI host node in FDT matches endpoint {}",
            info.address
        )))
    } else {
        Err(OnProbeError::other(format!(
            "multiple PCI host nodes in FDT match endpoint {} without a unique bus-range match",
            info.address
        )))
    }
}

fn resolve_pci_irq_from_fdt(fdt: &Fdt, info: PciInfo) -> Result<BindingIrq, OnProbeError> {
    let route = info.intx_route.ok_or_else(|| {
        OnProbeError::other(format!("PCI endpoint {} has no INTx route", info.address))
    })?;

    let pci_host = pci_host_for_endpoint(fdt, info)?;

    let bus = pci_host
        .bus_range()
        .map(|range| range.start as u8)
        .unwrap_or(0);
    let Some(interrupt) = pci_interrupt_map_entry(pci_host, bus, route) else {
        return Err(OnProbeError::other(format!(
            "failed to resolve PCI interrupt-map entry for endpoint {}",
            info.address
        )));
    };

    let parent = rdrive::fdt_phandle_to_device_id(interrupt.interrupt_parent).ok_or_else(|| {
        OnProbeError::other(format!(
            "failed to resolve PCI interrupt parent {:?} for endpoint {}",
            interrupt.interrupt_parent, info.address
        ))
    })?;
    crate::binding_resolver::binding_irq_from_fdt_interrupt(parent, interrupt.parent_irq)
}

fn pci_interrupt_map_entry(
    pci_host: fdt_edit::PciNodeView<'_>,
    bus: u8,
    route: PciIntxRoute,
) -> Option<PciInterruptMap> {
    let interrupt_map = pci_host.interrupt_map().ok()?;
    let mask = pci_host.interrupt_map_mask()?;
    let child_addr_cells = 3;
    let child_irq_cells = pci_host.interrupt_cells() as usize;
    let address = encoded_pci_child_address(bus, route.root_device, route.root_function);
    let irq = [u32::from(route.root_pin)];
    let child_address = masked_cells(&address, child_addr_cells, &mask, 0);
    let child_irq = masked_cells(&irq, child_irq_cells, &mask, child_addr_cells);

    interrupt_map
        .into_iter()
        .find(|entry| entry.child_address == child_address && entry.child_irq == child_irq)
}

fn encoded_pci_child_address(bus: u8, device: u8, function: u8) -> [u32; 3] {
    [
        ((u32::from(bus) & 0xff) << 16)
            | ((u32::from(device) & 0x1f) << 11)
            | ((u32::from(function) & 0x07) << 8),
        0,
        0,
    ]
}

fn masked_cells(values: &[u32], len: usize, mask: &[u32], mask_offset: usize) -> Vec<u32> {
    let mut cells = Vec::with_capacity(len);
    for idx in 0..len {
        let value = values.get(idx).copied().unwrap_or(0);
        let mask_value = mask.get(mask_offset + idx).copied().unwrap_or(0xffff_ffff);
        cells.push(value & mask_value);
    }
    cells
}

#[cfg(feature = "list-pci-devices")]
mod pci_list_devices {
    use log::info;
    use rdrive::probe::pci::{FnOnProbe, ProbePci};

    use super::*;

    crate::model_register!(
        name: "PCI Device Lister",
        level: ProbeLevel::PostKernel,
        priority: ProbePriority::DEFAULT,
        probe_kinds: &[ProbeKind::Pci {
            on_probe: probe as FnOnProbe
        }],
    );

    fn probe(probe: ProbePci<'_>) -> Result<(), OnProbeError> {
        let endpoint = probe.endpoint();
        let bars: [u32; 6] = core::array::from_fn(|slot| endpoint.read(0x10 + 4 * slot as u16));
        info!("PCIe endpoint: {} BAR registers={bars:#010x?}", endpoint);
        Err(OnProbeError::NotMatch)
    }
}
