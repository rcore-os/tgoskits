use alloc::{collections::BTreeMap, format, sync::Arc, vec::Vec};
use core::ops::{Deref, DerefMut};

use ::pcie::*;
pub use ::pcie::{Endpoint, PciCapability, PciFunction, PciIntxRoute, PcieGeneric};
use ax_lazyinit::OnceLock;
use ax_sync::RawSpinLock;
use mmio_api::{MapError, MmioOp};
use rdif_iommu::{Iommu, IommuDomain, StreamId};
pub use rdif_pcie::{DriverGeneric, PciAddress, PciIommuMap, PciMem32, PciMem64, PcieController};

use crate::{
    Descriptor, Device, DeviceId, FdtNodeIdentity, PlatformDevice, ProbeError, get_list,
    probe::OnProbeError,
    register::{DriverRegister, ProbeKind},
};

#[cfg(test)]
mod tests;

static PCIE: OnceLock<RawSpinLock<Vec<PcieEnumterator>>> = OnceLock::new();
static BOUND_IOMMU_DOMAINS: OnceLock<RawSpinLock<BTreeMap<PciAddress, Arc<dyn IommuDomain>>>> =
    OnceLock::new();

fn bound_domains() -> &'static RawSpinLock<BTreeMap<PciAddress, Arc<dyn IommuDomain>>> {
    BOUND_IOMMU_DOMAINS.call_once(|| RawSpinLock::new_initialized(BTreeMap::new()))
}

/// Return the domain bound before this endpoint's PCI probe callback ran.
/// This uses a lock separate from PCI enumeration, so DMA setup in the callback
/// can safely clone the domain while enumeration still owns its lock.
pub fn bound_iommu_domain(address: PciAddress) -> Option<Arc<dyn IommuDomain>> {
    bound_domains().lock().get(&address).cloned()
}

/// Callback invoked for each enumerated PCI endpoint.
///
/// The callback receives a [`ProbePci`] context that exposes endpoint metadata
/// and allows the driver to take ownership of the endpoint.
pub type FnOnProbe = fn(ProbePci<'_>) -> Result<(), OnProbeError>;

/// Creates a generic PCIe controller over an MMIO configuration window.
///
/// `mmio_base` and `mmio_size` identify the configuration space window, and
/// `mmio_op` supplies the architecture-specific MMIO access operations.
///
/// # Errors
///
/// Returns [`MapError`] if the configuration window cannot be mapped.
pub fn new_driver_generic(
    mmio_base: usize,
    mmio_size: usize,
    mmio_op: &'static dyn MmioOp,
) -> Result<PcieController, MapError> {
    Ok(PcieController::new(PcieGeneric::new(
        mmio_base, mmio_size, mmio_op,
    )?))
}

fn pcie() -> &'static RawSpinLock<Vec<PcieEnumterator>> {
    PCIE.call_once(|| {
        let ctrl_ls = get_list::<PcieController>();
        let mut vec = Vec::new();
        for ctrl in ctrl_ls.into_iter() {
            vec.push(PcieEnumterator {
                ctrl,
                probed: BTreeMap::new(),
                direct: None,
            });
        }
        RawSpinLock::new_initialized(vec)
    })
}
pub(crate) fn probe_with(
    registers: &[DriverRegister],
    stop_if_fail: bool,
) -> Result<(), ProbeError> {
    let mut pcie_ls = pcie().lock();
    for ctrl in pcie_ls.iter_mut() {
        ctrl.probe(registers, stop_if_fail)?;
    }
    Ok(())
}

/// Optionally owned PCI endpoint passed to a probe callback.
///
/// The wrapper allows a probe to keep borrowing the endpoint while matching,
/// or transfer ownership to the driver with [`EndpointRc::take`].
pub struct EndpointRc(Option<Endpoint>);

impl EndpointRc {
    fn new(ep: Endpoint) -> Self {
        Self(Some(ep))
    }

