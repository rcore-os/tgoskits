use alloc::{format, vec::Vec};

#[cfg(any(
    test,
    feature = "ahci-fdt",
    feature = "cv181x-sdhci",
    feature = "jpeg",
    feature = "k230-sdhci",
    feature = "net",
    feature = "pci",
    feature = "phytium-mci",
    feature = "rga",
    feature = "rknpu",
    feature = "rockchip-dwc-xhci",
    feature = "rockchip-ehci",
    feature = "rockchip-dwmmc",
    feature = "rockchip-sdhci",
    feature = "sg2002-dwc2",
    feature = "starfive-jh7110-dwmmc",
    feature = "virtio-blk",
    feature = "xhci-mmio"
))]
use dma_api::DmaCoherency;
use rdrive::{
    DeviceId,
    probe::{OnProbeError, acpi::AcpiInfo},
    register::FdtInfo,
};

use crate::{BindingInfo, BindingIrq};

#[cfg(any(
    test,
    feature = "ahci-fdt",
    feature = "cv181x-sdhci",
    feature = "jpeg",
    feature = "k230-sdhci",
    feature = "net",
    feature = "pci",
    feature = "phytium-mci",
    feature = "rga",
    feature = "rknpu",
    feature = "rockchip-dwc-xhci",
    feature = "rockchip-ehci",
    feature = "rockchip-dwmmc",
    feature = "rockchip-sdhci",
    feature = "sg2002-dwc2",
    feature = "starfive-jh7110-dwmmc",
    feature = "xhci-mmio"
))]
pub(crate) fn dma_coherency_from_fdt(info: &FdtInfo<'_>) -> DmaCoherency {
    let mut node = info.node;
    loop {
        if node.as_node().get_property("dma-coherent").is_some() {
            return DmaCoherency::Coherent;
        }
        if node.as_node().get_property("dma-noncoherent").is_some() {
            return DmaCoherency::NonCoherent;
        }
        let Some(parent) = next_dma_parent(info, node) else {
            return platform_default_dma_coherency();
        };
        node = parent;
    }
}

#[cfg(any(
    test,
    feature = "ahci-fdt",
    feature = "cv181x-sdhci",
    feature = "jpeg",
    feature = "k230-sdhci",
    feature = "net",
    feature = "pci",
    feature = "phytium-mci",
    feature = "rga",
    feature = "rknpu",
    feature = "rockchip-dwc-xhci",
    feature = "rockchip-ehci",
    feature = "rockchip-dwmmc",
    feature = "rockchip-sdhci",
    feature = "sg2002-dwc2",
    feature = "starfive-jh7110-dwmmc",
    feature = "virtio-blk",
    feature = "xhci-mmio"
))]
fn next_dma_parent<'a>(
    info: &FdtInfo<'a>,
    node: rdrive::probe::fdt::NodeType<'a>,
) -> Option<rdrive::probe::fdt::NodeType<'a>> {
    let dma_parent = (|| {
        let names = node
            .as_node()
            .get_property("interconnect-names")?
            .as_str_iter();
        let cells = node.as_node().get_property("interconnects")?.get_u32_iter();
        let phandle = dma_mem_interconnect_phandle(names, cells, |phandle| {
            info.get_by_phandle(rdrive::probe::fdt::Phandle::from(phandle))?
                .as_node()
                .get_property("#interconnect-cells")?
                .get_u32()
        })?;
        info.get_by_phandle(rdrive::probe::fdt::Phandle::from(phandle))
    })();

    // Linux falls back to the ordinary device-tree parent when parsing the
    // optional dma-mem interconnect path fails.
    dma_parent.or_else(|| node.parent())
}

/// Direct DMA windows declared by `dma-ranges`, resolved per device.
///
/// The module shares the DMA parent-chain walk above. It is compiled for the
/// crate tests and for the VirtIO MMIO block probe, which consumes
/// [`dma_windows_from_fdt`] through [`bind_virtio_mmio_dma`]: an unwired entry
/// point in a private module is reported by `dead_code` and `unused_imports`,
/// which the project checks as errors. Widen this attribute to the DMA coherency
/// feature list below only together with another real caller.
#[cfg(any(test, feature = "virtio-blk"))]
#[path = "dma_windows.rs"]
mod dma_windows;

/// Resolves the direct DMA windows one FDT device may use.
///
/// Returns `None` when neither the device nor a DMA ancestor declares a
/// non-empty `dma-ranges`, which means no translation layer is declared on the
/// path. The platform constructor still has to prove that such a bus is
/// directly addressable: this resolver never fabricates an identity window. A
/// tagged PCI bus is refused here, because the caller that consumes these windows
/// does not own a PCI requester's device-tree identity.
#[cfg(any(test, feature = "virtio-blk"))]
pub use dma_windows::dma_windows_from_fdt;
/// Reads the tagged PCI root window set of one requester.
///
/// This candidate entry point is reachable from the crate tests only: no caller
/// owns a PCI requester's identity yet, and the VirtIO MMIO binder above must keep
/// refusing a tagged hop instead of binding another bus's translation.
#[cfg(test)]
pub(crate) use dma_windows::tagged_root_dma_windows_from_fdt;

#[cfg(any(
    test,
    feature = "ahci-fdt",
    feature = "cv181x-sdhci",
    feature = "jpeg",
    feature = "k230-sdhci",
    feature = "net",
    feature = "pci",
    feature = "phytium-mci",
    feature = "rga",
    feature = "rknpu",
    feature = "rockchip-dwc-xhci",
    feature = "rockchip-ehci",
    feature = "rockchip-dwmmc",
    feature = "rockchip-sdhci",
    feature = "sg2002-dwc2",
    feature = "starfive-jh7110-dwmmc",
    feature = "virtio-blk",
    feature = "xhci-mmio"
))]
fn dma_mem_interconnect_phandle<'a>(
    mut names: impl Iterator<Item = &'a str>,
    mut cells: impl Iterator<Item = u32>,
    mut provider_cells: impl FnMut(u32) -> Option<u32>,
) -> Option<u32> {
    let dma_mem_index = names.position(|name| name == "dma-mem")?;
    for entry_index in 0..=dma_mem_index {
        let phandle = cells.next()?;
        let argument_cells = provider_cells(phandle)?;
        for _ in 0..argument_cells {
            cells.next()?;
        }
        if entry_index == dma_mem_index {
            return Some(phandle);
        }
    }
    None
}

#[cfg(any(
    test,
    feature = "ahci-fdt",
    feature = "cv181x-sdhci",
    feature = "jpeg",
    feature = "k230-sdhci",
    feature = "net",
    feature = "pci",
    feature = "phytium-mci",
    feature = "rga",
    feature = "rknpu",
    feature = "rockchip-dwc-xhci",
    feature = "rockchip-ehci",
    feature = "rockchip-dwmmc",
    feature = "rockchip-sdhci",
    feature = "sg2002-dwc2",
    feature = "starfive-jh7110-dwmmc",
    feature = "xhci-mmio"
))]
pub(crate) const fn platform_default_dma_coherency() -> DmaCoherency {
    if cfg!(target_arch = "aarch64") {
        DmaCoherency::NonCoherent
    } else {
        DmaCoherency::Coherent
    }
}

