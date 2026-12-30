use alloc::format;
#[cfg(any(virtio_dev, feature = "arm-smmu-v3"))]
use alloc::sync::Arc;
#[cfg(feature = "arm-smmu-v3")]
use alloc::{collections::BTreeMap, vec::Vec};

use ax_sync::{RawSpinLock, RawSpinLockUnpinnedGuard};
#[cfg(any(
    feature = "arm-smmu-v3",
    feature = "ahci",
    feature = "intel-net",
    feature = "nvme",
    feature = "intel-hda",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
    all(feature = "net", feature = "pci")
))]
use dma_api::DeviceDma;
#[cfg(any(
    feature = "arm-smmu-v3",
    feature = "ahci",
    feature = "intel-net",
    feature = "nvme",
    feature = "intel-hda",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
    all(feature = "net", feature = "pci")
))]
use dma_api::DmaCoherency;
#[cfg(feature = "arm-smmu-v3")]
use dma_api::DmaOp;
use heapless::Vec as ArrayVec;
use mmio_api::MmioOp;
#[cfg(any(test, virtio_dev))]
use pcie::CommandRegister;
#[cfg(any(
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
use rdrive::probe::pci::ProbePci;
#[cfg(virtio_dev)]
use rdrive::probe::pci::{Endpoint, EndpointRc};
use rdrive::{
    PlatformDevice,
    probe::{
        OnProbeError,
        pci::{PciAddress, PciInfo, PciMem32, PciMem64},
    },
};
#[cfg(virtio_dev)]
use virtio_drivers::transport::{
    DeviceType, Transport,
    pci::{
        PciTransport,
        bus::{ConfigurationAccess, DeviceFunction, DeviceFunctionInfo, HeaderType, PciRoot},
        virtio_device_type,
    },
};

use crate::BindingIrq;
#[cfg(virtio_dev)]
use crate::virtio::VirtIoHalImpl;

mod acpi;
#[cfg(any(
    feature = "arm-smmu-v3",
    feature = "ahci",
    feature = "intel-net",
    feature = "nvme",
    feature = "intel-hda",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
    all(feature = "net", feature = "pci")
))]
mod endpoint_dma;
mod fdt;
#[cfg(feature = "arm-smmu-v3")]
mod iommu_dma;
#[cfg(feature = "ivshmem-pci")]
pub mod ivshmem;
/// PCI MSI and MSI-X target discovery and vector allocation leases.
pub mod msi;
#[cfg(any(feature = "intel-hda", feature = "virtio-snd", feature = "virtio-net"))]
pub(crate) mod probe;
#[cfg(feature = "virtio-net")]
mod virtio_net;
#[cfg(feature = "virtio-net")]
pub(crate) use virtio_net::take_virtio_net_transport;
#[cfg(feature = "arm-smmu-v3")]
mod smmu;
#[cfg(feature = "arm-smmu-v3")]
mod testdev;
pub(crate) use acpi::acpi_irq_for_endpoint;
pub(crate) use fdt::fdt_irq_for_endpoint;
#[cfg(feature = "iommu-dma-test")]
pub use iommu_dma::verify_failure_paths as verify_iommu_dma_failure_paths;
pub use msi::{PciIrqLease, PciMsiTarget, PciMsixAllocation};

const MAX_PCIE_LEGACY_IRQS: usize = 8;
#[cfg(virtio_dev)]
const MAX_TAKEN_ENDPOINT_CONFIGS: usize = 16;

fn raw_lock<T>(lock: &RawSpinLock<T>) -> RawSpinLockUnpinnedGuard<'_, T> {
    // SAFETY: PCI discovery/configuration excludes same-CPU re-entry around
    // each transaction; the raw lock serializes concurrent CPUs.
    unsafe { lock.lock_raw() }
}
const PCI_INTX_LINES: usize = 4;

#[cfg(any(
    feature = "arm-smmu-v3",
    feature = "ahci",
    feature = "intel-net",
    feature = "nvme",
    feature = "intel-hda",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
    all(feature = "net", feature = "pci")
))]
pub(crate) fn device_dma(probe: &ProbePci<'_>, dma_mask: u64) -> Result<DeviceDma, OnProbeError> {
    let info = probe.info();
    #[cfg(feature = "arm-smmu-v3")]
    if info.iommu.is_some() {
        return Ok(requester_dma(info)?.capability_with_mask(dma_mask));
    }
    if info.iommu.is_some() {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {} requires an IOMMU, but no DMA backend is available",
            info.address
        )));
    }
    // A firmware view that proves this requester's own windows binds them. A view
    // that proves nothing keeps the existing binding below, and a view that
    // contradicts itself is an error instead of a silent fallback.
    if let Some(dma) = endpoint_dma::direct_dma(probe.route(), info, dma_mask)? {
        return Ok(dma);
    }
    Ok(axklib::dma::device(dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        dma_coherency(info),
        dma_api::DmaConstraints::new(dma_mask),
    )))
}

/// One published DMA binding of a translated PCI requester.
///
/// The record keeps the domain instance the requester was bound to, the IOVA
/// allocator shared by every capability and MSI lease of the function, and the
/// capability published first. Later requests derive their capability from
/// that one, so a requester never claims two DMA devices.
#[cfg(feature = "arm-smmu-v3")]
struct PciRequesterDma {
    /// Firmware route and coherency this binding was published for.
    info: PciInfo,
    /// Domain instance that owns this requester's translations.
    domain: Arc<dyn rdif_iommu::IommuDomain>,
    /// IOVA allocator and mapping backend shared inside the requester.
    backend: Arc<iommu_dma::IommuDma>,
    /// First published capability; every later request derives from it.
    capability: DeviceDma,
}

#[cfg(feature = "arm-smmu-v3")]
impl PciRequesterDma {
    /// Restricts the published capability to `dma_mask`.
    ///
    /// The published capability carries no address mask because the IOVA
    /// aperture of the bound domain already bounds every allocation, so a mask
    /// tightens one capability instead of naming a second device.
    fn capability_with_mask(&self, dma_mask: u64) -> DeviceDma {
        self.capability
            .with_constraints(dma_api::DmaConstraints::new(dma_mask))
    }

    /// Rejects a request that describes a different device than this binding.
    ///
    /// `domain` is the domain the registry binds to the requester right now.
    /// The record's own reference is never accepted as that evidence.
    fn verify(
        &self,
        info: PciInfo,
        domain: &Arc<dyn rdif_iommu::IommuDomain>,
    ) -> Result<(), OnProbeError> {
        if info.iommu != self.info.iommu {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA for a different firmware IOMMU route",
                info.address
            )));
        }
        if dma_coherency(info) != self.capability.info().coherency() {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested DMA with a different coherency",
                info.address
            )));
        }
        self.owns_domain(info.address, domain)
    }

    /// Rejects a record that no longer owns the requester's live domain.
    fn owns_domain(
        &self,
        address: PciAddress,
        domain: &Arc<dyn rdif_iommu::IommuDomain>,
    ) -> Result<(), OnProbeError> {
        if !Arc::ptr_eq(domain, &self.domain) {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {address} is bound to a different IOMMU domain than its DMA record"
            )));
        }
        Ok(())
    }
}

/// Returns the domain the registry binds to `address` right now.
///
/// Records are published and revalidated against this answer, never against a
/// historical reference. The registry only appends bindings, and PCI discovery
/// serializes probes, so a missing entry means the requester has no live
/// binding to publish a capability for.
#[cfg(feature = "arm-smmu-v3")]
fn bound_domain(address: PciAddress) -> Result<Arc<dyn rdif_iommu::IommuDomain>, OnProbeError> {
    rdrive::probe::pci::bound_iommu_domain(address).ok_or_else(|| {
        OnProbeError::other(format!("PCI endpoint {address} has no bound IOMMU domain"))
    })
}

#[cfg(feature = "arm-smmu-v3")]
static IOMMU_DMA: RawSpinLock<BTreeMap<PciAddress, Arc<PciRequesterDma>>> =
    RawSpinLock::new(BTreeMap::new());