    /// Takes ownership of the endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the endpoint was already taken.
    pub fn take(&mut self) -> Endpoint {
        self.0.take().unwrap()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// IOMMU route discovered for a PCI endpoint.
pub struct PciIommuRoute {
    /// Device ID of the registered IOMMU provider.
    pub provider: crate::DeviceId,
    /// IOMMU stream ID associated with the endpoint's requester ID.
    pub stream_id: StreamId,
    /// Inclusive address limit imposed upstream of the translation domain.
    pub dma_mask: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Firmware and routing metadata for one enumerated PCI endpoint.
pub struct PciInfo {
    /// Segment, bus, device, and function address of the endpoint.
    pub address: PciAddress,
    /// PCI interrupt pin encoded by the endpoint (INTA through INTD).
    pub interrupt_pin: u8,
    /// Legacy interrupt line value programmed by firmware.
    pub interrupt_line: u8,
    /// Firmware-provided INTx route to the root controller, when available.
    pub intx_route: Option<PciIntxRoute>,
    /// Whether the PCI controller advertises coherent DMA.
    pub dma_coherent: bool,
    /// IOMMU provider and stream ID assigned to this endpoint, when routed.
    pub iommu: Option<PciIommuRoute>,
}

impl PciInfo {
    fn from_endpoint(
        endpoint: &EndpointRc,
        intx_route: Option<PciIntxRoute>,
        dma_coherent: bool,
        iommu: Option<PciIommuRoute>,
    ) -> Self {
        Self {
            address: endpoint.address(),
            interrupt_pin: endpoint.interrupt_pin(),
            interrupt_line: endpoint.interrupt_line(),
            intx_route,
            dma_coherent,
            iommu,
        }
    }
}

/// Identity of the root controller that enumerated a PCI endpoint.
///
/// [`ProbePci::root`] returns exactly that root device: its stable
/// [`DeviceId`] plus the firmware node identity already published for it when
/// the root came from a device tree. Roots discovered through another firmware
/// description report no node identity instead of a synthesized one.
///
/// The identity says nothing about the endpoint's bridge path, address windows
/// or exclusive ownership; those stay with the code that enumerates deeper.
#[derive(Debug, Clone, Copy)]
pub struct PciRoot<'a> {
    device_id: DeviceId,
    fdt_node: Option<&'a FdtNodeIdentity>,
}

impl<'a> PciRoot<'a> {
    fn of<T: 'static>(device: &'a Device<T>) -> Self {
        let descriptor = device.descriptor();
        Self {
            device_id: descriptor.device_id(),
            fdt_node: descriptor.fdt_node(),
        }
    }

    /// Returns the stable identifier of the root controller device.
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// Returns the firmware node identity of the root controller, when it was
    /// enumerated from a device tree.
    pub fn fdt_node(&self) -> Option<&'a FdtNodeIdentity> {
        self.fdt_node
    }
}

/// The DMA route one endpoint was enumerated through.
///
/// The enumerating controller is the only source of these facts: its own
/// [`PciRoot`] identity, the bridge distance the enumeration walked, and the
/// traversed bridge addresses from root side to parent bridge (excluding the
/// endpoint itself). The fields stay private and every constructor is private
/// to this module, so code outside PCI discovery can read a route it was
/// handed but cannot assemble one for a requester it never saw.
#[derive(Debug, Clone, Copy)]
pub struct PciProbeRoute<'a> {
    root: PciRoot<'a>,
    bridge_depth: u8,
    bridges: &'a [PciAddress],
}

impl<'a> PciProbeRoute<'a> {
    fn new(root: PciRoot<'a>, bridge_depth: u8, bridges: &'a [PciAddress]) -> Self {
        Self {
            root,
            bridge_depth,
            bridges,
        }
    }

    /// Returns the controller that enumerated this endpoint.
    pub fn root(&self) -> PciRoot<'a> {
        self.root
    }

    /// Returns the number of PCI-to-PCI bridges the enumeration crossed.
    pub fn bridge_depth(&self) -> u8 {
        self.bridge_depth
    }

    /// Returns the PCI-to-PCI bridges traversed from the root side to the
    /// endpoint's immediate parent bridge, excluding the endpoint itself.
    pub fn bridges(&self) -> &'a [PciAddress] {
        self.bridges
    }
}

/// Context for probing one enumerated PCI endpoint.
pub struct ProbePci<'a> {
    info: PciInfo,
    endpoint: &'a mut EndpointRc,
    platform: PlatformDevice,
    route: PciProbeRoute<'a>,
}

impl<'a> ProbePci<'a> {
    pub(crate) fn new(
        info: PciInfo,
        endpoint: &'a mut EndpointRc,
        platform: PlatformDevice,
        route: PciProbeRoute<'a>,
    ) -> Self {
        Self {
            info,
            endpoint,
            platform,
            route,
        }
    }

