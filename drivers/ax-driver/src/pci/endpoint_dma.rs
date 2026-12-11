//! Direct DMA binding proven by one PCI endpoint's own firmware view.
//!
//! Only the controller that enumerated an endpoint can name the requester's own
//! DMA windows, so this module reads the two facts that controller experienced —
//! its published root identity and the bridge distance the enumeration walked —
//! and pairs them with the endpoint's firmware node before binding anything.
//!
//! A view that proves nothing reports `None`, which keeps the caller on its
//! existing binding. That covers a root with no device tree identity, a root that
//! declares no `dma-ranges`, and an endpoint behind a bridge, because this reader
//! models only a root that directly parents its functions. A view that
//! contradicts itself is an error instead of a silent fallback: a recorded root
//! identity that no longer names the same node, a root that declares windows for a
//! function no child node attributes, an ambiguous or resource-shaped child
//! identity, and a chain whose coherency is absent or declared against the windows
//! this reader binds.

use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};

use ax_sync::RawSpinLock;
use dma_api::{DeviceDma, DirectWindows, DmaCoherency, DmaConstraints};
use log::{debug, info};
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
    dma_windows::endpoint_dma_windows,
    pci::{
        fdt::endpoint::{ProvenBinding, declared_coherency, endpoint_node, require_direct_chain},
        raw_lock,
    },
};

/// Reports whether a bus node declares a non-empty `dma-ranges`.
pub(crate) fn declares_windows(node: NodeType<'_>) -> bool {
    node.as_node()
        .get_property("dma-ranges")
        .is_some_and(|property| !property.data.is_empty())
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

/// Binds the direct DMA capability this endpoint's firmware view proves.
///
/// `route` is the route the enumerator experienced and `info` is the address fact
/// layer it published. `Ok(None)` reports a view that proves no window for this
/// requester; a view that contradicts itself is an error, because a requester
/// paired with a firmware view that disagrees must never be bound as if the view
/// were merely absent.
pub(super) fn direct_dma(
    route: PciProbeRoute<'_>,
    info: PciInfo,
    dma_mask: u64,
) -> Result<Option<DeviceDma>, OnProbeError> {
    let Some(identity) = route.root().fdt_node() else {
        debug!(
            "PCI endpoint {} was enumerated by a root without a device tree identity",
            info.address
        );
        return Ok(None);
    };
    let root = recorded_root(identity)?;
    if route.bridge_depth() != 0 {
        // A root that states a tagged window set is a positive contract for the
        // functions it parents. This reader cannot enforce that contract for a
        // function behind a bridge, so it refuses instead of leaving the requester
        // on a binding the firmware has just contradicted.
        if declares_windows(root) {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} sits behind {} PCI-to-PCI bridge(s) under {}, which declares \
                 dma-ranges for its own bus, and this reader cannot prove a bridged requester's \
                 windows",
                info.address,
                route.bridge_depth(),
                root.path()
            )));
        }
        debug!(
            "PCI endpoint {} sits behind {} PCI-to-PCI bridge(s), and this reader models only a \
             root that directly parents its functions",
            info.address,
            route.bridge_depth()
        );
        return Ok(None);
    }
    let node = match endpoint_node(fdt::child_nodes(root).into_iter(), info.address)? {
        Some(node) => node,
        None if declares_windows(root) => {
            return Err(OnProbeError::other(format!(
                "[{}] declares dma-ranges for its root bus, but no child node declares PCI \
                 endpoint {}, so this requester has no firmware identity on that root",
                root.path(),
                info.address
            )));
        }
        None => {
            debug!(
                "no enabled child of {} declares PCI endpoint {}, and the root declares no window",
                root.path(),
                info.address
            );
            return Ok(None);
        }
    };
    let by_phandle = fdt::by_phandle;
    // The chain has to be direct on the very same nodes the windows come from: an
    // IOMMU property or an unresolvable `dma-mem` hop describes a path this reader
    // has no windows for, so it is refused instead of falling back to the parent.
    require_direct_chain(node, &by_phandle)?;
    let Some(windows) = endpoint_dma_windows(node, root.id(), &by_phandle)? else {
        debug!(
            "PCI endpoint {} declares no dma-ranges window on its root",
            info.address
        );
        return Ok(None);
    };
    match declared_coherency(node, &by_phandle)? {
        Some(DmaCoherency::Coherent) => {}
        Some(DmaCoherency::NonCoherent) => {
            return Err(OnProbeError::other(format!(
                "[{}] declares a non-coherent DMA path, so the coherent windows of its PCI root \
                 cannot describe it",
                node.path()
            )));
        }
        None => {
            return Err(OnProbeError::other(format!(
                "[{}] has a PCI root that declares dma-ranges but no dma-coherent on its chain, \
                 so a coherent window binding would rest on an architecture default",
                node.path()
            )));
        }
    }
    if !info.dma_coherent {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {} is enumerated by a root that reports no coherent DMA, while its \
             firmware chain declares dma-coherent",
            info.address
        )));
    }
    publish(
        route.root().device_id(),
        identity,
        info,
        window_constraint_ceiling(&windows),
        windows,
        dma_mask,
    )
    .map(Some)
}

