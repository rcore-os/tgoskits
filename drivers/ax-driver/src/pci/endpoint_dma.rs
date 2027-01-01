//! Direct DMA binding proven by one PCI endpoint's own firmware route.
//!
//! Only the controller that enumerated an endpoint can name the requester's own
//! DMA windows, so this module reads the facts that controller experienced —
//! its published root identity, bridge depth, and traversed bridge path — and
//! pairs them with firmware declarations and platform bus defaults before
//! binding anything.
//!
//! Missing windows or coherency may be supplied only by proven platform bus
//! defaults; explicit firmware declarations take priority. Unknown, broken, or
//! contradictory routes are always errors instead of silent direct fallbacks.

use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};

use ax_sync::RawSpinLock;
use dma_api::{DeviceDma, DirectWindows, DmaCoherency, DmaConstraints};
#[cfg(feature = "pci-direct-dma-test")]
use log::info;
use rdrive::{
    DeviceId, FdtNodeIdentity,
    probe::{
        OnProbeError,
        fdt::{self, NodeId, NodeType},
        pci::{PciAddress, PciInfo, PciProbeRoute},
    },
};

use crate::{
    binding_resolver::window_constraint_ceiling,
    dma_windows::{endpoint_dma_windows, root_dma_windows},
    pci::{
        fdt::endpoint::{
            ProvenBinding, declared_coherency_for_route, match_route_nodes,
            require_direct_chain_for_route, validate_route_coherency,
        },
        raw_lock,
    },
    platform_dma::{BusDmaDefaults, DmaBus, bus_defaults},
};

/// Binds the direct DMA capability this endpoint's firmware view proves.
///
/// `route` is the route the enumerator experienced and `info` is the address
/// fact layer it published. Explicit firmware declarations win over platform
/// bus defaults; missing proof, invalid bridge paths, or contradictions return
/// an error instead of falling back to an unrestricted direct binding.
pub(super) fn direct_dma(
    route: PciProbeRoute<'_>,
    info: PciInfo,
    dma_mask: u64,
) -> Result<DeviceDma, OnProbeError> {
    validate_route_bridges(route, info.address)?;
    let bridges = route.bridges();
    let Some(identity) = route.root().fdt_node() else {
        let (windows, coherency, bus_limit) = crate::acpi_dma::pci_windows(info.address, bridges)?;
        return publish(
            DirectBindingRequest {
                root_device: route.root().device_id(),
                root: RootIdentity::Acpi,
                bus_limit,
                bridges,
                info,
                coherency,
                windows,
            },
            dma_mask,
        );
    };
    let root = recorded_root(identity)?;
    let matched = match_route_nodes(root, bridges, info.address, &fdt::child_nodes)?;
    let by_phandle = fdt::by_phandle;
    // The chain has to be direct on the very same nodes the windows come from: an
    // IOMMU property or an unresolvable `dma-mem` hop is refused, except a valid
    // root `iommu-map` that does not match this requester's RID.
    require_direct_chain_for_route(
        matched.chain_start,
        root,
        info.address,
        info.iommu.is_some(),
        &by_phandle,
    )?;
    let explicit_coherency =
        declared_coherency_for_route(matched.chain_start, root.id(), &by_phandle)?;
    let explicit_windows = match (bridges.is_empty(), matched.endpoint) {
        (true, Some(endpoint)) => endpoint_dma_windows(endpoint, root.id(), &by_phandle)?,
        _ => root_dma_windows(root, &by_phandle)?,
    };
    let defaults = if explicit_windows.is_none() || explicit_coherency.is_none() {
        bus_defaults(DmaBus::PciFdt(root, info.address))?
    } else {
        BusDmaDefaults::default()
    };
    let windows = explicit_windows.or(defaults.windows).ok_or_else(|| {
        OnProbeError::other(format!(
            "PCI endpoint {} on root {} has no declared dma-ranges and no platform default windows",
            info.address,
            root.path()
        ))
    })?;
    let coherency = validate_route_coherency(
        &matched.chain_start.path(),
        explicit_coherency,
        defaults.coherency,
        info.dma_coherent,
    )?;
    publish(
        DirectBindingRequest {
            root_device: route.root().device_id(),
            root: RootIdentity::from_fdt(identity),
            bus_limit: None,
            bridges,
            info,
            coherency,
            windows,
        },
        dma_mask,
    )
}