    /// Identity assigned to the device this callback can register. It becomes
    /// the function's bound identity only if the callback succeeds.
    pub fn device_id(&self) -> DeviceId {
        self.platform.descriptor().device_id()
    }

    /// Returns a copy of the endpoint's discovery metadata.
    pub const fn info(&self) -> PciInfo {
        self.info
    }

    /// Returns the identity of the root controller that enumerated this
    /// endpoint.
    pub fn root(&self) -> PciRoot<'a> {
        self.route.root()
    }

    /// Returns the route this endpoint was enumerated through.
    ///
    /// A caller that needs firmware facts about the requester itself takes this
    /// route instead of naming a root or a depth of its own.
    pub fn route(&self) -> PciProbeRoute<'a> {
        self.route
    }

    /// Borrows the endpoint for inspection without taking ownership.
    pub fn endpoint(&self) -> &Endpoint {
        self.endpoint
    }

    /// Mutably borrows the endpoint wrapper for configuration changes.
    pub fn endpoint_mut(&mut self) -> &mut EndpointRc {
        self.endpoint
    }

    /// Transfers ownership of the endpoint to the driver.
    ///
    /// # Panics
    ///
    /// Panics if the endpoint was already taken.
    pub fn take_endpoint(&mut self) -> Endpoint {
        self.endpoint.take()
    }

    /// Consumes the probe context and returns the platform device.
    pub fn into_platform_device(self) -> PlatformDevice {
        self.platform
    }

    /// Consumes the probe context and returns its discovery info, endpoint
    /// wrapper, and platform device.
    pub fn into_parts(self) -> (PciInfo, &'a mut EndpointRc, PlatformDevice) {
        (self.info, self.endpoint, self.platform)
    }
}

impl Deref for EndpointRc {
    type Target = Endpoint;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl DerefMut for EndpointRc {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}

/// A complete PCI hierarchy consisting of a host bridge and one bound endpoint.
#[derive(Clone, Copy, Debug)]
pub struct DirectEndpoint {
    /// Type-zero host bridge on the root bus.
    pub host: PciFunction,
    /// The only other function in this hierarchy.
    pub endpoint: PciFunction,
    /// Identity of the successful probe, not just the address it claimed.
    pub device: DeviceId,
}

/// Returns the sole direct endpoint of a fixed, fully enumerated FDT platform.
/// A second root, any downstream bridge or another function (even unbound)
/// invalidates this proof. This is boot discovery, not a hotplug reservation.
pub fn sole_direct_endpoint(root: super::fdt::NodeId) -> Option<DirectEndpoint> {
    let controllers = PCIE.get()?.lock();
    let [controller] = controllers.as_slice() else {
        return None;
    };
    let node = controller.ctrl.descriptor().fdt_node()?;
    if node.node_id() != root {
        return None;
    }
    controller.direct
}

// Fold the actual header walk, not the successful driver list. No downstream
// bus can be reachable without a bridge, which invalidates the flat topology
// even if bus numbering fails or the bridge has no registered children.
#[derive(Default)]
struct DirectBus {
    host: Option<PciFunction>,
    endpoint: Option<PciFunction>,
}

impl DirectBus {
    fn observe(mut self, function: PciFunction) -> Option<Self> {
        if !function.endpoint || function.address.bus() != 0 {
            return None;
        }
        let slot = match function.class {
            [0x06, 0, 0] => &mut self.host,
            [0x06, ..] => return None,
            _ => &mut self.endpoint,
        };
        if slot.replace(function).is_some() {
            return None;
        }
        Some(self)
    }

