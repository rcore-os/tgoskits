//! The firmware view one enumerated PCI endpoint owns for DMA.
//!
//! These readers answer what the device tree says about one requester: which node
//! the enumerating root still is, which child declares the enumerated function, and
//! what coherency that requester's own DMA chain declares. They decide nothing
//! about windows or bindings, so any caller that owns a requester can use their
//! answers as evidence, and every answer is either declared or refused.

use alloc::{format, vec::Vec};

use dma_api::{DirectWindows, DmaCoherency, DmaConstraints};
use rdrive::probe::{
    OnProbeError,
    fdt::{NodeId, NodeType, Phandle, Status},
    pci::PciAddress,
};

use crate::binding_resolver::dma_mem_interconnect_phandle;

/// The immutable facts one published direct binding was proven for.
///
/// A window keeps both sides of its translation and its length, in the canonical
/// order [`DirectWindows`] validates, so the same device interval mapped onto a
/// different host address is a different contract and never the same binding. The
/// ceiling travels with the windows because it is derived from them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProvenBinding {
    /// `(device start, host start, length)` per window, ordered as the window set.
    windows: Vec<(u64, u64, u64)>,
    /// Address ceiling derived from those windows.
    ceiling: DmaConstraints,
}

impl ProvenBinding {
    /// Captures what `windows` and `ceiling` state about one requester.
    pub(crate) fn new(windows: &DirectWindows, ceiling: DmaConstraints) -> Self {
        Self {
            windows: windows
                .windows()
                .iter()
                .map(|window| {
                    (
                        window.dma_start().as_u64(),
                        window.phys_start().as_u64(),
                        window.len().get(),
                    )
                })
                .collect(),
            ceiling,
        }
    }

    /// Returns the `(device start, host start, length)` windows in canonical order.
    pub(crate) fn windows(&self) -> &[(u64, u64, u64)] {
        &self.windows
    }

    /// Returns the address ceiling these windows prove.
    pub(crate) fn ceiling(&self) -> DmaConstraints {
        self.ceiling
    }
}

/// Cells one PCI child `reg` entry uses: three address cells and two size cells,
/// as `of_bus_pci_count_cells` reports for a PCI bus.
const PCI_CHILD_REG_CELLS: usize = 5;

/// Space class a PCI node `reg` entry carries: configuration space.
///
/// A node's `reg` names the function's configuration space address, whose space
/// code is `00`; the `01`, `10` and `11` classes describe I/O and memory resource
/// entries, which belong to `assigned-addresses` and are not a node identity.
/// Linux reads the device and function from bits 15:8 of exactly that first cell
/// (`of_pci_get_devfn` in `drivers/pci/of.c`) and its address translator refuses an
/// address whose space class differs from the range (`of_bus_pci_map` in
/// `drivers/of/address.c`).
const PCI_CONFIG_SPACE: u32 = 0x0000_0000;

/// Tag bits that carry the space class.
const PCI_SPACE_MASK: u32 = 0x0300_0000;

/// Tag bits that carry the register number inside configuration space.
const PCI_REGISTER_MASK: u32 = 0x0000_00ff;

/// Firmware nodes resolved along one enumerated PCI route.
///
/// `chain_start` is the deepest matching node along the root -> bridge ->
/// endpoint walk (or the root itself when intermediate nodes are absent).
/// `endpoint` is set only when the endpoint itself has an enabled firmware
/// node in that position.
pub(crate) struct MatchedRoute<'a> {
    pub(crate) chain_start: NodeType<'a>,
    pub(crate) endpoint: Option<NodeType<'a>>,
}

/// Matches optional firmware bridge and endpoint nodes along `bridges` and
/// `address`, starting from the enumerating `root`.
///
/// Missing intermediate bridge or endpoint nodes are allowed so dynamically
/// discovered devices inherit their root controller's window set. Present
/// nodes are never ignored: disabled, ambiguous, resource-shaped, or
/// `dma-ranges`-bearing nodes below the root are refused.
pub(crate) fn match_route_nodes<'a>(
    root: NodeType<'a>,
    bridges: &[PciAddress],
    address: PciAddress,
    children: &dyn Fn(NodeType<'a>) -> Vec<NodeType<'a>>,
) -> Result<MatchedRoute<'a>, OnProbeError> {
    let mut deepest = root;
    let mut missing_bridge = false;
    for bridge in bridges {
        let Some(node) = endpoint_node(children(deepest).into_iter(), *bridge)? else {
            missing_bridge = true;
            break;
        };
        if has_non_empty_dma_ranges(node) {
            return Err(OnProbeError::other(format!(
                "[{}] declares dma-ranges below PCI root {}, so bridge {bridge} cannot inherit \
                 root windows without modeling bridge translation",
                node.path(),
                root.path()
            )));
        }
        deepest = node;
    }

    let endpoint = endpoint_node(children(deepest).into_iter(), address)?;
    if let Some(node) = endpoint {
        if (!bridges.is_empty() || missing_bridge) && has_non_empty_dma_ranges(node) {
            return Err(OnProbeError::other(format!(
                "[{}] declares dma-ranges below PCI root {}, so endpoint {address} cannot inherit \
                 root windows without modeling subordinate translation",
                node.path(),
                root.path()
            )));
        }
        return Ok(MatchedRoute {
            chain_start: node,
            endpoint: if missing_bridge { None } else { Some(node) },
        });
    }
    Ok(MatchedRoute {
        chain_start: deepest,
        endpoint: None,
    })
}