/// Binds the direct DMA capability of one VirtIO MMIO block device.
///
/// The decision follows the order the device tree can actually support:
///
/// 1. A conflicting fact refuses the requester first, with or without declared
///    windows: an IOMMU route, a declared cache-incoherent requester, a
///    contradictory pair of coherency declarations, or a DMA indirection this
///    resolver cannot follow.
/// 2. An explicit coherent declaration together with a non-empty, resolvable
///    `dma-ranges` chain binds exactly those windows.
/// 3. A path with no proven window and no conflict asks the platform for its own
///    proof, because a machine may create the transport itself and know both its
///    coherency and the range it can reach, as RISC-V QEMU does. A platform
///    refusal is propagated and an absent answer is refused; neither is ever
///    replaced by an identity window covering the whole address space.
#[cfg(feature = "virtio-blk")]
pub(crate) fn bind_virtio_mmio_dma(info: &FdtInfo<'_>) -> Result<dma_api::DeviceDma, OnProbeError> {
    let coherency = walk_dma_path(info)?;
    if let Some(windows) = dma_windows_from_fdt(info)? {
        return match coherency {
            PathCoherency::DeclaredCoherent => bind_windows(info, windows),
            // A declared window set with no coherency declaration cannot be bound
            // from the device tree alone, and the platform answer covers the paths
            // that carry no window at all.
            PathCoherency::Undeclared => Err(OnProbeError::other(format!(
                "[{}] declares dma-ranges but no dma-coherent, so its coherency is unproven and a \
                 platform provider is the only source for it",
                info.node.path()
            ))),
        };
    }
    // No proven window and no conflict: ask the machine that built this
    // transport. The platform owns the whole decision, so its refusal is
    // propagated and its silence is a refusal, never an identity fallback.
    let Some(dma) = crate::platform_dma::fdt_direct_dma(info)? else {
        return Err(OnProbeError::other(format!(
            "[{}] has no proven dma-ranges and the platform proves nothing for it, so its device \
             addresses have no source",
            info.node.path()
        )));
    };
    if dma.info().coherency() != DmaCoherency::Coherent {
        return Err(OnProbeError::other(format!(
            "[{}] was bound by the platform as cache-incoherent, and this block path carries no \
             cache maintenance for its rings or request backing",
            info.node.path()
        )));
    }
    Ok(dma)
}

/// Binds the proven window set of one explicitly coherent requester.
#[cfg(feature = "virtio-blk")]
fn bind_windows(
    info: &FdtInfo<'_>,
    windows: dma_api::DirectWindows,
) -> Result<dma_api::DeviceDma, OnProbeError> {
    let constraints = window_constraint_ceiling(&windows);
    // SAFETY: This runs in the probe of the requester itself. `windows` carries
    // only the fragments the device-tree `dma-ranges` chain proves reachable,
    // `DmaCoherency::Coherent` is what this same path declares, and the
    // constraints are an upper bound derived from those windows.
    unsafe { axklib::dma::bind_direct(windows, DmaCoherency::Coherent, constraints) }.map_err(
        |error| {
            OnProbeError::other(format!(
                "[{}] virtio-blk direct DMA binding failed: {error}",
                info.node.path()
            ))
        },
    )
}

/// What the device tree proves about coherency along one DMA path.
#[cfg(feature = "virtio-blk")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathCoherency {
    /// An explicit `dma-coherent` declaration sits on the path.
    DeclaredCoherent,
    /// Nothing on the path declares coherency, so nothing is proven either way.
    Undeclared,
}

/// Walks the DMA path of one device and reports what it proves about coherency.
///
/// A conflicting fact is refused here, before any window is considered: an IOMMU
/// route, a declared cache-incoherent requester or a hop this resolver cannot
/// follow. Those are conflicts rather than absences, so no weaker source may ever
/// stand in for them.
///
/// `Undeclared` reports a path without any declaration, which is not the same as
/// a coherent one: the architecture default describes the kernel's usual bus, not
/// this requester, so it can never stand in for a declaration.
#[cfg(feature = "virtio-blk")]
fn walk_dma_path(info: &FdtInfo<'_>) -> Result<PathCoherency, OnProbeError> {
    let mut visited = Vec::new();
    let mut coherent = false;
    let mut node = info.node;
    loop {
        if visited.contains(&node.id()) {
            return Err(OnProbeError::other(format!(
                "[{}] DMA path revisits {}, so its hops cannot be ordered",
                info.node.path(),
                node.path()
            )));
        }
        visited.push(node.id());
        for property in ["iommus", "iommu-map", "iommu-map-mask"] {
            if node.as_node().get_property(property).is_some() {
                return Err(OnProbeError::other(format!(
                    "[{}] declares {property} on {}, so its DMA addresses are routed through an \
                     IOMMU",
                    info.node.path(),
                    node.path()
                )));
            }
        }
        if node.as_node().get_property("dma-noncoherent").is_some() {
            return Err(OnProbeError::other(format!(
                "[{}] declares dma-noncoherent on {}, and this block path carries no cache \
                 maintenance for its rings or request backing",
                info.node.path(),
                node.path()
            )));
        }
        coherent |= node.as_node().get_property("dma-coherent").is_some();
        let Some(parent) = strict_dma_parent(info, node)? else {
            break;
        };
        node = parent;
    }
    Ok(if coherent {
        PathCoherency::DeclaredCoherent
    } else {
        PathCoherency::Undeclared
    })
}

/// Returns the next hop of the DMA path of one device tree node.
///
/// A node that declares a `dma-mem` interconnect has to resolve it; the
/// structural parent is only the next hop when no DMA interconnect is declared.
/// Linux tolerates a failed parse by falling back to the structural parent, but
/// this resolver cannot: binding the coherency and windows of a different path
/// would make every device address it programs wrong, so an unresolvable
/// declaration and a half-declared one are both refused.
#[cfg(feature = "virtio-blk")]
fn strict_dma_parent<'a>(
    info: &FdtInfo<'a>,
    node: rdrive::probe::fdt::NodeType<'a>,
) -> Result<Option<rdrive::probe::fdt::NodeType<'a>>, OnProbeError> {
    let names = node.as_node().get_property("interconnect-names");
    let cells = node.as_node().get_property("interconnects");
    let (Some(names), Some(cells)) = (names, cells) else {
        if names.is_some() || cells.is_some() {
            return Err(OnProbeError::other(format!(
                "[{}] declares only one of interconnects / interconnect-names on {}, so its DMA \
                 path cannot be established",
                info.node.path(),
                node.path()
            )));
        }
        return Ok(node.parent());
    };
    if !names.as_str_iter().any(|name| name == "dma-mem") {
        // No DMA interconnect path is declared on this node, so the structural
        // parent is the next hop.
        return Ok(node.parent());
    }
    let provider =
        dma_mem_interconnect_phandle(names.as_str_iter(), cells.get_u32_iter(), |phandle| {
            info.get_by_phandle(rdrive::probe::fdt::Phandle::from(phandle))?
                .as_node()
                .get_property("#interconnect-cells")?
                .get_u32()
        })
        .ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] declares a dma-mem interconnect on {} that cannot be resolved, so its DMA \
                 path is unknown",
                info.node.path(),
                node.path()
            ))
        })?;
    let parent = info
        .get_by_phandle(rdrive::probe::fdt::Phandle::from(provider))
        .ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] dma-mem provider {provider:#x} declared on {} is not present",
                info.node.path(),
                node.path()
            ))
        })?;
    Ok(Some(parent))
}

/// Derives the constraint ceiling of one proven window set.
///
/// The inclusive highest device address any window can produce is rounded up to
/// an all-ones mask, which is a true upper bound on every address the requester
/// may emit: request-shape checks read the mask bitwise, and the window
/// translation still decides which physical pages an allocation receives.
/// Alignment, boundary, segment size and segment count stay unconstrained
/// because the device tree declares no such limit for this requester.
#[cfg(feature = "virtio-blk")]
fn window_constraint_ceiling(windows: &dma_api::DirectWindows) -> dma_api::DmaConstraints {
    let highest = windows
        .windows()
        .iter()
        .map(|window| window.dma_last().as_u64())
        .max()
        .unwrap_or(0);
    let mask = if highest == u64::MAX {
        u64::MAX
    } else {
        (1_u64 << (u64::BITS - highest.leading_zeros())) - 1
    };
    dma_api::DmaConstraints::new(mask)
}

#[cfg(feature = "net")]
pub(crate) fn dma_coherency_from_acpi(info: &AcpiInfo<'_>) -> Result<DmaCoherency, OnProbeError> {
    dma_coherency_from_acpi_cca(info.dma_coherent())
}