fn validate_route_bridges(
    route: PciProbeRoute<'_>,
    address: PciAddress,
) -> Result<(), OnProbeError> {
    let bridges = route.bridges();
    if bridges.len() != usize::from(route.bridge_depth()) {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {address} reported bridge depth {}, but route carries {} bridge(s)",
            route.bridge_depth(),
            bridges.len()
        )));
    }
    for (index, bridge) in bridges.iter().enumerate() {
        if bridge.segment() != address.segment() {
            return Err(OnProbeError::other(format!(
                "PCI bridge {bridge} segment does not match endpoint {address}"
            )));
        }
        if *bridge == address {
            return Err(OnProbeError::other(format!(
                "PCI bridge path for {address} must exclude the endpoint itself"
            )));
        }
        if bridges[..index].contains(bridge) {
            return Err(OnProbeError::other(format!(
                "PCI bridge path for {address} repeats bridge {bridge}"
            )));
        }
    }
    Ok(())
}

/// Resolves the root firmware node one endpoint recorded at enumeration.
///
/// The recorded path is checked against the node the id resolves to now, so a
/// tree reloaded after enumeration is refused instead of being read as if the
/// requester still belonged to its old root.
fn recorded_root(identity: &FdtNodeIdentity) -> Result<NodeType<'static>, OnProbeError> {
    let Some(node) = fdt::node_by_id(identity.node_id()) else {
        return Err(OnProbeError::other(format!(
            "the PCI root recorded as {} is not in the loaded firmware tree",
            identity.path()
        )));
    };
    if node.path() != identity.path() {
        return Err(OnProbeError::other(format!(
            "the PCI root recorded as {} now names {}, so the firmware view changed after \
             enumeration",
            identity.path(),
            node.path()
        )));
    }
    Ok(node)
}

/// Enumerating firmware root identity without synthesizing a device tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RootIdentity {
    Fdt { node: NodeId, path: String },
    Acpi,
}

impl RootIdentity {
    fn from_fdt(identity: &FdtNodeIdentity) -> Self {
        Self::Fdt {
            node: identity.node_id(),
            path: identity.path().into(),
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Fdt { path, .. } => path,
            Self::Acpi => "ACPI",
        }
    }
}

struct DirectBindingRequest<'a> {
    bus_limit: Option<u64>,
    root_device: DeviceId,
    root: RootIdentity,
    bridges: &'a [PciAddress],
    info: PciInfo,
    coherency: DmaCoherency,
    windows: DirectWindows,
}

/// One published direct binding of a PCI requester.
///
/// The record keeps the route the requester was bound through and the window
/// ceiling that route proved, so a later probe of the same requester revalidates
/// against the published binding instead of publishing a second capability for
/// one function.
struct PciDirectDma {
    root_device: DeviceId,
    root: RootIdentity,
    bridges: Vec<PciAddress>,
    coherency: DmaCoherency,
    /// Affine facts this binding was published for.
    proven: ProvenBinding,
    capability: DeviceDma,
}

impl PciDirectDma {
    /// Restricts the published capability to `dma_mask`.
    ///
    /// The window ceiling and the caller's mask are both upper bounds on the
    /// addresses this requester may emit, so the narrower of the two is the only
    /// true one.
    fn capability_with_mask(&self, dma_mask: u64) -> DeviceDma {
        self.capability.with_constraints(
            self.proven
                .ceiling()
                .intersect(DmaConstraints::new(dma_mask)),
        )
    }

    /// Rejects a request that describes a different route than this binding.
    fn verify(
        &self,
        request: &DirectBindingRequest<'_>,
        proven: &ProvenBinding,
    ) -> Result<(), OnProbeError> {
        let info = request.info;
        if self.root_device != request.root_device {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA from a different root controller",
                info.address
            )));
        }
        if self.root != request.root {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA through root {} instead of {}",
                info.address,
                request.root.label(),
                self.root.label()
            )));
        }
        if self.bridges.as_slice() != request.bridges {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA through a different bridge path",
                info.address
            )));
        }
        if self.coherency != request.coherency {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA with coherency {:?} instead of {:?}",
                info.address, request.coherency, self.coherency
            )));
        }
        if info.iommu.is_some() {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} acquired a firmware IOMMU route after a direct binding",
                info.address
            )));
        }
        // The published capability keeps the affine facts it was bound to: both
        // sides of every window and its length, plus the ceiling they derive. The
        // same device interval translated onto a different host address is another
        // contract, so the old capability is never reused for it.
        if &self.proven != proven {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} now describes windows its published direct binding was not \
                 proven for",
                info.address
            )));
        }
        Ok(())
    }
}