    fn bound(self, probed: &BTreeMap<PciAddress, Option<DeviceId>>) -> Option<DirectEndpoint> {
        let endpoint = self.endpoint?;
        Some(DirectEndpoint {
            host: self.host?,
            endpoint,
            device: probed.get(&endpoint.address).copied().flatten()?,
        })
    }
}

struct PcieEnumterator {
    ctrl: Device<PcieController>,
    // A driver that failed after taking the endpoint keeps its address claimed
    // for quarantine, but it did not publish a usable binding.
    probed: BTreeMap<PciAddress, Option<DeviceId>>,
    direct: Option<DirectEndpoint>,
}

impl PcieEnumterator {
    fn probe(
        &mut self,
        registers: &[DriverRegister],
        stop_if_fail: bool,
    ) -> Result<(), ProbeError> {
        let mut g = self.ctrl.lock().unwrap();
        let dma_coherent = g.dma_coherent();
        let iommu_map = g.iommu_map().cloned();

        self.direct = None;
        let mut bus = Some(DirectBus::default());
        let claimed = self.probed.clone();
        for ep in enumerate_observing_functions(
            &mut g,
            None,
            |addr| claimed.contains_key(&addr),
            |function| bus = bus.take().and_then(|bus| bus.observe(function)),
        ) {
            debug!("PCIe endpiont: {}", ep.endpoint);
            match self.probe_one(
                ep,
                registers,
                stop_if_fail,
                dma_coherent,
                iommu_map.as_ref(),
            ) {
                Ok(_) => {} // Successfully probed, move to the next
                Err(e) => {
                    if stop_if_fail {
                        return Err(e);
                    } else {
                        warn!("Probe failed: {e}");
                    }
                }
            }
        }

        self.direct = bus.and_then(|bus| bus.bound(&self.probed));
        Ok(())
    }