/// One published direct binding of a PCI requester.
///
/// The record keeps the route the requester was bound through and the window
/// ceiling that route proved, so a later probe of the same requester revalidates
/// against the published binding instead of publishing a second capability for
/// one function.
struct PciDirectDma {
    root_device: DeviceId,
    root_node: NodeId,
    root_path: String,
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
        self.capability.with_constraints(DmaConstraints {
            addr_mask: self.proven.ceiling().addr_mask & dma_mask,
            ..self.proven.ceiling()
        })
    }

    /// Rejects a request that describes a different route than this binding.
    fn verify(
        &self,
        root_device: DeviceId,
        identity: &FdtNodeIdentity,
        info: PciInfo,
        proven: &ProvenBinding,
    ) -> Result<(), OnProbeError> {
        if self.root_device != root_device {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA from a different root controller",
                info.address
            )));
        }
        if self.root_node != identity.node_id() || self.root_path != identity.path() {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA through root {} instead of {}",
                info.address,
                identity.path(),
                self.root_path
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
fn publish(
    root_device: DeviceId,
    identity: &FdtNodeIdentity,
    info: PciInfo,
    ceiling: DmaConstraints,
    windows: DirectWindows,
    dma_mask: u64,
) -> Result<DeviceDma, OnProbeError> {
    let proven = ProvenBinding::new(&windows, ceiling);
    let mut bindings = raw_lock(&DIRECT_DMA);
    if let Some(binding) = bindings.get(&info.address) {
        binding.verify(root_device, identity, info, &proven)?;
        return Ok(binding.capability_with_mask(dma_mask));
    }
    // SAFETY: this runs in the probe of the requester itself. `windows` carries
    // only the fragments the tagged root `dma-ranges` of the enumerating root
    // proves reachable, the chain declares `dma-coherent` with no contradicting
    // declaration, and the constraints are that window set's own ceiling.
    let capability = unsafe { axklib::dma::bind_direct(windows, DmaCoherency::Coherent, ceiling) }
        .map_err(|error| {
            OnProbeError::other(format!(
                "PCI endpoint {} direct DMA binding failed on root {}: {error}",
                info.address,
                identity.path()
            ))
        })?;
    let binding = Arc::new(PciDirectDma {
        root_device,
        root_node: identity.node_id(),
        root_path: identity.path().into(),
        proven,
        capability,
    });
    // One line per proven window, so a log reader can tell a requester bound from
    // its own tagged root windows apart from one that kept the platform binding.
    for (dma_start, host_start, len) in binding.proven.windows() {
        info!(
            "PCI_DIRECT_DMA_BIND address={} dma_start={dma_start:#012x} \
             host_start={host_start:#012x} len={len:#012x} ceiling={:#018x}",
            info.address,
            binding.proven.ceiling().addr_mask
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
            ceiling: binding.proven.ceiling().addr_mask,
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
            binding.proven.ceiling().addr_mask
        ))),
    }
}