static DIRECT_DMA: RawSpinLock<BTreeMap<PciAddress, Arc<PciDirectDma>>> =
    RawSpinLock::new(BTreeMap::new());

/// Publishes the proven windows of `info`, or derives a capability from the
/// binding already published for that requester.
///
/// The record is built under the map lock and becomes reachable only through the
/// map, so a failed binding leaves neither a half-built record nor a second
/// capability behind for the next probe of the same function.
fn publish(request: DirectBindingRequest<'_>, dma_mask: u64) -> Result<DeviceDma, OnProbeError> {
    let mut ceiling = window_constraint_ceiling(&request.windows);
    if let Some(limit) = request.bus_limit {
        ceiling = ceiling.intersect(DmaConstraints::new(limit));
    }
    let proven = ProvenBinding::new(&request.windows, ceiling);
    let mut bindings = raw_lock(&DIRECT_DMA);
    if let Some(binding) = bindings.get(&request.info.address) {
        binding.verify(&request, &proven)?;
        return Ok(binding.capability_with_mask(dma_mask));
    }
    let info = request.info;
    let coherency = request.coherency;
    let root_label = request.root.label();
    // SAFETY: this runs in the probe of the requester itself. `windows` and
    // `coherency` come from the requester's validated direct firmware route or
    // explicit platform bus defaults with no contradiction, and `ceiling` is
    // derived from those windows.
    let capability = unsafe { axklib::dma::bind_direct(request.windows, coherency, ceiling) }
        .map_err(|error| {
            OnProbeError::other(format!(
                "PCI endpoint {} direct DMA binding failed on root {root_label}: {error}",
                info.address,
            ))
        })?;
    let binding = Arc::new(PciDirectDma {
        root_device: request.root_device,
        root: request.root,
        bridges: request.bridges.to_vec(),
        coherency,
        proven,
        capability,
    });
    // One line per proven window, so a log reader can tell a requester bound from
    // its own tagged root windows apart from one that kept the platform binding.
    #[cfg(feature = "pci-direct-dma-test")]
    for (dma_start, host_start, len) in binding.proven.windows() {
        info!(
            "PCI_DIRECT_DMA_BIND address={} dma_start={dma_start:#012x} \
             host_start={host_start:#012x} len={len:#012x} ceiling={:#018x}",
            info.address,
            binding.proven.ceiling().max_dma_addr
        );
    }
    bindings.insert(info.address, binding.clone());
    Ok(binding.capability_with_mask(dma_mask))
}

/// Lists the immutable facts of every direct binding published from a tagged root.
///
/// Only plain data leaves the owner: the capability itself is never handed out
/// from here, so a caller that did not probe the requester cannot issue one.
pub(super) fn published_bindings() -> Vec<super::DirectBindingFacts> {
    raw_lock(&DIRECT_DMA)
        .iter()
        .map(|(address, binding)| super::DirectBindingFacts {
            address: *address,
            windows: binding.proven.windows().to_vec(),
            ceiling: binding.proven.ceiling().max_dma_addr,
        })
        .collect()
}

/// Requires one published direct binding to refuse an address outside its window.
///
/// `Ok` means the binding refused the request. A binding that serves it reports
/// the address it handed out, so a caller cannot read the result backwards.
///
/// The check runs inside the owner: the capability stays here, the allocation it
/// attempts is dropped before it can be observed, and only the verdict leaves.
#[cfg(feature = "pci-direct-dma-test")]
pub(super) fn require_window_refusal(
    address: PciAddress,
    dma_mask: u64,
) -> Result<(), OnProbeError> {
    let bindings = raw_lock(&DIRECT_DMA);
    let binding = bindings.get(&address).ok_or_else(|| {
        OnProbeError::other(format!("PCI endpoint {address} has no direct binding"))
    })?;
    let restricted = binding.capability_with_mask(dma_mask);
    match restricted.coherent_array_zero_with_align::<u8>(4096, 4096) {
        Err(_) => Ok(()),
        Ok(array) => Err(OnProbeError::other(format!(
            "PCI endpoint {address} served {:#x} though the proven window ends at {:#x}",
            array.dma_addr().as_u64(),
            binding.proven.ceiling().max_dma_addr
        ))),
    }
}