#[cfg(any(test, feature = "net", feature = "pci"))]
pub(crate) fn dma_coherency_from_acpi_cca(
    firmware_value: Option<bool>,
) -> Result<DmaCoherency, OnProbeError> {
    match firmware_value {
        Some(true) => Ok(DmaCoherency::Coherent),
        Some(false) => Ok(DmaCoherency::NonCoherent),
        None if !cfg!(target_arch = "aarch64") => Ok(DmaCoherency::Coherent),
        None => Err(OnProbeError::other(
            "ACPI device does not declare _CCA on an architecture that requires it",
        )),
    }
}

pub fn binding_info_from_fdt(info: &FdtInfo<'_>) -> Result<BindingInfo, OnProbeError> {
    Ok(BindingInfo::with_binding_irq(resolve_fdt_irq(info)?))
}

pub fn binding_irq_from_named_fdt_interrupt(
    node: &rdrive::probe::fdt::NodeType<'_>,
    name: &str,
) -> Result<Option<BindingIrq>, OnProbeError> {
    let interrupts = node.interrupts();
    if interrupts.is_empty() {
        return Ok(None);
    }

    let index = node
        .as_node()
        .get_property("interrupt-names")
        .and_then(|prop| prop.as_str_iter().position(|irq_name| irq_name == name))
        .ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] interrupt-names does not contain {name}",
                node.name()
            ))
        })?;
    let interrupt = interrupts.get(index).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{}] interrupt-names entry {name} has no matching interrupts cell",
            node.name()
        ))
    })?;
    let controller =
        rdrive::fdt_phandle_to_device_id(interrupt.interrupt_parent).ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] interrupt-parent {} is not registered",
                node.name(),
                interrupt.interrupt_parent
            ))
        })?;

    Ok(Some(binding_irq_from_fdt_interrupt(
        controller,
        interrupt.specifier.clone(),
    )?))
}

pub fn binding_info_from_acpi(info: &AcpiInfo<'_>) -> Result<BindingInfo, OnProbeError> {
    Ok(BindingInfo::with_binding_irq(
        info.irq_route().map(BindingIrq::from),
    ))
}

pub fn binding_info_from_acpi_route(
    _path: &str,
    route: Option<rdrive::probe::acpi::AcpiGsiRoute>,
) -> Result<BindingInfo, OnProbeError> {
    Ok(BindingInfo::with_binding_irq(route.map(BindingIrq::from)))
}

pub(crate) fn binding_irq_from_fdt_interrupt(
    controller: DeviceId,
    cells: impl Into<Vec<u32>>,
) -> Result<BindingIrq, OnProbeError> {
    rdrive::get::<rdif_intc::Intc>(controller).map_err(|error| {
        OnProbeError::other(format!(
            "FDT interrupt parent {controller:?} is not an available interrupt-controller \
             provider: {error:?}"
        ))
    })?;
    Ok(BindingIrq::fdt_interrupt_with_controller(controller, cells))
}

fn resolve_fdt_irq(info: &FdtInfo<'_>) -> Result<Option<BindingIrq>, OnProbeError> {
    let Some(interrupt) = info.interrupts().into_iter().next() else {
        return Ok(None);
    };
    let controller = info
        .phandle_to_device_id(interrupt.interrupt_parent)
        .ok_or_else(|| {
            OnProbeError::other(format!(
                "interrupt-parent {} is not registered",
                interrupt.interrupt_parent
            ))
        })?;
    Ok(Some(binding_irq_from_fdt_interrupt(
        controller,
        interrupt.specifier,
    )?))
}

#[cfg(test)]
mod dma_coherency_unit_tests {
    use dma_api::DmaCoherency;

    #[test]
    fn platform_fdt_dma_default_matches_linux_supported_architectures() {
        let expected = if cfg!(target_arch = "aarch64") {
            DmaCoherency::NonCoherent
        } else {
            DmaCoherency::Coherent
        };
        assert_eq!(super::platform_default_dma_coherency(), expected);
    }

    #[test]
    fn dma_mem_interconnect_uses_provider_defined_entry_widths() {
        let names = ["cpu-mem", "dma-mem"].into_iter();
        let cells = [1, 0x10, 0x20, 2, 0x30].into_iter();

        let phandle = super::dma_mem_interconnect_phandle(names, cells, |phandle| match phandle {
            1 => Some(2),
            2 => Some(1),
            _ => None,
        });

        assert_eq!(phandle, Some(2));
    }

    #[test]
    fn malformed_dma_mem_interconnect_is_rejected_for_parent_fallback() {
        let names = ["dma-mem"].into_iter();
        let truncated_cells = [2].into_iter();

        assert_eq!(
            super::dma_mem_interconnect_phandle(names, truncated_cells, |_| Some(1)),
            None
        );
    }

    #[test]
    fn explicit_acpi_cca_overrides_architecture_default() {
        assert_eq!(
            super::dma_coherency_from_acpi_cca(Some(true)).unwrap(),
            DmaCoherency::Coherent
        );
        assert_eq!(
            super::dma_coherency_from_acpi_cca(Some(false)).unwrap(),
            DmaCoherency::NonCoherent
        );
    }

    #[test]
    fn missing_acpi_cca_follows_linux_architecture_contract() {
        let result = super::dma_coherency_from_acpi_cca(None);
        if cfg!(target_arch = "aarch64") {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), DmaCoherency::Coherent);
        }
    }
}

#[cfg(feature = "pci")]
pub fn binding_info_from_pci(
    info: rdrive::probe::pci::PciInfo,
    requirement: crate::PciIrqRequirement,
) -> Result<BindingInfo, OnProbeError> {
    let irq = crate::pci::resolve_intx_binding(info)?;
    if irq.is_none() && requirement == crate::PciIrqRequirement::Required {
        return Err(OnProbeError::other(format!(
            "failed to resolve IRQ for PCI endpoint {}",
            info.address
        )));
    }
    Ok(BindingInfo::with_binding_irq(irq))
}

#[cfg(test)]
mod dma_coherency_fdt_tests {
    extern crate std;

    use alloc::{format, vec::Vec};
    use core::ptr::NonNull;
    use std::{string::String, sync::Mutex};

    use dma_api::DmaCoherency;
    use fdt_edit::{Fdt, Node, Property};
    use rdrive::{
        Platform,
        probe::OnProbeError,
        register::{DriverRegister, ProbeFdt, ProbeKind, ProbeLevel, ProbePriority},
    };

    static CAPTURED_COHERENCY: Mutex<Vec<(String, DmaCoherency)>> = Mutex::new(Vec::new());

    static DMA_PROBE_KINDS: &[ProbeKind] = &[ProbeKind::Fdt {
        compatibles: &["test,dma-coherency"],
        on_probe: capture_dma_coherency,
    }];

    fn capture_dma_coherency(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
        CAPTURED_COHERENCY.lock().unwrap().push((
            String::from(probe.info().node.name()),
            super::dma_coherency_from_fdt(probe.info()),
        ));
        Ok(())
    }

    /// Resolved windows of the candidate tagged PCI root reader, per device.
    static CAPTURED_PCI_WINDOWS: Mutex<Vec<(String, CapturedWindows)>> = Mutex::new(Vec::new());

    /// What the production entry answers for the same tagged fixtures.
    static CAPTURED_PCI_GENERIC: Mutex<Vec<(String, CapturedWindows)>> = Mutex::new(Vec::new());

    static PCI_ROOT_PROBE_KINDS: &[ProbeKind] = &[ProbeKind::Fdt {
        compatibles: &["test,pci-root"],
        on_probe: capture_pci_root_windows,
    }];

    /// Captures both entries on one tagged fixture.
    ///
    /// Rdrive claims a node for one probe, so the two answers are recorded here
    /// instead of from two drivers: the production entry still refuses the hop,
    /// while the candidate reader proves the window set for the same node.
    fn capture_pci_root_windows(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
        let info = probe.info();
        let name = String::from(info.node.name());
        CAPTURED_PCI_GENERIC.lock().unwrap().push((
            name.clone(),
            super::dma_windows_from_fdt(info)
                .map_err(|error| format!("{error}"))
                .map(|windows| windows.map(|windows| window_tuples(&windows))),
        ));
        CAPTURED_PCI_WINDOWS.lock().unwrap().push((
            name,
            super::tagged_root_dma_windows_from_fdt(info)
                .map_err(|error| format!("{error}"))
                .map(|windows| windows.map(|windows| window_tuples(&windows))),
        ));
        Ok(())
    }