fn has_non_empty_dma_ranges(node: NodeType<'_>) -> bool {
    node.as_node()
        .get_property("dma-ranges")
        .is_some_and(|property| !property.data.is_empty())
}

/// Finds the enabled firmware node of one enumerated endpoint under its root.
///
/// The match reads the configuration space identity a child declares in `reg`;
/// the child's name is never used, because a name describes a bus topology and not
/// the function the enumeration found. Two nodes matching one address, a matching
/// node the firmware disables, and an entry that claims the address in a resource
/// space class all make the requester unprovable, so each is refused instead of
/// being resolved by picking one.
pub(crate) fn endpoint_node<'a>(
    children: impl Iterator<Item = NodeType<'a>>,
    address: PciAddress,
) -> Result<Option<NodeType<'a>>, OnProbeError> {
    let mut matched: Option<NodeType<'a>> = None;
    for child in children {
        if !declares_function(child, address)? {
            continue;
        }
        if matches!(child.as_node().status(), Some(Status::Disabled)) {
            return Err(OnProbeError::other(format!(
                "[{}] declares PCI endpoint {address} but the firmware disables it, while the bus \
                 enumerated that function",
                child.path()
            )));
        }
        if let Some(previous) = matched {
            return Err(OnProbeError::other(format!(
                "[{}] and [{}] both declare PCI endpoint {address}, so the requester is ambiguous",
                previous.path(),
                child.path()
            )));
        }
        matched = Some(child);
    }
    Ok(matched)
}

/// Reports whether one node declares `address` as its configuration space identity.
///
/// Entries that describe another function are ignored. An entry that claims this
/// address without being a function header is refused: a resource class entry
/// describes a BAR, a non-zero register selects one register, and a non-zero
/// offset leaves the function header, so none of them can identify the requester.
fn declares_function(node: NodeType<'_>, address: PciAddress) -> Result<bool, OnProbeError> {
    let Some(reg) = node.as_node().get_property("reg") else {
        return Ok(false);
    };
    let cells: Vec<u32> = reg.get_u32_iter().collect();
    // A PCI function's node identity is the five-cell configuration space address
    // in the first `reg` entry. Linux reads exactly those five cells
    // (`of_property_read_u32_array(np, "reg", reg, 5)` in `of_pci_get_devfn`), so a
    // numeric address of another length is not an identity and any further entry is
    // some other description of the node, not its function.
    let Some(entry) = cells.get(..PCI_CHILD_REG_CELLS) else {
        return Ok(false);
    };
    let tag = entry[0];
    let bus = ((tag >> 16) & 0xff) as u8;
    let device = ((tag >> 11) & 0x1f) as u8;
    let function = ((tag >> 8) & 0x07) as u8;
    if (bus, device, function) != (address.bus(), address.device(), address.function()) {
        return Ok(false);
    }
    if tag & PCI_SPACE_MASK != PCI_CONFIG_SPACE {
        return Err(OnProbeError::other(format!(
            "[{}] declares endpoint {address} in PCI space class {:#04b}, which describes a \
             resource window instead of the function's configuration address",
            node.path(),
            (tag & PCI_SPACE_MASK) >> 24
        )));
    }
    if tag & PCI_REGISTER_MASK != 0 || entry[1] != 0 || entry[2] != 0 {
        return Err(OnProbeError::other(format!(
            "[{}] declares endpoint {address} at a configuration space address that is not its \
             function header",
            node.path()
        )));
    }
    Ok(true)
}

/// Reports the coherency the firmware declares on one endpoint's DMA chain
/// after `require_direct_chain_for_route` has already verified any root
/// `iommu-map` bypass.
pub(crate) fn declared_coherency_for_route<'a>(
    start: NodeType<'a>,
    root_id: NodeId,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<DmaCoherency>, OnProbeError> {
    declared_coherency_checked(start, Some((root_id, None)), by_phandle)
}