/// Returns the published binding of `info`, publishing it on first use.
///
/// The record is built under the map lock and becomes reachable only through
/// the map, so a failed construction leaves neither a half-built candidate nor
/// a second domain instance behind for another requester to observe.
#[cfg(feature = "arm-smmu-v3")]
fn requester_dma(info: PciInfo) -> Result<Arc<PciRequesterDma>, OnProbeError> {
    let address = info.address;
    if info.iommu.is_none() {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {address} has no firmware IOMMU route for a translated DMA binding"
        )));
    }
    // Resolve the live binding before taking the record lock, so revalidating a
    // published record never nests another registry lookup inside it.
    let domain = bound_domain(address)?;
    let mut bindings = raw_lock(&IOMMU_DMA);
    if let Some(binding) = bindings.get(&address) {
        binding.verify(info, &domain)?;
        return Ok(binding.clone());
    }
    let backend = Arc::new(iommu_dma::IommuDma::new(
        domain.clone(),
        dma_coherency(info),
    ));
    let capability = backend
        .device(dma_api::DmaDeviceInfo::new(
            backend.domain_id(),
            dma_coherency(info),
            dma_api::DmaConstraints::new(u64::MAX),
        ))
        .map_err(|err| OnProbeError::other(format!("PCI DMA backend failed: {err}")))?;
    let binding = Arc::new(PciRequesterDma {
        info,
        domain,
        backend,
        capability,
    });
    bindings.insert(address, binding.clone());
    Ok(binding)
}

/// Shares the IOVA backend of `info` with its MSI-X doorbell mappings.
#[cfg(feature = "arm-smmu-v3")]
pub(crate) fn iommu_backend(info: PciInfo) -> Result<Arc<iommu_dma::IommuDma>, OnProbeError> {
    Ok(requester_dma(info)?.backend.clone())
}

/// Returns the DMA capability already published for a PCI requester.
///
/// This entry serves diagnostics and tests: it reads the published binding and
/// never creates one. The record must still own the domain the registry binds
/// to `address`, so a requester that lost or changed its binding cannot keep
/// using a historical capability.
#[cfg(feature = "arm-smmu-v3")]
pub fn bound_dma(address: PciAddress, mask: u64) -> Result<DeviceDma, OnProbeError> {
    let domain = bound_domain(address)?;
    let binding = raw_lock(&IOMMU_DMA).get(&address).cloned().ok_or_else(|| {
        OnProbeError::other(format!("PCI endpoint {address} has no bound DMA backend"))
    })?;
    binding.owns_domain(address, &domain)?;
    Ok(binding.capability_with_mask(mask))
}

/// Diagnostics for translated PCI requesters that have acquired a DMA backend.
#[cfg(feature = "arm-smmu-v3")]
pub fn bound_pci_endpoints() -> Vec<(PciAddress, dma_api::DmaDomainId)> {
    raw_lock(&IOMMU_DMA)
        .iter()
        .map(|(address, binding)| (*address, binding.capability.info().domain()))
        .collect()
}

/// One proven window: `(device start, host start, length)`.
pub type DirectWindowFacts = (u64, u64, u64);

/// Immutable facts of one published direct PCI binding.
///
/// Only plain data leaves the binding owner here: a caller can tell a
/// window-scoped direct binding apart from a requester that kept the platform
/// binding, and can never be handed a capability it did not probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectBindingFacts {
    /// Requester these facts were published for.
    pub address: PciAddress,
    /// Windows in canonical order, `(device start, host start, length)`.
    pub windows: alloc::vec::Vec<DirectWindowFacts>,
    /// Address ceiling derived from those windows.
    pub ceiling: u64,
}

/// Lists the immutable facts of the PCI requesters bound from their own tagged
/// root `dma-ranges`.
#[cfg(any(
    all(feature = "net", feature = "pci"),
    feature = "ahci",
    feature = "arm-smmu-v3",
    feature = "intel-hda",
    feature = "intel-net",
    feature = "nvme",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
))]
pub fn bound_direct_endpoints() -> alloc::vec::Vec<DirectBindingFacts> {
    endpoint_dma::published_bindings()
}

/// Requires one published direct binding to refuse an address outside its window.
///
/// `Ok` reports a refused request; a binding that serves it returns the error that
/// names the address it handed out. This is the in-kernel test seam for the window
/// scope: the request runs inside the owner, the capability is never returned, and
/// the probe-free caller only learns the verdict.
#[cfg(all(
    feature = "pci-direct-dma-test",
    any(
        all(feature = "net", feature = "pci"),
        feature = "ahci",
        feature = "arm-smmu-v3",
        feature = "intel-hda",
        feature = "intel-net",
        feature = "nvme",
        feature = "realtek-rtl8125",
        feature = "xhci-pci",
    )
))]
pub fn require_direct_window_refusal(
    address: PciAddress,
    dma_mask: u64,
) -> Result<(), OnProbeError> {
    endpoint_dma::require_window_refusal(address, dma_mask)
}

/// Drains the controller event queue and returns its cumulative fault count.
#[cfg(feature = "arm-smmu-v3")]
pub fn iommu_fault_count(address: PciAddress) -> Result<u64, OnProbeError> {
    if rdrive::probe::pci::bound_iommu_domain(address).is_none() {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {address} has no IOMMU domain"
        )));
    }
    smmu::fault_count()
}

/// One decoded SMMU event queue entry for PCI diagnostics.
#[cfg(feature = "arm-smmu-v3")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciIommuFault {
    /// SMMU stream ID associated with the faulting transaction.
    pub stream_id: u32,
    /// Faulting I/O virtual address reported by the SMMU.
    pub address: u64,
    /// SMMU event queue event identifier.
    pub event_id: u8,
}

/// Drains fault records for the controller serving a bound PCI requester.
#[cfg(feature = "arm-smmu-v3")]
pub fn iommu_drain_faults(address: PciAddress) -> Result<Vec<PciIommuFault>, OnProbeError> {
    if rdrive::probe::pci::bound_iommu_domain(address).is_none() {
        return Err(OnProbeError::other(format!(
            "PCI endpoint {address} has no IOMMU domain"
        )));
    }
    Ok(smmu::drain_faults()?
        .into_iter()
        .map(|fault| PciIommuFault {
            stream_id: fault.stream.0,
            address: fault.address,
            event_id: fault.event_id,
        })
        .collect())
}

#[cfg(feature = "arm-smmu-v3")]
pub use testdev::iommu_testdev_endpoint;