    fn probe_one(
        &mut self,
        endpoint: EnumeratedEndpoint,
        registers: &[DriverRegister],
        stop_if_fail: bool,
        dma_coherent: bool,
        iommu_map: Option<&PciIommuMap>,
    ) -> Result<(), ProbeError> {
        let intx_route = endpoint.intx_route;
        let bridge_depth = endpoint.bridge_depth;
        let bridges = endpoint.bridges;
        let endpoint = endpoint.endpoint;
        let address = endpoint.address();
        validate_bridge_path(address, bridge_depth, &bridges)?;
        if self.probed.contains_key(&address) {
            return Ok(());
        }
        // The enumerated endpoint and its root are the same controller, so the
        // identity comes from this controller's own descriptor rather than from
        // the endpoint or another registered root.
        let route = PciProbeRoute::new(PciRoot::of(&self.ctrl), bridge_depth, &bridges);

        let mut endpoint = EndpointRc::new(endpoint);
        let acpi = if route.root().fdt_node().is_none() {
            super::acpi::try_system()
        } else {
            None
        };
        if iommu_map.is_some() || acpi.is_some() {
            // No endpoint may keep firmware-enabled bus mastering while its
            // requester ID is still being resolved or its stream is attached.
            endpoint.update_command(|mut command| {
                command.remove(CommandRegister::BUS_MASTER_ENABLE);
                command
            });
        }
        let mut dma_coherent = dma_coherent;
        let iommu = match iommu_map {
            Some(map) => {
                let rid = (u16::from(address.bus()) << 8)
                    | (u16::from(address.device()) << 3)
                    | u16::from(address.function());
                let target = map.route(rid).map_err(|error| {
                    ProbeError::from(OnProbeError::other(format!(
                        "ambiguous IOMMU route for PCI endpoint {address}: {error:?}"
                    )))
                })?;
                if let Some(target) = target {
                    let provider = crate::fdt_phandle_to_device_id(target.iommu_phandle.into())
                        .ok_or_else(|| {
                            ProbeError::from(OnProbeError::other(format!(
                                "IOMMU phandle {:#x} for PCI endpoint {address} has no provider",
                                target.iommu_phandle
                            )))
                        })?;
                    Some(PciIommuRoute {
                        provider,
                        stream_id: StreamId(target.stream_id),
                        dma_mask: u64::MAX,
                    })
                } else {
                    None
                }
            }
            None => match acpi {
                Some(system) => {
                    let bound = acpi_iommu_route(system, address, &bridges)?;
                    if let Some((_, coherent)) = bound {
                        dma_coherent = coherent;
                    }
                    bound.map(|(route, _)| route)
                }
                None => None,
            },
        };

        if let Some(route) = iommu
            && bound_iommu_domain(address).is_none()
        {
            let provider = crate::get::<Iommu>(route.provider).map_err(|error| {
                ProbeError::from(OnProbeError::other(format!(
                    "IOMMU provider {:?} for PCI endpoint {address} is unavailable: {error:?}",
                    route.provider
                )))
            })?;
            let domain = provider
                .lock()
                .map_err(|error| {
                    ProbeError::from(OnProbeError::other(format!(
                        "failed to lock IOMMU provider {:?} for PCI endpoint {address}: {error:?}",
                        route.provider
                    )))
                })?
                .bind(route.stream_id)
                .map_err(|error| {
                    ProbeError::from(OnProbeError::other(format!(
                        "failed to bind PCI endpoint {address} to IOMMU stream {:?}: {error}",
                        route.stream_id
                    )))
                })?;
            bound_domains().lock().insert(address, domain);
        }

        for register in registers {
            let Some(pci_probe) = register.probe_kinds.iter().find_map(|probe| {
                if let ProbeKind::Pci { on_probe } = probe {
                    Some(on_probe)
                } else {
                    None
                }
            }) else {
                continue;
            };
            let mut desc = Descriptor::new();
            desc.name = register.name;
            desc.irq_parent = self.ctrl.descriptor().irq_parent;

            let info = PciInfo::from_endpoint(&endpoint, intx_route, dma_coherent, iommu);
            let device_id = desc.device_id();
            let plat_dev = PlatformDevice::new(desc);
            match (pci_probe)(ProbePci::new(info, &mut endpoint, plat_dev, route)) {
                Ok(_) => {
                    self.probed.insert(address, Some(device_id));
                    return Ok(());
                }
                Err(e) if endpoint.0.is_none() => {
                    // The driver took ownership before failing. It may have
                    // quarantined resources, so no later probe may reuse it.
                    self.probed.insert(address, None);
                    return Err(ProbeError::from(e));
                }
                Err(e) => match e {
                    OnProbeError::NotMatch => continue,
                    e => {
                        if stop_if_fail {
                            return Err(ProbeError::from(e));
                        }
                        warn!("Probe failed: {e}");
                    }
                },
            }
        }

        Ok(())
    }
}

pub(super) fn acpi_iommu_route(
    system: &super::acpi::System,
    address: PciAddress,
    bridges: &[PciAddress],
) -> Result<Option<(PciIommuRoute, bool)>, OnProbeError> {
    let Some(route) = system.pci_smmuv3_route(address, bridges)? else {
        return Ok(None);
    };
    let config = system.pci_dma_config(address, bridges)?;
    if config.coherent.is_some_and(|cca| cca != route.coherent_dma) {
        return Err(OnProbeError::other(format!(
            "PCI {address}: _CCA conflicts with IORT coherency"
        )));
    }
    if config.ranges.is_some() {
        return Err(OnProbeError::Unsupported(
            "SMMUv3 does not support composing a separate _DMA window with IOVA mappings",
        ));
    }
    let resource = super::acpi::AcpiResourceAddress::memory(route.base_address);
    let provider = system
        .resource_address_to_device_id(resource)
        .ok_or_else(|| {
            OnProbeError::other(format!("PCI {address}: IORT SMMUv3 provider unavailable"))
        })?;
    // The parser rejects missing limits and widths outside 1..=64.
    let route_info = PciIommuRoute {
        provider,
        stream_id: StreamId(route.stream_id),
        dma_mask: u64::MAX >> (64 - route.address_bits),
    };
    Ok(Some((route_info, route.coherent_dma)))
}

fn validate_bridge_path(
    address: PciAddress,
    bridge_depth: u8,
    bridges: &[PciAddress],
) -> Result<(), ProbeError> {
    if bridges.len() != usize::from(bridge_depth) {
        return Err(ProbeError::from(OnProbeError::other(format!(
            "PCI endpoint {address} reported bridge depth {bridge_depth}, but path has {} \
             bridge(s)",
            bridges.len()
        ))));
    }
    for (index, bridge) in bridges.iter().enumerate() {
        if bridge.segment() != address.segment() {
            return Err(ProbeError::from(OnProbeError::other(format!(
                "PCI bridge {bridge} segment does not match endpoint {address}"
            ))));
        }
        if *bridge == address {
            return Err(ProbeError::from(OnProbeError::other(format!(
                "PCI bridge path for {address} must exclude the endpoint itself"
            ))));
        }
        if bridges[..index].contains(bridge) {
            return Err(ProbeError::from(OnProbeError::other(format!(
                "PCI bridge path for {address} repeats bridge {bridge}"
            ))));
        }
    }
    Ok(())
}