/// Reports the coherency the firmware declares on one endpoint's DMA chain.
///
/// Only a declaration counts: the nearest one wins, as Linux `of_dma_is_coherent`
/// walks up the chain, and a node that declares both properties is refused because
/// the answer would then depend on the order of the walk. `None` reports that no
/// node on the chain declares anything, which never means coherent.
#[cfg(test)]
pub(crate) fn declared_coherency<'a>(
    start: NodeType<'a>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<DmaCoherency>, OnProbeError> {
    declared_coherency_checked(start, None, by_phandle)
}

fn declared_coherency_checked<'a>(
    start: NodeType<'a>,
    allow_root_iommu_map: Option<(NodeId, Option<PciAddress>)>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<DmaCoherency>, OnProbeError> {
    let mut node = start;
    let mut visited: Vec<NodeId> = Vec::new();
    loop {
        if visited.contains(&node.id()) {
            return Err(OnProbeError::other(format!(
                "[{}] DMA parent chain revisits a node, so its coherency cannot be ordered",
                node.path()
            )));
        }
        visited.push(node.id());
        let coherent = node.as_node().get_property("dma-coherent").is_some();
        let non_coherent = node.as_node().get_property("dma-noncoherent").is_some();
        match (coherent, non_coherent) {
            (true, true) => {
                return Err(OnProbeError::other(format!(
                    "[{}] declares both dma-coherent and dma-noncoherent, so its coherency is \
                     contradicted by the firmware itself",
                    node.path()
                )));
            }
            (true, false) => return Ok(Some(DmaCoherency::Coherent)),
            (false, true) => return Ok(Some(DmaCoherency::NonCoherent)),
            (false, false) => {}
        }
        let Some(parent) = chain_parent_checked(node, allow_root_iommu_map, by_phandle)? else {
            return Ok(None);
        };
        node = parent;
    }
}

/// Walks one endpoint's whole DMA chain for direct DMA, allowing a host root
/// `iommu-map` only when its full RID/mask validation proves `address` is
/// unmatched. Subtree translation declarations and `iommus` remain refused.
pub(crate) fn require_direct_chain_for_route<'a>(
    start: NodeType<'a>,
    root: NodeType<'a>,
    address: PciAddress,
    iommu_routed: bool,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<(), OnProbeError> {
    if iommu_routed {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {address} is routed through an IOMMU and cannot use direct DMA"
        )));
    }
    require_direct_chain_checked(start, Some((root.id(), Some(address))), by_phandle)
}

/// Walks one endpoint's whole DMA chain, refusing a path this reader cannot follow.
///
/// A chain is usable only when it is direct. A node that declares an IOMMU
/// property translates its addresses somewhere this reader has no windows for, and
/// a `dma-mem` interconnect whose provider is missing leaves the next hop unknown.
/// Both are refusals rather than fallbacks, because the structural parent would
/// then stand in for a link the firmware described differently.
#[cfg(test)]
pub(crate) fn require_direct_chain<'a>(
    start: NodeType<'a>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<(), OnProbeError> {
    require_direct_chain_checked(start, None, by_phandle)
}

fn require_direct_chain_checked<'a>(
    start: NodeType<'a>,
    allow_root_iommu_map: Option<(NodeId, Option<PciAddress>)>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<(), OnProbeError> {
    let mut node = start;
    let mut visited: Vec<NodeId> = Vec::new();
    loop {
        if visited.contains(&node.id()) {
            return Err(OnProbeError::other(format!(
                "[{}] DMA parent chain revisits a node, so it cannot be ordered",
                node.path()
            )));
        }
        visited.push(node.id());
        let Some(parent) = chain_parent_checked(node, allow_root_iommu_map, by_phandle)? else {
            return Ok(());
        };
        node = parent;
    }
}