    /// Builds one candidate tagged-PCI fixture device.
    fn candidate_device(name: &str) -> Node {
        let mut node = Node::new(name);
        node.set_property(string_list_property("compatible", &["test,pci-root"]));
        node
    }

    /// Lists one window set as `(physical start, device start, length)`.
    fn window_tuples(windows: &dma_api::DirectWindows) -> Vec<(u64, u64, u64)> {
        windows
            .windows()
            .iter()
            .map(|window| {
                (
                    window.phys_start().as_u64(),
                    window.dma_start().as_u64(),
                    window.len().get(),
                )
            })
            .collect()
    }

    #[test]
    fn fdt_dma_metadata_resolves_coherency_and_direct_windows() {
        // `rdrive` keeps its flattened device tree in a process-wide `Once`, so
        // the coherency and `dma-ranges` cases must share one fixture and one
        // initialization in this test binary.
        let mut fdt = dma_coherency_fdt();
        add_dma_window_nodes(&mut fdt);
        #[cfg(feature = "virtio-blk")]
        add_virtio_bind_nodes(&mut fdt);
        let encoded = fdt.encode();
        let dtb = std::boxed::Box::leak(encoded.as_ref().to_vec().into_boxed_slice());
        rdrive::init(Platform::Fdt {
            addr: NonNull::new(dtb.as_mut_ptr()).unwrap(),
        })
        .expect("DMA metadata test FDT should initialize");
        rdrive::register_add(DriverRegister {
            name: "ax-driver DMA coherency FDT test",
            level: ProbeLevel::PostKernel,
            priority: ProbePriority::DEFAULT,
            probe_kinds: DMA_PROBE_KINDS,
        });
        rdrive::register_add(DriverRegister {
            name: "ax-driver DMA windows FDT test",
            level: ProbeLevel::PostKernel,
            priority: ProbePriority::DEFAULT,
            probe_kinds: DMA_WINDOW_PROBE_KINDS,
        });
        rdrive::register_add(DriverRegister {
            name: "ax-driver tagged PCI root FDT test",
            level: ProbeLevel::PostKernel,
            priority: ProbePriority::DEFAULT,
            probe_kinds: PCI_ROOT_PROBE_KINDS,
        });
        #[cfg(feature = "virtio-blk")]
        rdrive::register_add(DriverRegister {
            name: "ax-driver virtio-blk DMA binding FDT test",
            level: ProbeLevel::PostKernel,
            priority: ProbePriority::DEFAULT,
            probe_kinds: VIRTIO_BIND_PROBE_KINDS,
        });

        rdrive::probe_all(true).expect("DMA metadata test devices should probe");

        let captured = CAPTURED_COHERENCY.lock().unwrap();
        assert_captured(&captured, "explicit-coherent", DmaCoherency::Coherent);
        assert_captured(&captured, "explicit-noncoherent", DmaCoherency::NonCoherent);
        assert_captured(&captured, "both-properties", DmaCoherency::Coherent);
        assert_captured(&captured, "parent-coherent", DmaCoherency::Coherent);
        assert_captured(&captured, "parent-noncoherent", DmaCoherency::NonCoherent);
        assert_captured(&captured, "dma-mem-over-parent", DmaCoherency::NonCoherent);
        assert_captured(&captured, "device-over-dma-mem", DmaCoherency::Coherent);
        assert_captured(
            &captured,
            "platform-default",
            super::platform_default_dma_coherency(),
        );

        let windows = CAPTURED_WINDOWS.lock().unwrap();
        assert_windows(
            &windows,
            "windows-single-window",
            &[(0x3000_0000, 0x4_0000, 0x1000)],
        );
        assert_windows(
            &windows,
            "windows-layered",
            &[
                (0x1000_0000, 0x0, 0x1000),
                (0x1000_8000, 0x8000, 0x1000),
                (0x1000_f000, 0x2_0000, 0x1000),
            ],
        );
        assert_no_windows(&windows, "windows-empty-ranges");
        assert_no_windows(&windows, "windows-undeclared");
        assert_rejected(
            &windows,
            "windows-truncated",
            &["not a whole number", "truncated-ranges-bus"],
        );
        assert_rejected(
            &windows,
            "windows-tagged-address",
            &["declares 3 cells", "tagged-ranges-bus"],
        );
        assert_rejected(
            &windows,
            "windows-zero-length",
            &["zero length", "zero-length-ranges-bus"],
        );
        assert_rejected(
            &windows,
            "windows-overlap",
            &["overlapping child ranges", "overlapping-ranges-bus"],
        );
        assert_rejected(
            &windows,
            "windows-dma-mem-parent",
            &["dma-mem interconnect path", "dma-mem-peer"],
        );
        assert_rejected(&windows, "windows-cycle", &["revisits", "cycle-bus"]);
        assert_rejected(
            &windows,
            "windows-pci-hop",
            &[
                "cannot be described across the tagged PCI bus",
                "pci-window-bus",
            ],
        );
        // The production entry keeps refusing every tagged hop that declares a
        // window, so a virtio-mmio transport can never be bound from a PCI root's
        // translation. The candidate reader below is the only path that reads it,
        // and it runs on the very same nodes.
        let pci_generic = CAPTURED_PCI_GENERIC.lock().unwrap();
        assert_rejected(
            &pci_generic,
            "windows-pci-root32",
            &[
                "is a tagged PCI bus, so its dma-ranges child addresses",
                "pci-ranged-bus",
            ],
        );
        assert_rejected(
            &pci_generic,
            "windows-pci-bridge",
            &[
                "is a tagged PCI bus, so its dma-ranges child addresses",
                "pci-bridge-root",
            ],
        );
        assert_rejected(
            &pci_generic,
            "windows-pci-own-layer",
            &[
                "is a tagged PCI bus, so its dma-ranges child addresses",
                "pci-own-root",
            ],
        );
        drop(pci_generic);

        let pci = CAPTURED_PCI_WINDOWS.lock().unwrap();
        assert_windows(
            &pci,
            "windows-pci-root32",
            &[(0x8000_0000, 0x8000_0000, 0x1_0000)],
        );
        assert_windows(
            &pci,
            "windows-pci-root64",
            &[(0x2_0000_0000, 0x2_0000_0000, 0x1000)],
        );
        assert_rejected(
            &pci,
            "windows-pci-io",
            &["declares PCI I/O space", "pci-io-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-config",
            &["declares PCI configuration space", "pci-config-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-reserved",
            &["sets reserved PCI address bits", "pci-reserved-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-tag-bits",
            &["that state a relocation or aliasing", "pci-tag-bits-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-selector",
            &["selects one PCI device or register", "pci-selector-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-high-mid",
            &["may not need the high 32 bits", "pci-high-mid-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-width",
            &["#size-cells declares 1 cells", "pci-width-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-widthless",
            &["does not declare #address-cells", "pci-widthless-parent"],
        );
        assert_rejected(
            &pci,
            "windows-pci-bridge",
            &["crosses two tagged PCI buses", "pci-bridge-bus"],
        );
        assert_rejected(
            &pci,
            "windows-pci-remote",
            &["only a PCI root that directly parents", "pci-remote-root"],
        );
        assert_rejected(
            &pci,
            "windows-pci-own-layer",
            &[
                "declares its own dma-ranges below the tagged PCI root",
                "pci-own-root",
            ],
        );
        drop(pci);
        assert_rejected(
            &windows,
            "windows-narrow-overflow",
            &["does not fit", "narrow-overflow-bus"],
        );
        assert_windows(
            &windows,
            "windows-narrow-identity",
            &[
                (0x1_0000_0000, 0x0001_0000, 0x1000),
                (0x2_0000_0000, 0x8000_0000, 0x8000_0000),
            ],
        );
        assert_windows(
            &windows,
            "windows-high-child",
            &[(0x10_0000, 0x1_0000_0000, 0x1000)],
        );
        drop(windows);

        #[cfg(feature = "virtio-blk")]
        {
            let bindings = CAPTURED_BINDINGS.lock().unwrap();
            // A coherent device with one proven window is the only shape this
            // binder accepts, and its ceiling is the highest device address that
            // window can produce.
            assert_binding_mask(&bindings, "bind-coherent-window", 0xfff);
            // Everything else is refused instead of being repaired by a guess.
            assert_binding_rejected(
                &bindings,
                "bind-no-declaration",
                &["declares dma-ranges but no dma-coherent"],
            );
            // A path with no window is not refused for the missing declaration: it
            // reaches the platform provider, which proves nothing in this binary.
            assert_binding_rejected(
                &bindings,
                "bind-no-window",
                &["platform proves nothing for it"],
            );
            // A declared incoherent requester is a conflict: it is refused before
            // its window is considered.
            assert_binding_rejected(
                &bindings,
                "bind-noncoherent",
                &["declares dma-noncoherent", "no cache maintenance"],
            );
            assert_binding_rejected(&bindings, "bind-routed-iommu", &["routed through an IOMMU"]);
            assert_binding_rejected(
                &bindings,
                "bind-unresolved-hop",
                &["dma-mem interconnect", "cannot be resolved"],
            );
            // A coherent transport under a tagged PCI root is refused by the
            // window reader itself, so the binder never asks the platform.
            assert_binding_refused_by_windows(
                &bindings,
                "windows-pci-root32-bind",
                "is a tagged PCI bus, so its dma-ranges child addresses",
            );
        }
    }

    fn dma_coherency_fdt() -> Fdt {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();

        let explicit_coherent_parent = fdt.add_node(root, Node::new("coherent-override-bus"));
        fdt.node_mut(explicit_coherent_parent)
            .unwrap()
            .set_property(empty_property("dma-noncoherent"));
        let explicit_coherent =
            fdt.add_node(explicit_coherent_parent, dma_device("explicit-coherent"));
        fdt.node_mut(explicit_coherent)
            .unwrap()
            .set_property(empty_property("dma-coherent"));

        let explicit_noncoherent_parent = fdt.add_node(root, Node::new("noncoherent-override-bus"));
        fdt.node_mut(explicit_noncoherent_parent)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        let explicit_noncoherent = fdt.add_node(
            explicit_noncoherent_parent,
            dma_device("explicit-noncoherent"),
        );
        fdt.node_mut(explicit_noncoherent)
            .unwrap()
            .set_property(empty_property("dma-noncoherent"));

        let both_properties = fdt.add_node(root, dma_device("both-properties"));
        fdt.node_mut(both_properties)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        fdt.node_mut(both_properties)
            .unwrap()
            .set_property(empty_property("dma-noncoherent"));

        let coherent_parent = fdt.add_node(root, Node::new("coherent-parent-bus"));
        fdt.node_mut(coherent_parent)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        fdt.add_node(coherent_parent, dma_device("parent-coherent"));

        let noncoherent_parent = fdt.add_node(root, Node::new("noncoherent-parent-bus"));
        fdt.node_mut(noncoherent_parent)
            .unwrap()
            .set_property(empty_property("dma-noncoherent"));
        fdt.add_node(noncoherent_parent, dma_device("parent-noncoherent"));

        let dma_mem = fdt.add_node(root, Node::new("dma-memory-provider"));
        fdt.node_mut(dma_mem)
            .unwrap()
            .set_property(u32_property("phandle", &[1]));
        fdt.node_mut(dma_mem)
            .unwrap()
            .set_property(u32_property("#interconnect-cells", &[1]));
        fdt.node_mut(dma_mem)
            .unwrap()
            .set_property(empty_property("dma-noncoherent"));

        let dma_mem_parent = fdt.add_node(root, Node::new("dma-mem-parent-bus"));
        fdt.node_mut(dma_mem_parent)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        let dma_mem_over_parent = fdt.add_node(dma_mem_parent, dma_device("dma-mem-over-parent"));
        set_dma_mem_path(&mut fdt, dma_mem_over_parent, 1);

        let device_over_dma_mem = fdt.add_node(dma_mem_parent, dma_device("device-over-dma-mem"));
        fdt.node_mut(device_over_dma_mem)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        set_dma_mem_path(&mut fdt, device_over_dma_mem, 1);

        fdt.add_node(root, dma_device("platform-default"));
        fdt
    }

    fn dma_device(name: &str) -> Node {
        let mut node = Node::new(name);
        node.set_property(string_list_property("compatible", &["test,dma-coherency"]));
        node
    }

    fn set_dma_mem_path(fdt: &mut Fdt, node: usize, phandle: u32) {
        fdt.node_mut(node)
            .unwrap()
            .set_property(string_list_property("interconnect-names", &["dma-mem"]));
        fdt.node_mut(node)
            .unwrap()
            .set_property(u32_property("interconnects", &[phandle, 0]));
    }

    /// Result of the virtio-blk binder for one probed device.
    #[cfg(feature = "virtio-blk")]
    type CapturedBinding = (String, Result<(DmaCoherency, u64), String>);

    #[cfg(feature = "virtio-blk")]
    static CAPTURED_BINDINGS: Mutex<Vec<CapturedBinding>> = Mutex::new(Vec::new());

    #[cfg(feature = "virtio-blk")]
    static VIRTIO_BIND_PROBE_KINDS: &[ProbeKind] = &[ProbeKind::Fdt {
        compatibles: &["test,virtio-bind"],
        on_probe: capture_virtio_binding,
    }];

    #[cfg(feature = "virtio-blk")]
    fn capture_virtio_binding(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
        let binding = super::bind_virtio_mmio_dma(probe.info())
            .map(|dma| (dma.info().coherency(), dma.info().constraints().addr_mask))
            .map_err(|error| format!("{error}"));
        CAPTURED_BINDINGS
            .lock()
            .unwrap()
            .push((String::from(probe.info().node.name()), binding));
        Ok(())
    }

    /// Adds the devices the virtio-blk binder has to accept or refuse.
    #[cfg(feature = "virtio-blk")]
    fn add_virtio_bind_nodes(fdt: &mut Fdt) {
        let root = fdt.root_id();
        let bus = fdt.add_node(root, Node::new("virtio-bind-bus"));
        set_cells(fdt, bus, "#address-cells", &[2]);
        set_cells(fdt, bus, "#size-cells", &[2]);
        set_cells(fdt, bus, "dma-ranges", &[0, 0x0, 0, 0x4000_0000, 0, 0x1000]);

        // The only shape the binder accepts: one proven window under an explicit
        // coherent declaration.
        let coherent = fdt.add_node(bus, bind_device("bind-coherent-window"));
        fdt.node_mut(coherent)
            .unwrap()
            .set_property(empty_property("dma-coherent"));

        // Same window, but no declaration: coherency stays unproven.
        fdt.add_node(bus, bind_device("bind-no-declaration"));

        // No window anywhere on its path and no declaration either: only the
        // platform can prove this transport, and no provider is installed in this
        // test binary.
        fdt.add_node(root, bind_device("bind-no-window"));

        let noncoherent = fdt.add_node(bus, bind_device("bind-noncoherent"));
        fdt.node_mut(noncoherent)
            .unwrap()
            .set_property(empty_property("dma-noncoherent"));

        // Same window, but its device addresses are routed by an IOMMU.
        let routed = fdt.add_node(bus, bind_device("bind-routed-iommu"));
        fdt.node_mut(routed)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        fdt.node_mut(routed)
            .unwrap()
            .set_property(u32_property("iommus", &[7, 1]));

        // Same window, but the declared dma-mem hop cannot be resolved: its
        // provider carries no `#interconnect-cells`.
        let untyped = fdt.add_node(root, Node::new("dma-mem-untyped-provider"));
        fdt.node_mut(untyped)
            .unwrap()
            .set_property(u32_property("phandle", &[7]));
        let unresolved = fdt.add_node(bus, bind_device("bind-unresolved-hop"));
        fdt.node_mut(unresolved)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        set_dma_mem_path(fdt, unresolved, 7);
    }

    #[cfg(feature = "virtio-blk")]
    fn bind_device(name: &str) -> Node {
        let mut node = Node::new(name);
        node.set_property(string_list_property("compatible", &["test,virtio-bind"]));
        node
    }

    #[cfg(feature = "virtio-blk")]
    fn captured_binding<'a>(
        bindings: &'a [CapturedBinding],
        name: &str,
    ) -> Option<&'a Result<(DmaCoherency, u64), String>> {
        bindings
            .iter()
            .find_map(|(node, binding)| (node == name).then_some(binding))
    }

    #[cfg(feature = "virtio-blk")]
    fn assert_binding_mask(bindings: &[CapturedBinding], name: &str, expected_mask: u64) {
        match captured_binding(bindings, name) {
            Some(Ok((DmaCoherency::Coherent, mask))) => {
                assert_eq!(*mask, expected_mask, "unexpected ceiling for {name}");
            }
            other => panic!("expected a coherent binding for {name}, got {other:?}"),
        }
    }

    #[cfg(feature = "virtio-blk")]
    fn assert_binding_rejected(bindings: &[CapturedBinding], name: &str, expected: &[&str]) {
        match captured_binding(bindings, name) {
            Some(Err(error)) => {
                for fragment in expected {
                    assert!(
                        error.contains(fragment),
                        "error for {name} does not mention {fragment}: {error}"
                    );
                }
            }
            other => panic!("expected {name} to be rejected, got {other:?}"),
        }
    }

    /// Asserts one binder refusal comes from the window reader, not the platform.
    ///
    /// The platform provider answers only for paths that prove nothing, so an error
    /// mentioning its refusal would mean the tagged window was ignored instead of
    /// being refused on its own.
    #[cfg(feature = "virtio-blk")]
    fn assert_binding_refused_by_windows(bindings: &[CapturedBinding], name: &str, expected: &str) {
        match captured_binding(bindings, name) {
            Some(Err(error)) => {
                assert!(
                    error.contains(expected),
                    "error for {name} does not mention {expected}: {error}"
                );
                assert!(
                    !error.contains("platform proves nothing for it"),
                    "error for {name} reached the platform instead of refusing the window: {error}"
                );
            }
            other => panic!("expected {name} to be rejected, got {other:?}"),
        }
    }

    fn assert_captured(captured: &[(String, DmaCoherency)], name: &str, expected: DmaCoherency) {
        let actual = captured
            .iter()
            .find_map(|(node, coherency)| (node == name).then_some(*coherency));
        assert_eq!(actual, Some(expected), "unexpected coherency for {name}");
    }

    fn empty_property(name: &str) -> Property {
        Property::new(name, Vec::new())
    }

    fn u32_property(name: &str, values: &[u32]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(&value.to_be_bytes());
        }
        Property::new(name, data)
    }

    fn string_list_property(name: &str, values: &[&str]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        Property::new(name, data)
    }

    type CapturedWindows = Result<Option<Vec<(u64, u64, u64)>>, String>;

    /// Resolved windows per device as `(physical start, device start, length)`.
    static CAPTURED_WINDOWS: Mutex<Vec<(String, CapturedWindows)>> = Mutex::new(Vec::new());

    static DMA_WINDOW_PROBE_KINDS: &[ProbeKind] = &[ProbeKind::Fdt {
        compatibles: &["test,dma-windows"],
        on_probe: capture_dma_windows,
    }];

    fn capture_dma_windows(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
        let info = probe.info();
        let captured = super::dma_windows_from_fdt(info)
            .map_err(|error| format!("{error}"))
            .map(|windows| {
                windows.map(|windows| {
                    windows
                        .windows()
                        .iter()
                        .map(|window| {
                            (
                                window.phys_start().as_u64(),
                                window.dma_start().as_u64(),
                                window.len().get(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
            });
        CAPTURED_WINDOWS
            .lock()
            .unwrap()
            .push((String::from(info.node.name()), captured));
        Ok(())
    }

    fn assert_windows(
        captured: &[(String, CapturedWindows)],
        name: &str,
        expected: &[(u64, u64, u64)],
    ) {
        match captured_windows(captured, name) {
            Some(Ok(Some(windows))) => {
                assert_eq!(
                    windows.as_slice(),
                    expected,
                    "unexpected windows for {name}"
                )
            }
            Some(other) => panic!("{name} did not resolve direct windows: {other:?}"),
            None => panic!("{name} was not probed"),
        }
    }

    fn assert_no_windows(captured: &[(String, CapturedWindows)], name: &str) {
        match captured_windows(captured, name) {
            Some(Ok(None)) => {}
            Some(other) => panic!("{name} unexpectedly resolved direct windows: {other:?}"),
            None => panic!("{name} was not probed"),
        }
    }

    fn assert_rejected(
        captured: &[(String, CapturedWindows)],
        name: &str,
        expected_fragments: &[&str],
    ) {
        match captured_windows(captured, name) {
            Some(Err(message)) => {
                for fragment in expected_fragments {
                    assert!(
                        message.contains(fragment),
                        "{name} rejection {message:?} does not mention {fragment:?}"
                    );
                }
            }
            Some(other) => panic!("{name} was not rejected: {other:?}"),
            None => panic!("{name} was not probed"),
        }
    }

    fn captured_windows<'a>(
        captured: &'a [(String, CapturedWindows)],
        name: &str,
    ) -> Option<&'a CapturedWindows> {
        captured
            .iter()
            .find_map(|(node, windows)| (node == name).then_some(windows))
    }

    /// Adds the `dma-ranges` cases to the coherency tree.
    fn add_dma_window_nodes(fdt: &mut Fdt) {
        let root = fdt.root_id();
        set_cells(fdt, root, "#address-cells", &[2]);
        set_cells(fdt, root, "#size-cells", &[2]);

        // One layer with mixed widths: this bus declares a single child address
        // cell and a single size cell, so only the parent address keeps the two
        // cells its own parent declares.
        let narrow = fdt.add_node(root, Node::new("narrow-cell-bus"));
        set_cells(fdt, narrow, "#address-cells", &[1]);
        set_cells(fdt, narrow, "#size-cells", &[1]);
        set_cells(
            fdt,
            narrow,
            "dma-ranges",
            &[0x4_0000, 0x0000, 0x3000_0000, 0x1000],
        );
        fdt.add_node(narrow, window_device("windows-single-window"));

        // Two layers. The lower layer maps two fragments the middle bus covers
        // completely, one it covers only partially, and one it cannot reach.
        let middle = fdt.add_node(root, Node::new("dma-bus-mid"));
        set_cells(fdt, middle, "#address-cells", &[2]);
        set_cells(fdt, middle, "#size-cells", &[2]);
        set_cells(
            fdt,
            middle,
            "dma-ranges",
            &[0, 0x10_0000, 0, 0x1000_0000, 0, 0x1_0000],
        );

        let low = fdt.add_node(middle, Node::new("dma-bus-low"));
        set_cells(fdt, low, "#address-cells", &[2]);
        set_cells(fdt, low, "#size-cells", &[2]);
        set_cells(
            fdt,
            low,
            "dma-ranges",
            &[
                0, 0x0_0000, 0, 0x10_0000, 0, 0x1000, // inside the middle bus
                0, 0x0_8000, 0, 0x10_8000, 0, 0x1000, // inside the middle bus
                0, 0x2_0000, 0, 0x10_f000, 0, 0x4000, // partially covered
                0, 0x3_0000, 0, 0x20_0000, 0, 0x1000, // unreachable
            ],
        );
        fdt.add_node(low, window_device("windows-layered"));

        // An explicit empty property says this link needs no translation step.
        let empty = fdt.add_node(root, Node::new("empty-ranges-bus"));
        set_cells(fdt, empty, "#address-cells", &[2]);
        set_cells(fdt, empty, "#size-cells", &[2]);
        fdt.node_mut(empty)
            .unwrap()
            .set_property(empty_property("dma-ranges"));
        fdt.add_node(empty, window_device("windows-empty-ranges"));

        // Nothing on this path declares a translation.
        fdt.add_node(root, window_device("windows-undeclared"));

        let truncated = fdt.add_node(root, Node::new("truncated-ranges-bus"));
        set_cells(fdt, truncated, "#address-cells", &[2]);
        set_cells(fdt, truncated, "#size-cells", &[2]);
        set_cells(fdt, truncated, "dma-ranges", &[0, 0x1_0000, 0, 0x2_0000, 0]);
        fdt.add_node(truncated, window_device("windows-truncated"));

        let tagged = fdt.add_node(root, Node::new("tagged-ranges-bus"));
        set_cells(fdt, tagged, "#address-cells", &[3]);
        set_cells(fdt, tagged, "#size-cells", &[2]);
        set_cells(
            fdt,
            tagged,
            "dma-ranges",
            &[0x0200_0000, 0, 0x40_0000, 0, 0x40_0000, 0, 0x1_0000],
        );
        fdt.add_node(tagged, window_device("windows-tagged-address"));

        let zero = fdt.add_node(root, Node::new("zero-length-ranges-bus"));
        set_cells(fdt, zero, "#address-cells", &[2]);
        set_cells(fdt, zero, "#size-cells", &[2]);
        set_cells(fdt, zero, "dma-ranges", &[0, 0x1_0000, 0, 0x2_0000, 0, 0]);
        fdt.add_node(zero, window_device("windows-zero-length"));

        let overlapping = fdt.add_node(root, Node::new("overlapping-ranges-bus"));
        set_cells(fdt, overlapping, "#address-cells", &[2]);
        set_cells(fdt, overlapping, "#size-cells", &[2]);
        set_cells(
            fdt,
            overlapping,
            "dma-ranges",
            &[
                0, 0x1_0000, 0, 0x2_0000, 0, 0x1000, //
                0, 0x1_0800, 0, 0x3_0000, 0, 0x1000,
            ],
        );
        fdt.add_node(overlapping, window_device("windows-overlap"));

        // A dma-mem interconnect path leaves the parent address width
        // unspecified, so the resolver refuses instead of using the tree parent.
        let peer = fdt.add_node(root, Node::new("dma-mem-peer"));
        set_cells(fdt, peer, "phandle", &[0x21]);
        set_cells(fdt, peer, "#interconnect-cells", &[1]);
        let ranged = fdt.add_node(root, window_device("windows-dma-mem-parent"));
        set_cells(fdt, ranged, "#address-cells", &[2]);
        set_cells(fdt, ranged, "#size-cells", &[2]);
        set_cells(
            fdt,
            ranged,
            "dma-ranges",
            &[0, 0x1_0000, 0, 0x2_0000, 0, 0x1000],
        );
        set_strings(fdt, ranged, "interconnect-names", &["dma-mem"]);
        set_cells(fdt, ranged, "interconnects", &[0x21, 0]);

        // Two buses pointing at each other through dma-mem close a cycle.
        let cycle_first = fdt.add_node(root, Node::new("cycle-bus"));
        set_cells(fdt, cycle_first, "phandle", &[0x22]);
        set_cells(fdt, cycle_first, "#interconnect-cells", &[1]);
        set_strings(fdt, cycle_first, "interconnect-names", &["dma-mem"]);
        set_cells(fdt, cycle_first, "interconnects", &[0x23, 0]);

        let cycle_second = fdt.add_node(root, Node::new("cycle-peer"));
        set_cells(fdt, cycle_second, "phandle", &[0x23]);
        set_cells(fdt, cycle_second, "#interconnect-cells", &[1]);
        set_strings(fdt, cycle_second, "interconnect-names", &["dma-mem"]);
        set_cells(fdt, cycle_second, "interconnects", &[0x22, 0]);

        let cycle_device = fdt.add_node(root, window_device("windows-cycle"));
        set_strings(fdt, cycle_device, "interconnect-names", &["dma-mem"]);
        set_cells(fdt, cycle_device, "interconnects", &[0x22, 0]);

        // A numeric window above a tagged PCI hop cannot describe the PCI
        // clients below it, even though the hop declares no dma-ranges.
        let numeric_above = fdt.add_node(root, Node::new("numeric-window-bus"));
        set_cells(fdt, numeric_above, "#address-cells", &[2]);
        set_cells(fdt, numeric_above, "#size-cells", &[2]);
        set_cells(
            fdt,
            numeric_above,
            "dma-ranges",
            &[0, 0x40_0000, 0, 0x8000_0000, 0, 0x1000],
        );
        let pci_hop = fdt.add_node(numeric_above, Node::new("pci-window-bus"));
        set_strings(fdt, pci_hop, "device_type", &["pci"]);
        set_cells(fdt, pci_hop, "#address-cells", &[3]);
        set_cells(fdt, pci_hop, "#size-cells", &[2]);
        fdt.add_node(pci_hop, window_device("windows-pci-hop"));

        // A tagged bus forces its own widths, so this root declares none and its
        // entry is still read as three address cells and two size cells. The
        // device also asks the virtio-blk binder, and the root is coherent, so the
        // fixture is the shape that binder would accept if it read a tagged window.
        let pci_ranged = fdt.add_node(root, Node::new("pci-ranged-bus"));
        set_strings(fdt, pci_ranged, "device_type", &["pci"]);
        fdt.node_mut(pci_ranged)
            .unwrap()
            .set_property(empty_property("dma-coherent"));
        set_cells(
            fdt,
            pci_ranged,
            "dma-ranges",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000, // 32-bit memory tag, bus address
                0x0,
                0x8000_0000, // CPU address
                0x0,
                0x1_0000, // length
            ],
        );
        fdt.add_node(pci_ranged, candidate_device("windows-pci-root32"));
        // The same shape, asked of the virtio-blk binder: it must refuse the hop
        // instead of binding a PCI root's translation to a memory-mapped transport.
        #[cfg(feature = "virtio-blk")]
        fdt.add_node(pci_ranged, bind_device("windows-pci-root32-bind"));

        // A 64-bit memory tag carries the bus address in both numeric cells.
        let pci_wide = fdt.add_node(root, Node::new("pci-wide-bus"));
        set_strings(fdt, pci_wide, "device_type", &["pci"]);
        set_cells(fdt, pci_wide, "#address-cells", &[3]);
        set_cells(fdt, pci_wide, "#size-cells", &[2]);
        set_cells(
            fdt,
            pci_wide,
            "dma-ranges",
            &[
                0x0300_0000,
                0x0000_0002,
                0x0000_0000, // 64-bit memory tag, bus address
                0x0000_0002,
                0x0000_0000, // CPU address
                0x0,
                0x1000, // length
            ],
        );
        fdt.add_node(pci_wide, candidate_device("windows-pci-root64"));

        // Only a memory space class can carry a DMA address.
        add_pci_tag_case(
            fdt,
            "pci-io-bus",
            &[0x0100_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
            "windows-pci-io",
        );
        add_pci_tag_case(
            fdt,
            "pci-config-bus",
            &[0x0000_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
            "windows-pci-config",
        );

        // A tag that sets reserved bits or selects one device does not describe
        // the whole root bus.
        add_pci_tag_case(
            fdt,
            "pci-reserved-bus",
            &[0x0600_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
            "windows-pci-reserved",
        );
        add_pci_tag_case(
            fdt,
            "pci-selector-bus",
            &[0x0201_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
            "windows-pci-selector",
        );
        // Bits 31 and 29 state a relocation or aliasing this reader cannot honour.
        add_pci_tag_case(
            fdt,
            "pci-tag-bits-bus",
            &[0x8200_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
            "windows-pci-tag-bits",
        );

        // A 32-bit memory class may not carry an address above `u32::MAX`.
        add_pci_tag_case(
            fdt,
            "pci-high-mid-bus",
            &[0x0200_0000, 0x1, 0x0, 0x0, 0x8000_0000, 0x0, 0x1000],
            "windows-pci-high-mid",
        );

        // A PCI bus always uses three address cells and two size cells, so a
        // disagreeing declaration would misread every entry.
        let pci_width = fdt.add_node(root, Node::new("pci-width-bus"));
        set_strings(fdt, pci_width, "device_type", &["pci"]);
        set_cells(fdt, pci_width, "#address-cells", &[3]);
        set_cells(fdt, pci_width, "#size-cells", &[1]);
        set_cells(
            fdt,
            pci_width,
            "dma-ranges",
            &[0x0200_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x1000],
        );
        fdt.add_node(pci_width, candidate_device("windows-pci-width"));

        // A tagged chain may not leave a width implicit: Linux would inherit the
        // ancestor declaration where this reader falls back to the DTSpec default.
        let widthless_parent = fdt.add_node(root, Node::new("pci-widthless-parent"));
        let widthless_root = fdt.add_node(widthless_parent, Node::new("pci-widthless-root"));
        set_strings(fdt, widthless_root, "device_type", &["pci"]);
        set_cells(
            fdt,
            widthless_root,
            "dma-ranges",
            &[0x0200_0000, 0x0, 0x8000_0000, 0x0, 0x8000_0000, 0x0, 0x1000],
        );
        fdt.add_node(widthless_root, candidate_device("windows-pci-widthless"));

        // A requester behind a PCI bridge: the bridge is tagged and declares
        // nothing, and the root above it is not the requester's own root.
        let bridge_root = fdt.add_node(root, Node::new("pci-bridge-root"));
        set_strings(fdt, bridge_root, "device_type", &["pci"]);
        set_cells(fdt, bridge_root, "#address-cells", &[3]);
        set_cells(fdt, bridge_root, "#size-cells", &[2]);
        set_cells(
            fdt,
            bridge_root,
            "dma-ranges",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        let bridge = fdt.add_node(bridge_root, Node::new("pci-bridge-bus"));
        set_strings(fdt, bridge, "device_type", &["pci"]);
        set_cells(fdt, bridge, "#address-cells", &[3]);
        set_cells(fdt, bridge, "#size-cells", &[2]);
        fdt.add_node(bridge, candidate_device("windows-pci-bridge"));

        // A tagged root that does not parent the requester directly cannot
        // describe it: the bus in between is not translated by its declaration.
        let remote_root = fdt.add_node(root, Node::new("pci-remote-root"));
        set_strings(fdt, remote_root, "device_type", &["pci"]);
        set_cells(fdt, remote_root, "#address-cells", &[3]);
        set_cells(fdt, remote_root, "#size-cells", &[2]);
        set_cells(
            fdt,
            remote_root,
            "dma-ranges",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        let below_pci = fdt.add_node(remote_root, Node::new("numeric-below-pci"));
        set_cells(fdt, below_pci, "#address-cells", &[2]);
        set_cells(fdt, below_pci, "#size-cells", &[2]);
        fdt.add_node(below_pci, candidate_device("windows-pci-remote"));

        // A requester-side layer cannot sit inside the PCI address space: its
        // parent side would then have to be a tagged PCI address.
        let own_root = fdt.add_node(root, Node::new("pci-own-root"));
        set_strings(fdt, own_root, "device_type", &["pci"]);
        set_cells(
            fdt,
            own_root,
            "dma-ranges",
            &[
                0x0200_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x8000_0000,
                0x0,
                0x1_0000,
            ],
        );
        let own_layer = fdt.add_node(own_root, candidate_device("windows-pci-own-layer"));
        set_cells(fdt, own_layer, "#address-cells", &[2]);
        set_cells(fdt, own_layer, "#size-cells", &[2]);
        set_cells(
            fdt,
            own_layer,
            "dma-ranges",
            &[0, 0x1_0000, 0, 0x2_0000, 0, 0x1000],
        );

        // One child address cell cannot describe a range that ends above
        // `u32::MAX`.
        let narrow_overflow = fdt.add_node(root, Node::new("narrow-overflow-bus"));
        set_cells(fdt, narrow_overflow, "#address-cells", &[1]);
        set_cells(fdt, narrow_overflow, "#size-cells", &[1]);
        set_cells(
            fdt,
            narrow_overflow,
            "dma-ranges",
            &[0xffff_f000, 0x0000, 0x0000, 0x2000],
        );
        fdt.add_node(narrow_overflow, window_device("windows-narrow-overflow"));

        // A pure 64-bit upstream window reaching a bus with a single child
        // address cell: only the part that bus can express survives, the
        // fragment that starts above `u32::MAX` is unreachable, and the
        // surviving windows stay separate.
        let wide_window = fdt.add_node(root, Node::new("wide-window-bus"));
        set_cells(fdt, wide_window, "#address-cells", &[2]);
        set_cells(fdt, wide_window, "#size-cells", &[2]);
        set_cells(
            fdt,
            wide_window,
            "dma-ranges",
            &[
                0,
                0x0001_0000,
                0x1,
                0x0000_0000,
                0,
                0x1000, // whole range reachable
                0,
                0x8000_0000,
                0x2,
                0x0000_0000,
                0x1,
                0x0000_0000, // crosses 4 GiB
                0x2,
                0x0000_0000,
                0x3,
                0x0000_0000,
                0,
                0x1000, // above 4 GiB only
            ],
        );
        let narrow_identity = fdt.add_node(wide_window, Node::new("narrow-identity-bus"));
        set_cells(fdt, narrow_identity, "#address-cells", &[1]);
        set_cells(fdt, narrow_identity, "#size-cells", &[1]);
        fdt.add_node(narrow_identity, window_device("windows-narrow-identity"));

        // The narrow limit above a layer applies to the parent addresses it
        // translates onto, not to its child addresses: a high child address may
        // legally map onto a low physical address and must survive the two-cell
        // identity link below it.
        let top_identity = fdt.add_node(root, Node::new("top-identity-bus"));
        set_cells(fdt, top_identity, "#address-cells", &[1]);
        set_cells(fdt, top_identity, "#size-cells", &[1]);
        let high_child = fdt.add_node(top_identity, Node::new("high-child-bus"));
        set_cells(fdt, high_child, "#address-cells", &[2]);
        set_cells(fdt, high_child, "#size-cells", &[2]);
        set_cells(
            fdt,
            high_child,
            "dma-ranges",
            &[0x1, 0x0000_0000, 0x0010_0000, 0, 0x1000],
        );
        let two_cell_identity = fdt.add_node(high_child, Node::new("two-cell-identity-bus"));
        set_cells(fdt, two_cell_identity, "#address-cells", &[2]);
        set_cells(fdt, two_cell_identity, "#size-cells", &[2]);
        fdt.add_node(two_cell_identity, window_device("windows-high-child"));
    }

    fn window_device(name: &str) -> Node {
        let mut node = Node::new(name);
        node.set_property(string_list_property("compatible", &["test,dma-windows"]));
        node
    }

    /// Adds one tagged PCI root with one `dma-ranges` entry and one requester.
    fn add_pci_tag_case(fdt: &mut Fdt, name: &str, dma_ranges: &[u32], device: &str) {
        let root = fdt.root_id();
        let bus = fdt.add_node(root, Node::new(name));
        set_strings(fdt, bus, "device_type", &["pci"]);
        set_cells(fdt, bus, "#address-cells", &[3]);
        set_cells(fdt, bus, "#size-cells", &[2]);
        set_cells(fdt, bus, "dma-ranges", dma_ranges);
        fdt.add_node(bus, candidate_device(device));
    }

    fn set_cells(fdt: &mut Fdt, node: usize, name: &str, values: &[u32]) {
        fdt.node_mut(node)
            .unwrap()
            .set_property(u32_property(name, values));
    }

    fn set_strings(fdt: &mut Fdt, node: usize, name: &str, values: &[&str]) {
        fdt.node_mut(node)
            .unwrap()
            .set_property(string_list_property(name, values));
    }
}