#[cfg(any(
    feature = "arm-smmu-v3",
    feature = "ahci",
    feature = "intel-net",
    feature = "nvme",
    feature = "intel-hda",
    feature = "realtek-rtl8125",
    feature = "xhci-pci",
    all(feature = "net", feature = "pci")
))]
pub(crate) const fn dma_coherency(info: PciInfo) -> DmaCoherency {
    if info.dma_coherent {
        DmaCoherency::Coherent
    } else {
        DmaCoherency::NonCoherent
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LegacyIrq {
    binding: BindingIrq,
    raw: Option<usize>,
}

impl LegacyIrq {
    fn try_legacy(raw: usize) -> Option<Self> {
        let binding = BindingIrq::try_legacy(raw).ok()?;
        Some(Self {
            binding,
            raw: Some(raw),
        })
    }
    fn native(binding: BindingIrq, raw: Option<usize>) -> Self {
        Self { binding, raw }
    }

    fn legacy_num(&self) -> Option<usize> {
        self.raw.or_else(|| self.binding.legacy_num())
    }
    fn native_binding(&self) -> Option<BindingIrq> {
        self.binding
            .legacy_num()
            .is_none()
            .then(|| self.binding.clone())
    }
}

#[derive(Clone)]
struct LegacyIrqRoute {
    bus_start: u8,
    bus_end: u8,
    irqs: ArrayVec<LegacyIrq, PCI_INTX_LINES>,
}

impl LegacyIrqRoute {
    fn from_irqs(bus_start: u8, bus_end: u8, irq_list: &[usize]) -> Option<Self> {
        let mut irqs: ArrayVec<LegacyIrq, PCI_INTX_LINES> = ArrayVec::new();
        for irq in irq_list.iter().take(PCI_INTX_LINES) {
            irqs.push(LegacyIrq::try_legacy(*irq)?).ok()?;
        }
        Self::from_legacy_irqs(bus_start, bus_end, &irqs)
    }

    fn from_legacy_irqs(bus_start: u8, bus_end: u8, irq_list: &[LegacyIrq]) -> Option<Self> {
        let irq_count = irq_list.len().min(PCI_INTX_LINES);
        if irq_count == 0 {
            return None;
        }

        let mut irqs: ArrayVec<LegacyIrq, PCI_INTX_LINES> = ArrayVec::new();
        for irq in &irq_list[..irq_count] {
            irqs.push(irq.clone()).ok()?;
        }
        Some(Self {
            bus_start,
            bus_end,
            irqs,
        })
    }

    fn matches_irqs(&self, bus_start: u8, bus_end: u8, irq_list: &[usize]) -> bool {
        let mut irqs: ArrayVec<LegacyIrq, PCI_INTX_LINES> = ArrayVec::new();
        for irq in irq_list.iter().take(PCI_INTX_LINES) {
            let Some(irq) = LegacyIrq::try_legacy(*irq) else {
                return false;
            };
            if irqs.push(irq).is_err() {
                return false;
            }
        }
        self.matches_legacy_irqs(bus_start, bus_end, &irqs)
    }

    fn matches_legacy_irqs(&self, bus_start: u8, bus_end: u8, irq_list: &[LegacyIrq]) -> bool {
        let irq_count = irq_list.len().min(PCI_INTX_LINES);
        self.bus_start == bus_start
            && self.bus_end == bus_end
            && self.irqs.len() == irq_count
            && self.irqs.iter().eq(irq_list[..irq_count].iter())
    }
    fn native_binding_for(&self, info: PciInfo) -> Option<BindingIrq> {
        let route = info.intx_route?;
        if info.address.bus() < self.bus_start
            || info.address.bus() > self.bus_end
            || !(1..=PCI_INTX_LINES as u8).contains(&route.root_pin)
        {
            return None;
        }

        let irq_count = self.irqs.len();
        let route_index = if irq_count == 1 {
            0
        } else {
            (usize::from(route.root_device) + usize::from(route.root_pin) - 1) % irq_count
        };
        self.irqs
            .get(route_index)
            .and_then(LegacyIrq::native_binding)
    }

    fn irq_for(&self, info: PciInfo) -> Option<usize> {
        let route = info.intx_route?;
        if info.address.bus() < self.bus_start
            || info.address.bus() > self.bus_end
            || !(1..=PCI_INTX_LINES as u8).contains(&route.root_pin)
        {
            return None;
        }

        let irq_count = self.irqs.len();
        let route_index = if irq_count == 1 {
            0
        } else {
            (usize::from(route.root_device) + usize::from(route.root_pin) - 1) % irq_count
        };
        self.irqs.get(route_index).and_then(LegacyIrq::legacy_num)
    }
}

static LEGACY_IRQ_ROUTES: RawSpinLock<ArrayVec<LegacyIrqRoute, MAX_PCIE_LEGACY_IRQS>> =
    RawSpinLock::new(ArrayVec::new());
#[cfg(virtio_dev)]
static TAKEN_ENDPOINT_CONFIGS: RawSpinLock<
    ArrayVec<TakenEndpointConfig, MAX_TAKEN_ENDPOINT_CONFIGS>,
> = RawSpinLock::new(ArrayVec::new());

/// Stable name used for PCI ECAM controller registrations and diagnostics.
pub const DEVICE_NAME: &str = "pci-ecam";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DynamicPciIrqSource {
    Acpi,
    Fdt,
}

/// Returns whether this build includes any PCI endpoint driver.
///
/// The value is determined at compile time from enabled driver features.
pub const fn has_pci_endpoint_drivers() -> bool {
    cfg!(any(
        feature = "ahci",
        feature = "intel-net",
        feature = "realtek-rtl8125",
        feature = "motorcomm-yt6801",
        feature = "nvme",
        feature = "intel-hda",
        feature = "xhci-pci",
        feature = "ivshmem-pci",
        feature = "virtio-net",
        feature = "virtio-gpu-base",
        feature = "virtio-input",
        feature = "virtio-socket",
        feature = "list-pci-devices",
    ))
}

/// Registers legacy PCI INTx IRQ routes for an ECAM controller.
///
/// Registers routes for segment 0. The bus range is derived from `ecam_size`,
/// assuming a 1 MiB configuration window per bus. `irqs` supplies up to four
/// IRQs for root interrupt pins INTA through INTD; an empty slice is ignored.
pub fn register_ecam_legacy_irq_routes(irqs: &[usize], ecam_size: usize) {
    if irqs.is_empty() {
        return;
    }

    let bus_count = ecam_size >> 20;
    let bus_end = bus_count.saturating_sub(1).min(usize::from(u8::MAX)) as u8;
    register_legacy_irq_routes(0, bus_end, irqs);
}

/// Extracts a 32-bit PCI MMIO window from range pairs.
///
/// `ranges` contains `(address, size)` entries; the second entry is interpreted
/// as the 32-bit MMIO window. Returns `None` when the entry is missing, has zero
/// size, or does not fit in a 32-bit address and length.
pub fn pci_mem32_from_ranges(ranges: &[(usize, usize)]) -> Option<PciMem32> {
    let (address, size) = ranges.get(1).copied()?;
    if size == 0 {
        return None;
    }
    Some(PciMem32 {
        address: u32::try_from(address).ok()?,
        size: u32::try_from(size).ok()?,
    })
}

/// Extracts a 64-bit PCI MMIO window from range pairs.
///
/// `ranges` contains `(address, size)` entries; the third entry is interpreted
/// as the 64-bit MMIO window. Returns `None` when the entry is missing or has
/// zero size, or when the host address width cannot represent it.
pub fn pci_mem64_from_ranges(ranges: &[(usize, usize)]) -> Option<PciMem64> {
    let (address, size) = ranges.get(2).copied()?;
    if size == 0 || usize::BITS <= 32 {
        return None;
    }
    Some(PciMem64 {
        address: address as u64,
        size: size as u64,
    })
}

/// Registers an ECAM PCIe controller using the platform MMIO access backend.
///
/// `ecam_base` and `ecam_size` describe the configuration aperture in bytes.
/// `mem32` and `mem64` optionally advertise controller MMIO windows.
///
/// # Errors
///
/// Returns [`OnProbeError::NotMatch`] when no PCI endpoint driver is compiled
/// in or the aperture is empty, and an error when the controller cannot be
/// created.
///
/// # Panics
///
/// Panics if the platform device already exposes a PCIe controller.
pub fn register_ecam_controller(
    plat_dev: PlatformDevice,
    ecam_base: usize,
    ecam_size: usize,
    mem32: Option<PciMem32>,
    mem64: Option<PciMem64>,
    dma_coherent: bool,
) -> Result<(), OnProbeError> {
    register_ecam_controller_with_mmio_op(
        plat_dev,
        ecam_base,
        ecam_size,
        mem32,
        mem64,
        dma_coherent,
        axklib::mmio::op(),
    )
}

/// Registers an ECAM PCIe controller with an explicit MMIO operation backend.
///
/// `mmio_op` supplies the architecture-specific accesses used to configure the
/// controller. The other arguments are the same as for
/// [`register_ecam_controller`].
///
/// # Errors
///
/// Returns [`OnProbeError::NotMatch`] when no PCI endpoint driver is compiled
/// in or the aperture is empty, and an error if controller creation fails.
///
/// # Panics
///
/// Panics if the platform device already exposes a PCIe controller.
pub fn register_ecam_controller_with_mmio_op(
    plat_dev: PlatformDevice,
    ecam_base: usize,
    ecam_size: usize,
    mem32: Option<PciMem32>,
    mem64: Option<PciMem64>,
    dma_coherent: bool,
    mmio_op: &'static dyn MmioOp,
) -> Result<(), OnProbeError> {
    if !has_pci_endpoint_drivers() {
        return Err(OnProbeError::NotMatch);
    }

    if ecam_base == 0 || ecam_size == 0 {
        return Err(OnProbeError::NotMatch);
    }

    let controller = rdrive::probe::pci::new_driver_generic(ecam_base, ecam_size, mmio_op)
        .map_err(|err| OnProbeError::other(format!("failed to create PCIe controller: {err:?}")))?;
    register_config_controller(plat_dev, controller, mem32, mem64, dma_coherent);
    log::info!("registered PCIe ECAM controller");
    Ok(())
}

fn register_config_controller(
    plat_dev: PlatformDevice,
    mut controller: rdrive::probe::pci::PcieController,
    mem32: Option<PciMem32>,
    mem64: Option<PciMem64>,
    dma_coherent: bool,
) {
    controller.set_dma_coherent(dma_coherent);

    if let Some(mem32) = mem32 {
        controller.set_mem32(mem32, false);
    }
    if let Some(mem64) = mem64 {
        controller.set_mem64(mem64, true);
    }
    plat_dev.register_pcie(controller);
}

/// Resolves the firmware or legacy interrupt binding for a PCI endpoint's
/// INTx pin.
///
/// With ACPI available, the endpoint's INTx route is resolved through ACPI
/// `_PRT`; with FDT available, a registered native legacy route takes priority
/// over the FDT interrupt map. Without dynamic firmware routing, registered
/// legacy routes are tried before the endpoint's programmed interrupt line.
/// When ACPI or FDT is active, an endpoint with no `intx_route` yields `None`
/// instead of falling back to the programmed interrupt line.
///
/// Returns `Ok(None)` when no route applies.
///
/// # Errors
///
/// Returns [`OnProbeError`] when firmware routing fails or a resolved legacy
/// IRQ does not fit the IRQ framework's hardware line width.
pub fn resolve_intx_binding(info: PciInfo) -> Result<Option<BindingIrq>, OnProbeError> {
    resolve_intx_binding_with_resolvers(
        info,
        dynamic_pci_irq_source(),
        crate::pci::acpi_irq_for_endpoint,
        crate::pci::fdt_irq_for_endpoint,
        native_legacy_binding_for_endpoint,
        legacy_irq_for_endpoint,
        interrupt_line_irq,
    )
}

/// Resolves a PCI endpoint's INTx pin to a legacy IRQ number.
///
/// This is [`resolve_intx_binding`] reduced to bindings that carry a legacy
/// interrupt number; deferred ACPI/FDT bindings return `Ok(None)`.
///
/// # Errors
///
/// Returns [`OnProbeError`] if interrupt resolution fails or the legacy IRQ
/// cannot be represented.
pub fn resolve_intx_irq(info: PciInfo) -> Result<Option<usize>, OnProbeError> {
    resolve_intx_binding(info).map(|irq| irq.and_then(|irq| irq.legacy_num()))
}

/// Masks PCI INTx and enables I/O, memory, and bus mastering for a captured
/// VirtIO endpoint.
///
/// The endpoint must have been captured by a VirtIO transport handoff. The
/// command register gains I/O, memory, and bus-master enables while INTx is
/// masked until the guest route is ready.
///
/// # Errors
///
/// Returns [`OnProbeError::NotMatch`] when the endpoint has no INTx pin or no
/// captured configuration, and [`OnProbeError::Unsupported`] when VirtIO
/// endpoint handoff is not compiled into this build.
pub fn prepare_intx_passthrough(info: PciInfo) -> Result<(), OnProbeError> {
    #[cfg(virtio_dev)]
    {
        if info.interrupt_pin == 0 {
            return Err(OnProbeError::NotMatch);
        }

        let bdf = as_device_function(info.address);
        let configs = raw_lock(&TAKEN_ENDPOINT_CONFIGS);
        let config = configs
            .iter()
            .find(|config| config.bdf == bdf)
            .ok_or(OnProbeError::NotMatch)?;

        config
            .access
            .update_command(prepare_intx_passthrough_command);
        log::info!(
            "prepared PCI INTx passthrough endpoint {} with native config handoff",
            info.address
        );
        Ok(())
    }

    #[cfg(not(virtio_dev))]
    {
        let _ = info;
        Err(OnProbeError::Unsupported(
            "PCI INTx passthrough handoff requires captured endpoint config access",
        ))
    }
}

/// Unmasks PCI INTx for a captured VirtIO endpoint.
///
/// The endpoint must have been prepared by [`prepare_intx_passthrough`] after
/// its guest interrupt route was installed.
///
/// # Errors
///
/// Returns [`OnProbeError::NotMatch`] when the endpoint has no INTx pin or no
/// captured configuration, and [`OnProbeError::Unsupported`] when VirtIO
/// endpoint handoff is not compiled into this build.
pub fn unmask_intx_passthrough(info: PciInfo) -> Result<(), OnProbeError> {
    #[cfg(virtio_dev)]
    {
        if info.interrupt_pin == 0 {
            return Err(OnProbeError::NotMatch);
        }

        let bdf = as_device_function(info.address);
        let configs = raw_lock(&TAKEN_ENDPOINT_CONFIGS);
        let config = configs
            .iter()
            .find(|config| config.bdf == bdf)
            .ok_or(OnProbeError::NotMatch)?;

        config
            .access
            .update_command(unmask_intx_passthrough_command);
        log::info!(
            "unmasked PCI INTx passthrough endpoint {} after guest route became ready",
            info.address
        );
        Ok(())
    }

    #[cfg(not(virtio_dev))]
    {
        let _ = info;
        Err(OnProbeError::Unsupported(
            "PCI INTx passthrough handoff requires captured endpoint config access",
        ))
    }
}

#[cfg(any(test, virtio_dev))]
fn prepare_intx_passthrough_command(mut command: CommandRegister) -> CommandRegister {
    command.insert(
        CommandRegister::IO_ENABLE
            | CommandRegister::MEMORY_ENABLE
            | CommandRegister::BUS_MASTER_ENABLE
            | CommandRegister::INTERRUPT_DISABLE,
    );
    command
}

#[cfg(any(test, virtio_dev))]
fn unmask_intx_passthrough_command(mut command: CommandRegister) -> CommandRegister {
    command.remove(CommandRegister::INTERRUPT_DISABLE);
    command
}

#[cfg(test)]
fn resolve_intx_irq_with_resolvers(
    info: PciInfo,
    dynamic_source: Option<DynamicPciIrqSource>,
    acpi_irq: impl FnOnce(PciInfo) -> Result<Option<usize>, OnProbeError>,
    fdt_irq: impl FnOnce(PciInfo) -> Result<Option<usize>, OnProbeError>,
    native_legacy_irq: impl FnOnce(PciInfo) -> Option<BindingIrq>,
    legacy_irq: impl FnOnce(PciInfo) -> Option<usize>,
    interrupt_line: impl FnOnce(u8) -> Option<usize>,
) -> Result<Option<usize>, OnProbeError> {
    resolve_intx_binding_with_resolvers(
        info,
        dynamic_source,
        |info| legacy_irq_result(acpi_irq(info)?),
        |info| legacy_irq_result(fdt_irq(info)?),
        native_legacy_irq,
        legacy_irq,
        interrupt_line,
    )
    .map(|irq| irq.and_then(|irq| irq.legacy_num()))
}

fn resolve_intx_binding_with_resolvers(
    info: PciInfo,
    dynamic_source: Option<DynamicPciIrqSource>,
    acpi_irq: impl FnOnce(PciInfo) -> Result<Option<BindingIrq>, OnProbeError>,
    fdt_irq: impl FnOnce(PciInfo) -> Result<Option<BindingIrq>, OnProbeError>,
    native_legacy_irq: impl FnOnce(PciInfo) -> Option<BindingIrq>,
    legacy_irq: impl FnOnce(PciInfo) -> Option<usize>,
    interrupt_line: impl FnOnce(u8) -> Option<usize>,
) -> Result<Option<BindingIrq>, OnProbeError> {
    match dynamic_source {
        Some(DynamicPciIrqSource::Acpi) => {
            if info.intx_route.is_none() {
                return Ok(None);
            }
            return acpi_irq(info);
        }
        Some(DynamicPciIrqSource::Fdt) => {
            if info.intx_route.is_none() {
                return Ok(None);
            }
            if let Some(irq) = native_legacy_irq(info) {
                return Ok(Some(irq));
            }
            return fdt_irq(info);
        }
        None => {}
    }

    if let Some(irq) = legacy_irq(info) {
        return legacy_irq_result(Some(irq));
    }

    legacy_irq_result(interrupt_line(info.interrupt_line))
}

fn legacy_irq_result(raw: Option<usize>) -> Result<Option<BindingIrq>, OnProbeError> {
    raw.map(legacy_binding).transpose()
}

fn legacy_binding(raw: usize) -> Result<BindingIrq, OnProbeError> {
    BindingIrq::try_legacy(raw).map_err(|_| {
        OnProbeError::other(format!(
            "legacy PCI INTx IRQ {raw} exceeds IRQ framework hardware line width"
        ))
    })
}

fn dynamic_pci_irq_source() -> Option<DynamicPciIrqSource> {
    select_dynamic_pci_irq_source(
        rdrive::probe::acpi::with_acpi(|_| ()).is_some(),
        rdrive::with_fdt(|_| ()).is_some(),
    )
}

fn select_dynamic_pci_irq_source(has_acpi: bool, has_fdt: bool) -> Option<DynamicPciIrqSource> {
    if has_acpi {
        Some(DynamicPciIrqSource::Acpi)
    } else if has_fdt {
        Some(DynamicPciIrqSource::Fdt)
    } else {
        None
    }
}

/// Looks up a registered legacy IRQ route for a PCI endpoint.
///
/// Returns `None` when the endpoint has no INTx route, its bus and root pin do
/// not match a registered bus range, or the selected route is not a legacy IRQ.
pub fn legacy_irq_for_endpoint(info: PciInfo) -> Option<usize> {
    raw_lock(&LEGACY_IRQ_ROUTES)
        .iter()
        .find_map(|route| route.irq_for(info))
}

fn native_legacy_binding_for_endpoint(info: PciInfo) -> Option<BindingIrq> {
    raw_lock(&LEGACY_IRQ_ROUTES)
        .iter()
        .find_map(|route| route.native_binding_for(info))
}

/// Looks up a registered legacy IRQ route for a PCI address.
///
/// This is a convenience wrapper that synthesizes a root route from
/// `address`'s device and function at INTA.
pub fn legacy_irq_for_address(address: PciAddress) -> Option<usize> {
    legacy_irq_for_endpoint(PciInfo {
        address,
        interrupt_pin: 1,
        interrupt_line: 0,
        dma_coherent: false,
        iommu: None,
        intx_route: Some(rdrive::probe::pci::PciIntxRoute {
            root_device: address.device(),
            root_function: address.function(),
            root_pin: 1,
        }),
    })
}

pub(crate) const fn legacy_line_to_irq(line: u8) -> usize {
    legacy_line_to_irq_for_platform(line, cfg!(target_arch = "x86_64"))
}

fn interrupt_line_irq(line: u8) -> Option<usize> {
    if line == 0 || line == u8::MAX {
        return None;
    }
    Some(legacy_line_to_irq(line))
}

const fn legacy_line_to_irq_for_platform(line: u8, is_x86_64: bool) -> usize {
    let base = if is_x86_64 { 0x30 } else { 0 };

    base + line as usize
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use core::cell::Cell;

    use rdrive::probe::{
        OnProbeError,
        pci::{PciAddress, PciInfo, PciIntxRoute},
    };

    use super::{
        DynamicPciIrqSource, LegacyIrqRoute, legacy_line_to_irq_for_platform,
        prepare_intx_passthrough_command, resolve_intx_binding_with_resolvers,
        resolve_intx_irq_with_resolvers, select_dynamic_pci_irq_source,
        unmask_intx_passthrough_command,
    };
    use crate::{BindingIrq, BindingIrqSource};
    #[test]
    fn x86_64_legacy_line_uses_dynamic_ioapic_base() {
        assert_eq!(legacy_line_to_irq_for_platform(9, true), 0x39);
    }

    #[test]
    fn non_x86_64_legacy_line_remains_raw_irq() {
        assert_eq!(legacy_line_to_irq_for_platform(9, false), 9);
    }

    #[test]
    fn legacy_route_uses_swizzled_root_device_and_pin() {
        let route = LegacyIrqRoute::from_irqs(0, 8, &[40, 41, 42, 43]).unwrap();
        let info = PciInfo {
            address: PciAddress::new(0, 2, 7, 0),
            interrupt_pin: 1,
            interrupt_line: 0,
            dma_coherent: false,
            iommu: None,
            intx_route: Some(PciIntxRoute {
                root_device: 2,
                root_function: 0,
                root_pin: 4,
            }),
        };

        assert_eq!(route.irq_for(info), Some(41));
    }

    #[test]
    fn legacy_route_ignores_endpoints_without_intx_route() {
        let route = LegacyIrqRoute::from_irqs(0, 8, &[40, 41, 42, 43]).unwrap();
        let info = PciInfo {
            address: PciAddress::new(0, 2, 7, 0),
            interrupt_pin: 1,
            interrupt_line: 0,
            dma_coherent: false,
            iommu: None,
            intx_route: None,
        };

        assert_eq!(route.irq_for(info), None);
    }

    #[test]
    fn resolve_intx_irq_source_prefers_acpi_when_both_backends_exist() {
        assert_eq!(
            select_dynamic_pci_irq_source(true, true),
            Some(DynamicPciIrqSource::Acpi)
        );
    }

    #[test]
    fn resolve_intx_irq_acpi_error_does_not_fallback_to_fdt_or_legacy() {
        let info = endpoint_with_intx_route();
        let fdt_called = Cell::new(false);
        let legacy_called = Cell::new(false);
        let line_called = Cell::new(false);

        let err = resolve_intx_irq_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Acpi),
            |_| Err(OnProbeError::other("acpi irq failed")),
            |_| {
                fdt_called.set(true);
                Ok(Some(55))
            },
            |_| None,
            |_| {
                legacy_called.set(true);
                Some(66)
            },
            |_| {
                line_called.set(true);
                Some(77)
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("acpi irq failed"));
        assert!(!fdt_called.get());
        assert!(!legacy_called.get());
        assert!(!line_called.get());
    }

    #[test]
    fn resolve_intx_binding_acpi_keeps_gsi_source_native() {
        let info = endpoint_with_intx_route();
        let irq = resolve_intx_binding_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Acpi),
            |_| Ok(Some(BindingIrq::acpi_gsi(18))),
            |_| Ok(Some(BindingIrq::acpi_gsi(19))),
            |_| None,
            |_| Some(66),
            |_| Some(77),
        )
        .unwrap()
        .unwrap();

        assert_eq!(irq.legacy_num(), None);
        assert_eq!(
            irq.as_irq_source(),
            Some(irq_framework::IrqSource::AcpiGsi(18))
        );
    }

    #[test]
    fn resolve_intx_binding_acpi_keeps_route_metadata_native() {
        let info = endpoint_with_intx_route();
        let controller = rdrive::DeviceId::new();
        let route = irq_framework::AcpiGsiRoute {
            gsi: 10,
            vector: 0x3a,
            controller: irq_framework::AcpiGsiController::IoApic,
            controller_id: 0,
            controller_address: 0xfec0_0000,
            controller_input: 10,
            trigger: irq_framework::AcpiIrqTrigger::Level,
            polarity: irq_framework::AcpiIrqPolarity::ActiveLow,
        };
        let irq = resolve_intx_binding_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Acpi),
            |_| Ok(Some(BindingIrq::acpi_gsi_route(route))),
            |_| {
                Ok(Some(BindingIrq::fdt_interrupt_with_controller(
                    controller,
                    [0, 42, 4],
                )))
            },
            |_| None,
            |_| Some(66),
            |_| Some(77),
        )
        .unwrap()
        .unwrap();

        assert_eq!(irq.legacy_num(), None);
        assert_eq!(
            irq.as_irq_source(),
            Some(irq_framework::IrqSource::AcpiGsiRoute(route))
        );
    }

    #[test]
    fn resolve_intx_binding_fdt_keeps_interrupt_cells_native() {
        let info = endpoint_with_intx_route();
        let controller = rdrive::DeviceId::new();
        let irq = resolve_intx_binding_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Fdt),
            |_| Ok(Some(BindingIrq::acpi_gsi(18))),
            |_| {
                Ok(Some(BindingIrq::fdt_interrupt_with_controller(
                    controller,
                    [0, 42, 4],
                )))
            },
            |_| None,
            |_| Some(66),
            |_| Some(77),
        )
        .unwrap()
        .unwrap();

        assert_eq!(irq.legacy_num(), None);
        let BindingIrq::Source(BindingIrqSource::FdtInterrupt(spec)) = irq else {
            panic!("expected native FDT interrupt binding");
        };
        assert_eq!(spec.controller, controller);
        assert_eq!(spec.cells, [0, 42, 4]);
    }

    #[test]
    fn resolve_intx_binding_fdt_prefers_registered_native_legacy_route() {
        let info = endpoint_with_intx_route();
        let fdt_called = Cell::new(false);
        let legacy_called = Cell::new(false);
        let line_called = Cell::new(false);
        let controller = rdrive::DeviceId::new();
        let irq = resolve_intx_binding_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Fdt),
            |_| Ok(Some(BindingIrq::acpi_gsi(18))),
            |_| {
                fdt_called.set(true);
                Ok(Some(BindingIrq::fdt_interrupt_with_controller(
                    controller,
                    [0, 0, 4],
                )))
            },
            |_| {
                Some(BindingIrq::fdt_interrupt_with_controller(
                    controller,
                    [0, 245, 4],
                ))
            },
            |_| {
                legacy_called.set(true);
                Some(66)
            },
            |_| {
                line_called.set(true);
                Some(77)
            },
        )
        .unwrap()
        .unwrap();

        assert!(!fdt_called.get());
        assert!(!legacy_called.get());
        assert!(!line_called.get());
        assert_eq!(irq.legacy_num(), None);
        let BindingIrq::Source(BindingIrqSource::FdtInterrupt(spec)) = irq else {
            panic!("expected native FDT interrupt binding");
        };
        assert_eq!(spec.controller, controller);
        assert_eq!(spec.cells, [0, 245, 4]);
    }

    #[test]
    fn resolve_intx_binding_without_dynamic_firmware_uses_legacy_irq_line() {
        let info = endpoint_with_intx_route();
        let controller = rdrive::DeviceId::new();
        let irq = resolve_intx_binding_with_resolvers(
            info,
            None,
            |_| Ok(Some(BindingIrq::acpi_gsi(18))),
            |_| {
                Ok(Some(BindingIrq::fdt_interrupt_with_controller(
                    controller,
                    [0, 42, 4],
                )))
            },
            |_| None,
            |_| None,
            |_| Some(77),
        )
        .unwrap()
        .unwrap();

        assert_eq!(irq.legacy_num(), Some(77));
        assert_eq!(irq.as_irq_source(), None);
    }

    #[test]
    fn resolve_intx_irq_fdt_none_does_not_fallback_to_legacy_or_interrupt_line() {
        let info = endpoint_with_intx_route();
        let acpi_called = Cell::new(false);
        let legacy_called = Cell::new(false);
        let line_called = Cell::new(false);

        let irq = resolve_intx_irq_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Fdt),
            |_| {
                acpi_called.set(true);
                Ok(Some(44))
            },
            |_| Ok(None),
            |_| None,
            |_| {
                legacy_called.set(true);
                Some(66)
            },
            |_| {
                line_called.set(true);
                Some(77)
            },
        )
        .unwrap();

        assert_eq!(irq, None);
        assert!(!acpi_called.get());
        assert!(!legacy_called.get());
        assert!(!line_called.get());
    }

    #[test]
    fn resolve_intx_irq_acpi_none_does_not_fallback_to_legacy_or_interrupt_line() {
        let info = endpoint_with_intx_route();
        let fdt_called = Cell::new(false);
        let legacy_called = Cell::new(false);
        let line_called = Cell::new(false);

        let irq = resolve_intx_irq_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Acpi),
            |_| Ok(None),
            |_| {
                fdt_called.set(true);
                Ok(Some(55))
            },
            |_| None,
            |_| {
                legacy_called.set(true);
                Some(66)
            },
            |_| {
                line_called.set(true);
                Some(77)
            },
        )
        .unwrap();

        assert_eq!(irq, None);
        assert!(!fdt_called.get());
        assert!(!legacy_called.get());
        assert!(!line_called.get());
    }

    #[test]
    fn resolve_intx_irq_dynamic_source_without_intx_route_does_not_use_interrupt_line() {
        let info = PciInfo {
            intx_route: None,
            ..endpoint_with_intx_route()
        };
        let acpi_called = Cell::new(false);
        let fdt_called = Cell::new(false);
        let legacy_called = Cell::new(false);
        let line_called = Cell::new(false);

        let irq = resolve_intx_irq_with_resolvers(
            info,
            Some(DynamicPciIrqSource::Acpi),
            |_| {
                acpi_called.set(true);
                Ok(Some(44))
            },
            |_| {
                fdt_called.set(true);
                Ok(Some(55))
            },
            |_| None,
            |_| {
                legacy_called.set(true);
                Some(66)
            },
            |_| {
                line_called.set(true);
                Some(77)
            },
        )
        .unwrap();

        assert_eq!(irq, None);
        assert!(!acpi_called.get());
        assert!(!fdt_called.get());
        assert!(!legacy_called.get());
        assert!(!line_called.get());
    }

    #[test]
    fn resolve_intx_irq_static_source_keeps_legacy_and_interrupt_line_fallback() {
        let info = endpoint_with_intx_route();
        let acpi_called = Cell::new(false);
        let fdt_called = Cell::new(false);
        let line_called = Cell::new(false);

        let irq = resolve_intx_irq_with_resolvers(
            info,
            None,
            |_| {
                acpi_called.set(true);
                Ok(Some(44))
            },
            |_| {
                fdt_called.set(true);
                Ok(Some(55))
            },
            |_| None,
            |_| None,
            |line| {
                line_called.set(true);
                assert_eq!(line, 9);
                Some(77)
            },
        )
        .unwrap();

        assert_eq!(irq, Some(77));
        assert!(!acpi_called.get());
        assert!(!fdt_called.get());
        assert!(line_called.get());
    }

    #[test]
    fn prepare_intx_passthrough_command_masks_native_intx_until_guest_route_ready() {
        let mut command = pcie::CommandRegister::INTERRUPT_DISABLE;

        command = prepare_intx_passthrough_command(command);

        assert!(command.contains(pcie::CommandRegister::IO_ENABLE));
        assert!(command.contains(pcie::CommandRegister::MEMORY_ENABLE));
        assert!(command.contains(pcie::CommandRegister::BUS_MASTER_ENABLE));
        assert!(command.contains(pcie::CommandRegister::INTERRUPT_DISABLE));

        command = prepare_intx_passthrough_command(pcie::CommandRegister::empty());

        assert!(command.contains(pcie::CommandRegister::IO_ENABLE));
        assert!(command.contains(pcie::CommandRegister::MEMORY_ENABLE));
        assert!(command.contains(pcie::CommandRegister::BUS_MASTER_ENABLE));
        assert!(command.contains(pcie::CommandRegister::INTERRUPT_DISABLE));
    }

    #[test]
    fn unmask_intx_passthrough_command_clears_native_intx_mask() {
        let mut command = pcie::CommandRegister::INTERRUPT_DISABLE
            | pcie::CommandRegister::IO_ENABLE
            | pcie::CommandRegister::MEMORY_ENABLE
            | pcie::CommandRegister::BUS_MASTER_ENABLE;

        command = unmask_intx_passthrough_command(command);

        assert!(command.contains(pcie::CommandRegister::IO_ENABLE));
        assert!(command.contains(pcie::CommandRegister::MEMORY_ENABLE));
        assert!(command.contains(pcie::CommandRegister::BUS_MASTER_ENABLE));
        assert!(!command.contains(pcie::CommandRegister::INTERRUPT_DISABLE));
    }

    fn endpoint_with_intx_route() -> PciInfo {
        PciInfo {
            address: PciAddress::new(0, 2, 7, 0),
            interrupt_pin: 1,
            interrupt_line: 9,
            dma_coherent: false,
            iommu: None,
            intx_route: Some(PciIntxRoute {
                root_device: 2,
                root_function: 0,
                root_pin: 1,
            }),
        }
    }
}
/// Registers one legacy PCI INTx IRQ for a range of logical buses.
///
/// Invalid IRQ values are ignored, and duplicate routes are not added.
pub fn register_legacy_irq_route(bus_start: u8, bus_end: u8, irq: usize) {
    register_legacy_irq_routes(bus_start, bus_end, &[irq]);
}