/// Returns the next hop of one DMA chain, refusing the links this reader cannot read.
///
/// Only a `dma-mem` interconnect changes the next hop: other interconnect classes
/// do not carry DMA translation, so the structural parent stays the next hop for
/// them, exactly as Linux walks it.
fn chain_parent_checked<'a>(
    node: NodeType<'a>,
    allow_root_iommu_map: Option<(NodeId, Option<PciAddress>)>,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<Option<NodeType<'a>>, OnProbeError> {
    if node.as_node().get_property("iommus").is_some() {
        return Err(OnProbeError::other(format!(
            "[{}] declares iommus, so its DMA addresses are translated by an IOMMU instead of the \
             windows this reader proves",
            node.path()
        )));
    }
    let has_iommu_map = node.as_node().get_property("iommu-map").is_some()
        || node.as_node().get_property("iommu-map-mask").is_some();
    if has_iommu_map {
        match allow_root_iommu_map {
            Some((root_id, Some(address))) if node.id() == root_id => {
                verify_root_iommu_bypass(node, address, by_phandle)?;
            }
            Some((root_id, None)) if node.id() == root_id => {}
            _ => {
                let property = if node.as_node().get_property("iommu-map").is_some() {
                    "iommu-map"
                } else {
                    "iommu-map-mask"
                };
                return Err(OnProbeError::other(format!(
                    "[{}] declares {property}, so its DMA addresses are translated by an IOMMU \
                     instead of the windows this reader proves",
                    node.path()
                )));
            }
        }
    }
    let names = node.as_node().get_property("interconnect-names");
    let cells = node.as_node().get_property("interconnects");
    let (Some(names), Some(cells)) = (names, cells) else {
        if names.is_none() && cells.is_none() {
            return Ok(node.parent());
        }
        return Err(OnProbeError::other(format!(
            "[{}] declares an incomplete interconnect path, so its DMA parent is unknown",
            node.path()
        )));
    };
    if !names.as_str_iter().any(|name| name == "dma-mem") {
        return Ok(node.parent());
    }
    let Some(phandle) =
        dma_mem_interconnect_phandle(names.as_str_iter(), cells.get_u32_iter(), |phandle| {
            by_phandle(Phandle::from(phandle))?
                .as_node()
                .get_property("#interconnect-cells")?
                .get_u32()
        })
    else {
        return Err(OnProbeError::other(format!(
            "[{}] declares a dma-mem interconnect entry that cannot be resolved, so its DMA path \
             is unknown",
            node.path()
        )));
    };
    match by_phandle(Phandle::from(phandle)) {
        Some(parent) => Ok(Some(parent)),
        None => Err(OnProbeError::other(format!(
            "[{}] declares a dma-mem interconnect provider {phandle:#x} that is not in the loaded \
             firmware tree",
            node.path()
        ))),
    }
}

fn verify_root_iommu_bypass<'a>(
    root: NodeType<'a>,
    address: PciAddress,
    by_phandle: &dyn Fn(Phandle) -> Option<NodeType<'a>>,
) -> Result<(), OnProbeError> {
    let Some(map) = super::parse_root_iommu_map(root, by_phandle)? else {
        return Ok(());
    };
    let rid = (u16::from(address.bus()) << 8)
        | (u16::from(address.device()) << 3)
        | u16::from(address.function());
    match map.route(rid) {
        Ok(None) => Ok(()),
        Ok(Some(target)) => Err(OnProbeError::other(format!(
            "[{}] iommu-map routes PCI endpoint {address} (RID {rid:#06x}) to stream {:#x}, \
             contradicting direct DMA",
            root.path(),
            target.stream_id
        ))),
        Err(error) => Err(OnProbeError::other(format!(
            "[{}] iommu-map route for PCI endpoint {address} (RID {rid:#06x}) is invalid: \
             {error:?}",
            root.path()
        ))),
    }
}

/// Resolves direct DMA coherency with explicit firmware declarations taking
/// priority over platform bus defaults.
///
/// Conflicts between an explicit declaration and the controller's reported
/// coherency flag are rejected. When firmware declares neither property, only
/// a proven platform default is accepted; an absent default is refused rather
/// than assuming coherent or non-coherent DMA.
pub(crate) fn validate_route_coherency(
    path: &str,
    explicit: Option<DmaCoherency>,
    default: Option<DmaCoherency>,
    root_coherent: bool,
) -> Result<DmaCoherency, OnProbeError> {
    let root_coherency = if root_coherent {
        DmaCoherency::Coherent
    } else {
        DmaCoherency::NonCoherent
    };
    if let Some(coherency) = explicit {
        if coherency != root_coherency {
            return Err(OnProbeError::other(format!(
                "[{path}] declares {coherency:?} DMA while its PCI root reports {root_coherency:?}"
            )));
        }
        return Ok(coherency);
    }
    let Some(coherency) = default else {
        return Err(OnProbeError::other(format!(
            "[{path}] declares no dma-coherent/dma-noncoherent property and the platform supplies \
             no default coherency for this PCI route"
        )));
    };
    if root_coherent && coherency == DmaCoherency::NonCoherent {
        return Err(OnProbeError::other(format!(
            "[{path}] platform default declares NonCoherent DMA while its PCI root reports \
             Coherent"
        )));
    }
    Ok(coherency)
}