/// Registers legacy PCI INTx IRQs for a range of logical buses.
///
/// Up to four IRQs are retained for INTA through INTD. Invalid or empty lists
/// and duplicate routes are ignored; registration fails with a warning when
/// the fixed route table is full.
pub fn register_legacy_irq_routes(bus_start: u8, bus_end: u8, irqs: &[usize]) {
    let Some(route) = LegacyIrqRoute::from_irqs(bus_start, bus_end, irqs) else {
        return;
    };

    let mut routes = raw_lock(&LEGACY_IRQ_ROUTES);
    if routes
        .iter()
        .any(|route| route.matches_irqs(bus_start, bus_end, irqs))
    {
        return;
    }
    if routes.push(route).is_err() {
        log::warn!("too many PCIe legacy IRQ routes; dropping IRQs {irqs:?}");
    } else {
        log::info!("PCIe legacy IRQ route: logical bus {bus_start}..={bus_end} -> IRQs {irqs:?}");
    }
}

/// Registers a native interrupt binding for a range of PCI buses.
///
/// `irq` may be a resolved or deferred binding, and `raw_irq` optionally records
/// an equivalent legacy number. Duplicate routes are ignored; registration
/// logs a warning when the fixed route table is full.
pub fn register_native_legacy_irq_route(
    bus_start: u8,
    bus_end: u8,
    irq: BindingIrq,
    raw_irq: Option<usize>,
) {
    let irq = LegacyIrq::native(irq, raw_irq);
    let Some(route) =
        LegacyIrqRoute::from_legacy_irqs(bus_start, bus_end, core::slice::from_ref(&irq))
    else {
        return;
    };

    let mut routes = raw_lock(&LEGACY_IRQ_ROUTES);
    if routes
        .iter()
        .any(|route| route.matches_legacy_irqs(bus_start, bus_end, core::slice::from_ref(&irq)))
    {
        return;
    }
    if routes.push(route).is_err() {
        log::warn!("too many PCIe native legacy IRQ routes; dropping IRQ {irq:?}");
    } else {
        log::info!("PCIe native legacy IRQ route: logical bus {bus_start}..={bus_end} -> {irq:?}");
    }
}

#[cfg(virtio_dev)]
/// Takes a VirtIO PCI transport from a matched endpoint with INTx unmasked.
///
/// The endpoint's I/O, memory, and bus-mastering command bits are enabled.
///
/// # Errors
///
/// Returns [`OnProbeError::NotMatch`] for a non-VirtIO endpoint or a device type
/// other than `expected`. Returns an error for IOMMU-bound endpoints, which
/// `VirtIoHalImpl` cannot drive, or when the transport cannot be initialized.
pub fn take_virtio_transport(
    endpoint: &mut EndpointRc,
    expected: DeviceType,
) -> Result<impl Transport + 'static, OnProbeError> {
    take_virtio_transport_with_intx_policy(endpoint, expected, false)
        .map(|(transport, _)| transport)
}

#[cfg(virtio_dev)]
/// Takes a VirtIO PCI transport while keeping INTx masked.
///
/// This behaves like [`take_virtio_transport`], but keeps the endpoint's INTx
/// disabled until a later passthrough-unmask step.
///
/// # Errors
///
/// Returns [`OnProbeError::NotMatch`] for a non-VirtIO endpoint or a device type
/// other than `expected`, and an error for IOMMU-bound endpoints or transport
/// initialization failures.
pub fn take_virtio_transport_masked(
    endpoint: &mut EndpointRc,
    expected: DeviceType,
) -> Result<impl Transport + 'static, OnProbeError> {
    take_virtio_transport_with_intx_policy(endpoint, expected, true).map(|(transport, _)| transport)
}