/// Verifies that an endpoint's declared coherency agrees with its root and
/// window contract.
///
/// A root declaring `dma-ranges` requires an explicit `dma-coherent` declaration
/// matching the root flag; even without windows, an explicit firmware
/// declaration must agree with the root flag instead of being ignored.
#[cfg(test)]
pub(crate) fn verify_endpoint_coherency(
    path: &str,
    declared: Option<DmaCoherency>,
    root_coherent: bool,
    has_windows: bool,
) -> Result<(), OnProbeError> {
    let root_coherency = if root_coherent {
        DmaCoherency::Coherent
    } else {
        DmaCoherency::NonCoherent
    };
    if !has_windows {
        if let Some(coherency) = declared
            && coherency != root_coherency
        {
            return Err(OnProbeError::other(format!(
                "[{path}] declares {:?} DMA while its PCI root reports {:?}",
                coherency, root_coherency
            )));
        }
        return Ok(());
    }
    match declared {
        Some(DmaCoherency::Coherent) => {}
        Some(DmaCoherency::NonCoherent) => {
            return Err(OnProbeError::other(format!(
                "[{path}] declares a non-coherent DMA path, so the coherent windows of its PCI \
                 root cannot describe it"
            )));
        }
        None => {
            return Err(OnProbeError::other(format!(
                "[{path}] has a PCI root that declares dma-ranges but no dma-coherent on its \
                 chain, so a coherent window binding would rest on an architecture default"
            )));
        }
    }
    if !root_coherent {
        return Err(OnProbeError::other(format!(
            "[{path}] is enumerated by a root that reports no coherent DMA, while its firmware \
             chain declares dma-coherent"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::{format, vec, vec::Vec};
    use core::num::NonZeroU64;

    use dma_api::{DirectWindow, DirectWindows, DmaAddr, DmaConstraints, DmaPhysAddr};
    use fdt_edit::{Fdt, Node, NodeId, NodeType, Property};
    use rdrive::probe::pci::PciAddress;

    use super::{ProvenBinding, declared_coherency, endpoint_node};

    /// One window set built from `(device start, host start, length)` facts.
    fn window_set(facts: &[(u64, u64, u64)]) -> DirectWindows {
        let windows = facts
            .iter()
            .map(|(device, host, len)| {
                DirectWindow::new(
                    DmaPhysAddr::new(*host),
                    DmaAddr::from(*device),
                    NonZeroU64::new(*len).expect("a window is non-empty"),
                )
                .expect("a window fits in the address type")
            })
            .collect();
        DirectWindows::new(windows).expect("the windows are disjoint")
    }

    #[test]
    fn proven_binding_distinguishes_a_new_host_mapping() {
        let ceiling = DmaConstraints::new(0x5fff_ffff);
        let published = ProvenBinding::new(
            &window_set(&[(0x4000_0000, 0x4000_0000, 0x2000_0000)]),
            ceiling,
        );

        // The same device interval with the same length, translated onto a different
        // host address, is another contract: a published binding must not serve it.
        let reproven = ProvenBinding::new(
            &window_set(&[(0x4000_0000, 0x8000_0000, 0x2000_0000)]),
            ceiling,
        );
        assert_ne!(published, reproven);

        // A wider ceiling is another contract as well.
        let relaxed = ProvenBinding::new(
            &window_set(&[(0x4000_0000, 0x4000_0000, 0x2000_0000)]),
            DmaConstraints::new(u64::MAX),
        );
        assert_ne!(published, relaxed);

        // The same facts stay the same binding.
        assert_eq!(
            published,
            ProvenBinding::new(
                &window_set(&[(0x4000_0000, 0x4000_0000, 0x2000_0000)]),
                ceiling
            )
        );
    }

    #[test]
    fn verify_endpoint_coherency_rejects_mismatch_even_without_windows() {
        assert!(
            super::verify_endpoint_coherency(
                "/pcie/dev",
                Some(dma_api::DmaCoherency::NonCoherent),
                true,
                false
            )
            .is_err()
        );
        assert!(
            super::verify_endpoint_coherency(
                "/pcie/dev",
                Some(dma_api::DmaCoherency::Coherent),
                false,
                false
            )
            .is_err()
        );
        assert!(
            super::verify_endpoint_coherency(
                "/pcie/dev",
                Some(dma_api::DmaCoherency::NonCoherent),
                false,
                false
            )
            .is_ok()
        );
        assert!(super::verify_endpoint_coherency("/pcie/dev", None, true, false).is_ok());
        assert!(super::verify_endpoint_coherency("/pcie/dev", None, true, true).is_err());
    }

    #[test]
    fn host_lookup_checks_domain_as_well_as_firmware_bus() {
        use rdrive::probe::pci::PciInfo;

        let fdt = Fdt::from_bytes(include_bytes!(
            "../../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.\
             dtb"
        ))
        .unwrap();
        let lookup = |segment, bus| {
            super::super::pci_host_for_endpoint(
                &fdt,
                PciInfo {
                    address: PciAddress::new(segment, bus, 0, 0),
                    interrupt_pin: 1,
                    interrupt_line: 0,
                    intx_route: None,
                    dma_coherent: false,
                    iommu: None,
                },
            )
        };
        assert!(lookup(3, 0x31).is_ok());
        assert!(lookup(4, 0x41).is_ok());
        // A controller-local bus or the other controller's domain must
        // never select a different root's DMA / interrupt translation.
        assert!(lookup(3, 1).is_err());
        assert!(lookup(4, 0x31).is_err());
    }

    #[test]
    fn match_route_nodes_handles_bridged_and_nodeless_endpoints() {
        let mut fdt = Fdt::new();
        let root_id = fdt.add_node(fdt.root_id(), Node::new("pcie@0"));
        let bridge_id = add(&mut fdt, root_id, "bridge@1,0", vec![config_reg(0, 1, 0)]);
        let root = fdt.all_nodes().find(|node| node.id() == root_id).unwrap();
        let matched = super::match_route_nodes(
            root,
            &[PciAddress::new(0, 0, 1, 0)],
            PciAddress::new(0, 1, 0, 0),
            &|node| children(&fdt, node.id()),
        )
        .unwrap();
        assert_eq!(matched.chain_start.id(), bridge_id);
        assert!(matched.endpoint.is_none());

        // A bridge declaring dma-ranges below the root must not be ignored.
        let mut fdt = Fdt::new();
        let root_id = fdt.add_node(fdt.root_id(), Node::new("pcie@0"));
        add(
            &mut fdt,
            root_id,
            "bridge@1,0",
            vec![
                config_reg(0, 1, 0),
                u32_cells("dma-ranges", &[0, 0, 0, 0, 0]),
            ],
        );
        let root = fdt.all_nodes().find(|node| node.id() == root_id).unwrap();
        assert!(
            super::match_route_nodes(
                root,
                &[PciAddress::new(0, 0, 1, 0)],
                PciAddress::new(0, 1, 0, 0),
                &|node| children(&fdt, node.id()),
            )
            .is_err()
        );

        // A disabled endpoint directly under the root stays rejected even when
        // the intermediate bridge node is omitted from firmware.
        let mut fdt = Fdt::new();
        let root_id = fdt.add_node(fdt.root_id(), Node::new("pcie@0"));
        add(
            &mut fdt,
            root_id,
            "nvme@0,0",
            vec![
                config_reg(1, 0, 0),
                Property::new("status", b"disabled\0".to_vec()),
            ],
        );
        let root = fdt.all_nodes().find(|node| node.id() == root_id).unwrap();
        assert!(
            super::match_route_nodes(
                root,
                &[PciAddress::new(0, 0, 1, 0)],
                PciAddress::new(0, 1, 0, 0),
                &|node| children(&fdt, node.id()),
            )
            .is_err()
        );
    }

    #[test]
    fn validate_route_coherency_prefers_explicit_and_refuses_unknown_or_conflict() {
        use dma_api::DmaCoherency;
        assert_eq!(
            super::validate_route_coherency(
                "/pcie/dev",
                Some(DmaCoherency::NonCoherent),
                Some(DmaCoherency::Coherent),
                false,
            )
            .unwrap(),
            DmaCoherency::NonCoherent
        );
        assert!(
            super::validate_route_coherency(
                "/pcie/dev",
                Some(DmaCoherency::NonCoherent),
                None,
                true,
            )
            .is_err()
        );
        assert!(super::validate_route_coherency("/pcie/dev", None, None, true).is_err());
        assert_eq!(
            super::validate_route_coherency(
                "/pcie/dev",
                None,
                Some(DmaCoherency::Coherent),
                false,
            )
            .unwrap(),
            DmaCoherency::Coherent
        );
        assert!(
            super::validate_route_coherency(
                "/pcie/dev",
                None,
                Some(DmaCoherency::NonCoherent),
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn root_iommu_map_bypass_allows_unmatched_and_refuses_matched_or_subtree() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let smmu = add(
            &mut fdt,
            root,
            "iommu@0",
            vec![u32_cells("#iommu-cells", &[1])],
        );
        let pci = add(
            &mut fdt,
            root,
            "pci@0",
            vec![
                u32_cells("iommu-map", &[0x0100, 7, 0x0100, 1]),
                u32_cells("iommu-map-mask", &[0xffff]),
            ],
        );
        let pci_node = fdt.all_nodes().find(|n| n.id() == pci).unwrap();
        let smmu_node = fdt.all_nodes().find(|n| n.id() == smmu).unwrap();
        let by_phandle = |p: rdrive::probe::fdt::Phandle| {
            (p == rdrive::probe::fdt::Phandle::from(7)).then_some(smmu_node)
        };
        assert!(
            super::require_direct_chain_for_route(
                pci_node,
                pci_node,
                PciAddress::new(0, 2, 0, 0),
                false,
                &by_phandle,
            )
            .is_ok()
        );
        assert!(
            super::require_direct_chain_for_route(
                pci_node,
                pci_node,
                PciAddress::new(0, 1, 0, 0),
                false,
                &by_phandle,
            )
            .is_err()
        );
        assert!(
            super::require_direct_chain_for_route(
                pci_node,
                pci_node,
                PciAddress::new(0, 2, 0, 0),
                true,
                &by_phandle,
            )
            .is_err()
        );
        assert!(super::declared_coherency_for_route(pci_node, pci, &by_phandle).is_ok());

        let bridge = add(
            &mut fdt,
            pci,
            "bridge@1,0",
            vec![u32_cells("iommu-map", &[0x0200, 7, 0x0200, 1])],
        );
        let pci_node = fdt.all_nodes().find(|n| n.id() == pci).unwrap();
        let bridge_node = fdt.all_nodes().find(|n| n.id() == bridge).unwrap();
        let smmu_node = fdt.all_nodes().find(|n| n.id() == smmu).unwrap();
        let by_phandle = |p: rdrive::probe::fdt::Phandle| {
            (p == rdrive::probe::fdt::Phandle::from(7)).then_some(smmu_node)
        };
        assert!(
            super::require_direct_chain_for_route(
                bridge_node,
                pci_node,
                PciAddress::new(0, 3, 0, 0),
                false,
                &by_phandle,
            )
            .is_err()
        );

        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let pci = add(&mut fdt, root, "pci@0", vec![u32_cells("iommus", &[7, 0])]);
        let pci_node = fdt.all_nodes().find(|n| n.id() == pci).unwrap();
        assert!(
            super::require_direct_chain_for_route(
                pci_node,
                pci_node,
                PciAddress::new(0, 2, 0, 0),
                false,
                &|_| None,
            )
            .is_err()
        );
    }

    fn u32_cells(name: &str, values: &[u32]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(&value.to_be_bytes());
        }
        Property::new(name, data)
    }

    /// One configuration space `reg` entry for `bus`/`device`/`function`.
    fn config_reg(bus: u32, device: u32, function: u32) -> Property {
        u32_cells(
            "reg",
            &[(bus << 16) | (device << 11) | (function << 8), 0, 0, 0, 0],
        )
    }

    /// One resource class `reg` entry, which describes a BAR of that function.
    fn resource_reg(bus: u32, device: u32, function: u32) -> Property {
        u32_cells(
            "reg",
            &[
                0x0200_0000 | (bus << 16) | (device << 11) | (function << 8),
                0,
                0x8000_0000,
                0,
                0x1000,
            ],
        )
    }

    fn children(fdt: &Fdt, parent: NodeId) -> Vec<NodeType<'_>> {
        fdt.all_nodes()
            .filter(|node| node.parent().map(|node| node.id()) == Some(parent))
            .collect()
    }

    fn add(fdt: &mut Fdt, parent: NodeId, name: &str, properties: Vec<Property>) -> NodeId {
        let id = fdt.add_node(parent, Node::new(name));
        for property in properties {
            fdt.node_mut(id).unwrap().set_property(property);
        }
        id
    }

    #[test]
    fn endpoint_node_reads_the_configuration_identity() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        add(&mut fdt, root, "ethernet@1,0", vec![config_reg(0, 1, 0)]);
        // A legal node may describe more than its function identity: the first five
        // cells are the identity, and further entries of that same property must not
        // make the node unusable.
        let wanted = add(
            &mut fdt,
            root,
            "storage",
            vec![u32_cells(
                "reg",
                &[
                    (0 << 16) | (2 << 11) | (0 << 8),
                    0,
                    0,
                    0,
                    0,
                    0x8200_0000,
                    0,
                    0x8000_0000,
                    0,
                    0x1000,
                ],
            )],
        );
        // Another function's BAR is a resource entry, not this requester.
        add(&mut fdt, root, "usb", vec![resource_reg(0, 3, 0)]);
        // A numeric `reg` from a non-PCI child is never read as an identity.
        add(
            &mut fdt,
            root,
            "serial",
            vec![u32_cells("reg", &[0x1000, 0x10])],
        );

        let matched = endpoint_node(
            children(&fdt, root).into_iter(),
            PciAddress::new(0, 0, 2, 0),
        )
        .expect("one configuration identity is unambiguous")
        .expect("the fixture declares that function");
        assert_eq!(matched.id(), wanted);
    }

    #[test]
    fn endpoint_node_refuses_a_resource_shaped_identity() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        add(&mut fdt, root, "storage", vec![resource_reg(0, 2, 0)]);

        let matched = endpoint_node(
            children(&fdt, root).into_iter(),
            PciAddress::new(0, 0, 2, 0),
        );
        let Err(error) = matched else {
            panic!("a BAR entry does not name the requester");
        };
        assert!(
            format!("{error}").contains("resource window"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn endpoint_node_refuses_an_ambiguous_or_disabled_declaration() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        add(&mut fdt, root, "first", vec![config_reg(0, 2, 0)]);
        add(&mut fdt, root, "second", vec![config_reg(0, 2, 0)]);
        let matched = endpoint_node(
            children(&fdt, root).into_iter(),
            PciAddress::new(0, 0, 2, 0),
        );
        let Err(error) = matched else {
            panic!("two declarations of one function are ambiguous");
        };
        assert!(
            format!("{error}").contains("ambiguous"),
            "unexpected error: {error}"
        );

        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        add(
            &mut fdt,
            root,
            "storage",
            vec![
                config_reg(0, 2, 0),
                Property::new("status", b"disabled\0".to_vec()),
            ],
        );
        let matched = endpoint_node(
            children(&fdt, root).into_iter(),
            PciAddress::new(0, 0, 2, 0),
        );
        let Err(error) = matched else {
            panic!("an enumerated function cannot be disabled in firmware");
        };
        assert!(
            format!("{error}").contains("disables"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn declared_coherency_reports_the_nearest_declaration() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let bus = add(
            &mut fdt,
            root,
            "pci@0",
            vec![u32_cells("dma-coherent", &[])],
        );
        add(&mut fdt, bus, "storage", Vec::new());

        let endpoint = children(&fdt, bus)
            .into_iter()
            .next()
            .expect("the fixture declares one function");
        assert_eq!(
            declared_coherency(endpoint, &|_| None).unwrap(),
            Some(dma_api::DmaCoherency::Coherent)
        );
    }

    #[test]
    fn declared_coherency_refuses_a_contradicted_node() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let bus = add(
            &mut fdt,
            root,
            "pci@0",
            vec![
                u32_cells("dma-coherent", &[]),
                u32_cells("dma-noncoherent", &[]),
            ],
        );
        add(&mut fdt, bus, "storage", Vec::new());

        let endpoint = children(&fdt, bus)
            .into_iter()
            .next()
            .expect("the fixture declares one function");
        let declared = declared_coherency(endpoint, &|_| None);
        let Err(error) = declared else {
            panic!("a node cannot declare both coherency properties");
        };
        assert!(
            format!("{error}").contains("contradicted"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn require_direct_chain_refuses_a_translated_or_unknown_path() {
        use super::require_direct_chain;

        // A declared IOMMU property means the addresses are not the windows of this
        // reader, so the chain is refused instead of being read as direct.
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let bus = add(&mut fdt, root, "pci@0", vec![u32_cells("iommus", &[1, 0])]);
        let endpoint = fdt.add_node(bus, Node::new("storage"));
        let node = fdt
            .all_nodes()
            .find(|node| node.id() == endpoint)
            .expect("the fixture declares one function");
        let chain = require_direct_chain(node, &|_| None);
        let Err(error) = chain else {
            panic!("an IOMMU property is not a direct chain");
        };
        assert!(
            format!("{error}").contains("translated by an IOMMU"),
            "unexpected error: {error}"
        );

        // A `dma-mem` hop whose provider is missing leaves the next hop unknown.
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let bus = add(
            &mut fdt,
            root,
            "pci@0",
            vec![
                string_list("interconnect-names", &["dma-mem"]),
                u32_cells("interconnects", &[7, 0]),
            ],
        );
        let endpoint = fdt.add_node(bus, Node::new("storage"));
        let node = fdt
            .all_nodes()
            .find(|node| node.id() == endpoint)
            .expect("the fixture declares one function");
        let chain = require_direct_chain(node, &|_| None);
        let Err(error) = chain else {
            panic!("an unresolvable dma-mem hop is not a direct chain");
        };
        assert!(
            format!("{error}").contains("cannot be resolved"),
            "unexpected error: {error}"
        );
    }

    /// One NUL-terminated string list property.
    fn string_list(name: &str, values: &[&str]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        Property::new(name, data)
    }
}