/// Transfers the masked input function together with its INTx ownership.
#[cfg(feature = "virtio-input")]
pub(crate) fn take_virtio_input_transport(
    endpoint: &mut EndpointRc,
) -> Result<(impl Transport + 'static, VirtioPciIntxControl), OnProbeError> {
    let (transport, access) =
        take_virtio_transport_with_intx_policy(endpoint, DeviceType::Input, true)?;
    Ok((transport, VirtioPciIntxControl(access)))
}

/// Keeps PCI interrupts masked until the consumer installs its action.
#[cfg(any(
    feature = "virtio-input",
    feature = "virtio-gpu-base",
    feature = "virtio-net"
))]
pub(crate) struct VirtioPciIntxControl(EndpointConfigAccess);

#[cfg(any(
    feature = "virtio-input",
    feature = "virtio-gpu-base",
    feature = "virtio-net"
))]
impl VirtioPciIntxControl {
    pub(crate) fn enable(&mut self) {
        self.0.update_command(|mut command| {
            command.remove(CommandRegister::INTERRUPT_DISABLE);
            command
        });
    }

    pub(crate) fn disable(&mut self) {
        self.0.update_command(|mut command| {
            command.insert(CommandRegister::INTERRUPT_DISABLE);
            command
        });
    }
}

#[cfg(any(
    feature = "virtio-input",
    feature = "virtio-gpu-base",
    feature = "virtio-net"
))]
impl Drop for VirtioPciIntxControl {
    fn drop(&mut self) {
        self.disable();
    }
}

#[cfg(virtio_dev)]
fn take_virtio_transport_with_intx_policy(
    endpoint: &mut EndpointRc,
    expected: DeviceType,
    mask_intx_after_match: bool,
) -> Result<(PciTransport, EndpointConfigAccess), OnProbeError> {
    let (bdf, config_access) = take_virtio_pci_endpoint(endpoint, expected)?;
    config_access.update_command(|mut command| {
        command.insert(
            CommandRegister::IO_ENABLE
                | CommandRegister::MEMORY_ENABLE
                | CommandRegister::BUS_MASTER_ENABLE,
        );
        if mask_intx_after_match {
            command.insert(CommandRegister::INTERRUPT_DISABLE);
        }
        command
    });
    remember_taken_endpoint_config(&config_access);
    let mut root = PciRoot::new(config_access.clone_for_handoff());
    let transport = PciTransport::new::<VirtIoHalImpl, _>(&mut root, bdf).map_err(|err| {
        OnProbeError::other(format!(
            "failed to create VirtIO PCI transport at {bdf}: {err:?}"
        ))
    })?;
    Ok((transport, config_access))
}

#[cfg(virtio_dev)]
pub(crate) fn virtio_endpoint_type(endpoint: &Endpoint) -> Option<DeviceType> {
    match (endpoint.vendor_id(), endpoint.device_id()) {
        (0x1af4, 0x1000..=0x107f) => virtio_device_type(&as_device_function_info(endpoint)),
        _ => None,
    }
}

#[cfg(virtio_dev)]
pub(crate) fn take_virtio_pci_endpoint(
    endpoint: &mut EndpointRc,
    expected: DeviceType,
) -> Result<(DeviceFunction, EndpointConfigAccess), OnProbeError> {
    if virtio_endpoint_type(endpoint) != Some(expected) {
        return Err(OnProbeError::NotMatch);
    }
    let bdf = as_device_function(endpoint.address());
    if rdrive::probe::pci::bound_iommu_domain(endpoint.address()).is_some() {
        return Err(OnProbeError::other(format!(
            "VirtIO PCI endpoint {bdf} requires translated DMA, which VirtIoHalImpl does not \
             support"
        )));
    }

    let config_access = EndpointConfigAccess::new(bdf, endpoint.take());
    Ok((bdf, config_access))
}

#[cfg(virtio_dev)]
fn remember_taken_endpoint_config(access: &EndpointConfigAccess) {
    let mut configs = raw_lock(&TAKEN_ENDPOINT_CONFIGS);
    if let Some(config) = configs.iter_mut().find(|config| config.bdf == access.bdf) {
        config.access = access.clone_for_handoff();
        return;
    }

    if configs
        .push(TakenEndpointConfig {
            bdf: access.bdf,
            access: access.clone_for_handoff(),
        })
        .is_err()
    {
        log::warn!(
            "too many taken PCI endpoint configs; dropping passthrough handoff access for {}",
            access.bdf
        );
    }
}

#[cfg(virtio_dev)]
fn as_device_function(address: rdrive::probe::pci::PciAddress) -> DeviceFunction {
    DeviceFunction {
        bus: address.bus(),
        device: address.device(),
        function: address.function(),
    }
}

#[cfg(virtio_dev)]
fn as_device_function_info(endpoint: &Endpoint) -> DeviceFunctionInfo {
    let class_info = endpoint.revision_and_class();
    let header_type = HeaderType::from(((endpoint.read(0x0c) >> 16) as u8) & 0x7f);
    DeviceFunctionInfo {
        vendor_id: endpoint.vendor_id(),
        device_id: endpoint.device_id(),
        class: class_info.base_class,
        subclass: class_info.sub_class,
        prog_if: class_info.interface,
        revision: class_info.revision_id,
        header_type,
    }
}

#[cfg(virtio_dev)]
struct TakenEndpointConfig {
    bdf: DeviceFunction,
    access: EndpointConfigAccess,
}

#[cfg(virtio_dev)]
pub(crate) struct EndpointConfigAccess {
    bdf: DeviceFunction,
    endpoint: Arc<RawSpinLock<Endpoint>>,
}

#[cfg(virtio_dev)]
impl EndpointConfigAccess {
    fn new(bdf: DeviceFunction, endpoint: Endpoint) -> Self {
        Self {
            bdf,
            endpoint: Arc::new(RawSpinLock::new_initialized(endpoint)),
        }
    }

    fn assert_same_function(&self, device_function: DeviceFunction) {
        assert_eq!(device_function, self.bdf);
    }

    fn clone_for_handoff(&self) -> Self {
        // SAFETY: EndpointConfigAccess serializes all shared config-space
        // accesses through the same internal mutex.
        unsafe { self.unsafe_clone() }
    }

    fn update_command<F>(&self, f: F)
    where
        F: FnOnce(CommandRegister) -> CommandRegister,
    {
        raw_lock(&self.endpoint).update_command(f);
    }
}

#[cfg(virtio_dev)]
impl ConfigurationAccess for EndpointConfigAccess {
    fn read_word(&self, device_function: DeviceFunction, register_offset: u8) -> u32 {
        self.assert_same_function(device_function);
        raw_lock(&self.endpoint).read(register_offset.into())
    }

    fn write_word(&mut self, device_function: DeviceFunction, register_offset: u8, data: u32) {
        self.assert_same_function(device_function);
        raw_lock(&self.endpoint).write(register_offset.into(), data);
    }

    unsafe fn unsafe_clone(&self) -> Self {
        Self {
            bdf: self.bdf,
            endpoint: Arc::clone(&self.endpoint),
        }
    }
}

/// A virtio device shared-memory region (e.g. the virtio-gpu hostmem
/// BAR backing mappable blob resources), resolved from the PCI
/// `SHARED_MEMORY_CFG` vendor capability.
#[cfg(virtio_dev)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioShmRegion {
    /// Guest-physical base address (BAR value + capability offset).
    pub phys: u64,
    /// Size in bytes of the shared-memory region.
    pub length: u64,
}

/// PCI vendor-capability subtype carrying a shared memory region.
#[cfg(feature = "virtio-gpu-base")]
const VIRTIO_PCI_CAP_SHARED_MEMORY_CFG: u8 = 8;
/// Legacy PCI capability list id for vendor-specific capabilities.
#[cfg(feature = "virtio-gpu-base")]
const PCI_CAP_ID_VNDR: u8 = 0x09;
/// Config-space offset of the first PCI BAR.
#[cfg(feature = "virtio-gpu-base")]
const PCI_BAR_OFFSET: u8 = 0x10;
/// `sizeof(struct virtio_pci_cap64)`: the only capability length Linux
/// accepts for a `SHARED_MEMORY_CFG` region (`virtio_pci_find_shm_cap`).
#[cfg(feature = "virtio-gpu-base")]
const VIRTIO_PCI_CAP64_LEN: u8 = 24;

/// Takes the masked GPU function and resolves hostmem and the cursorq doorbell.
#[cfg(feature = "virtio-gpu-base")]
pub(crate) struct TakenVirtioGpu {
    pub transport: PciTransport,
    pub shm: Option<VirtioShmRegion>,
    pub cursor_notify: bool,
    pub intx: VirtioPciIntxControl,
}

#[cfg(feature = "virtio-gpu-base")]
pub(crate) fn take_virtio_gpu_transport(
    endpoint: &mut EndpointRc,
) -> Result<TakenVirtioGpu, OnProbeError> {
    const HOST_VISIBLE_SHM_ID: u8 = 1;
    let (transport, access) =
        take_virtio_transport_with_intx_policy(endpoint, DeviceType::GPU, true)?;
    let shm = parse_virtio_shm_cap(&access, access.bdf, HOST_VISIBLE_SHM_ID);
    let cursor_notify =
        cfg!(feature = "virtio-gpu-cursor") && pci_cursor_doorbell_available(&access).is_some();
    Ok(TakenVirtioGpu {
        transport,
        shm,
        cursor_notify,
        intx: VirtioPciIntxControl(access),
    })
}

// PciTransport validates and maps the regions, but notify() indexes the
// doorbell slice with unwrap(). Check queue 1 against the same capabilities
// before allowing that queue to publish work. This runs before the transport
// is shared with any IRQ endpoint or config/queue selector user.
#[cfg(feature = "virtio-gpu-base")]
fn pci_cursor_doorbell_available(access: &EndpointConfigAccess) -> Option<()> {
    use virtio_drivers::transport::pci::{VIRTIO_PCI_CAP_COMMON_CFG, VIRTIO_PCI_CAP_NOTIFY_CFG};

    const CURSOR_QUEUE: u16 = 1;
    const NUM_QUEUES: usize = 18;
    const QUEUE_SELECT: usize = 22;
    const QUEUE_NOTIFY_OFF: usize = 30;
    const COMMON_BYTES: usize = QUEUE_NOTIFY_OFF + size_of::<u16>();

    let bdf = access.bdf;
    let root = PciRoot::new(access.clone_for_handoff());
    let mut common = None;
    let mut notify = None;
    for cap in root.capabilities(bdf) {
        let len = cap.private_header as u8;
        let kind = (cap.private_header >> 8) as u8;
        if cap.id != PCI_CAP_ID_VNDR || len < 16 {
            continue;
        }
        match kind {
            VIRTIO_PCI_CAP_COMMON_CFG if common.is_none() => {
                common = Some(cap.offset);
            }
            VIRTIO_PCI_CAP_NOTIFY_CFG if len >= 20 && notify.is_none() => {
                notify = Some(cap.offset);
            }
            _ => {}
        }
    }
    let common = common?;
    let notify = notify?;
    let common_len = access.read_word(bdf, common.checked_add(12)?);
    let bar = access.read_word(bdf, common.checked_add(4)?) as u8;
    if common_len < COMMON_BYTES as u32 || bar >= 6 {
        return None;
    }
    let bar_offset = u64::from(access.read_word(bdf, common.checked_add(8)?));
    let phys =
        usize::try_from(bar_physical_address(access, bdf, bar)?.checked_add(bar_offset)?).ok()?;
    if !phys.is_multiple_of(size_of::<u16>()) {
        return None;
    }
    let mmio = axklib::mmio::ioremap_raw(phys.into(), COMMON_BYTES).ok()?;
    if u16::from_le(mmio.read::<u16>(NUM_QUEUES)) <= CURSOR_QUEUE {
        return None;
    }
    let previous = mmio.read::<u16>(QUEUE_SELECT);
    mmio.write(QUEUE_SELECT, CURSOR_QUEUE.to_le());
    let queue_off = u64::from(u16::from_le(mmio.read::<u16>(QUEUE_NOTIFY_OFF)));
    mmio.write(QUEUE_SELECT, previous);
    let multiplier = u64::from(access.read_word(bdf, notify.checked_add(16)?));
    let notify_len = u64::from(access.read_word(bdf, notify.checked_add(12)?));
    let end = queue_off
        .checked_mul(multiplier)?
        .checked_add(size_of::<u16>() as u64)?;
    (end <= notify_len).then_some(())
}

/// Walks the PCI capability list looking for a virtio vendor capability
/// of subtype `SHARED_MEMORY_CFG` with the given shm id, and resolves it
/// to a guest-physical address range.
#[cfg(feature = "virtio-gpu-base")]
fn parse_virtio_shm_cap(
    access: &EndpointConfigAccess,
    bdf: DeviceFunction,
    want_shm_id: u8,
) -> Option<VirtioShmRegion> {
    // Capability pointer lives at config offset 0x34, lower two bits
    // reserved-zero.
    let mut next = Some((access.read_word(bdf, 0x34) as u8) & 0xfc);
    while let Some(off) = next {
        let header = access.read_word(bdf, off);
        let cap_id = header as u8;
        let next_off = (header >> 8) as u8;
        let cap_len = (header >> 16) as u8;
        let cfg_type = (header >> 24) as u8;

        if cap_id == PCI_CAP_ID_VNDR && cfg_type == VIRTIO_PCI_CAP_SHARED_MEMORY_CFG {
            // Linux `virtio_pci_find_shm_cap` accepts the cap64 form only:
            // a capability whose length is not exactly
            // `sizeof(struct virtio_pci_cap64)` is malformed and skipped, so
            // words beyond the capability never leak into the window (a
            // 16-byte cap has no hi words; 17..23 would read config space
            // past the capability).
            if cap_len == VIRTIO_PCI_CAP64_LEN {
                // virtio_pci_cap: bar@4, id@5, offset@8, length@12; the
                // cap64 extension appends offset_hi@16, length_hi@20.
                let bar_and_id = access.read_word(bdf, off + 4);
                let bar_index = bar_and_id as u8;
                let shm_id = (bar_and_id >> 8) as u8;
                let offset = access.read_word(bdf, off + 8) as u64
                    | ((access.read_word(bdf, off + 16) as u64) << 32);
                let length = access.read_word(bdf, off + 12) as u64
                    | ((access.read_word(bdf, off + 20) as u64) << 32);
                if shm_id == want_shm_id
                    && bar_index < 6
                    && length > 0
                    && let Some(base) = bar_physical_address(access, bdf, bar_index)
                    // A window ending past the physical address space would
                    // defeat every downstream bound check; a wrapping base
                    // means the BAR or offset is garbage, so no hostmem.
                    && let Some(phys) = base.checked_add(offset)
                {
                    return Some(VirtioShmRegion { phys, length });
                }
            } else {
                log::warn!(
                    "pci: skipping malformed SHARED_MEMORY_CFG capability at offset {off:#x} \
                     (cap_len {cap_len})"
                );
            }
        }

        next = match next_off {
            0 => None,
            value if value >= 0x40 && value < off => Some(value),
            _ => {
                log::warn!("pci: malformed capability list at offset {off:#x}");
                None
            }
        };
    }
    None
}

/// Reads the assigned base address of a memory BAR from config space,
/// reconstructing 64-bit bars from their two registers.
#[cfg(feature = "virtio-gpu-base")]
fn bar_physical_address(
    access: &EndpointConfigAccess,
    bdf: DeviceFunction,
    bar_index: u8,
) -> Option<u64> {
    let low = access.read_word(bdf, PCI_BAR_OFFSET + 4 * bar_index);
    if low & 0x1 == 1 {
        return None; // I/O port BAR, not usable as a shared memory region.
    }
    if low & 0x6 == 0x4 {
        // 64-bit memory BAR: the upper half lives in the next register.
        let high = access.read_word(bdf, PCI_BAR_OFFSET + 4 * bar_index + 4);
        return Some((((high as u64) << 32) | (low & 0xFFFF_FFF0) as u64) & !0xF);
    }
    Some((low & 0xFFFF_FFF0) as u64)
}
