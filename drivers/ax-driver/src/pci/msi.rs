extern crate alloc;

use alloc::{format, vec::Vec};

use fdt_edit::{Fdt, Phandle};
use log::warn;
use pcie::{Endpoint, MsixError, MsixTableRegion};
use rdif_msi::{Msi, MsiAllocation, MsiDeviceId, MsiMessage, MsiRequest};
use rdrive::{
    DeviceId,
    probe::{
        OnProbeError,
        pci::{PciAddress, PciInfo},
    },
};

use crate::{BindingInfo, BindingIrq, BindingIrqBinding};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Resolved MSI provider and device identifier for a PCI endpoint.
pub struct PciMsiTarget {
    /// Device ID of the registered `rdif_msi::Msi` provider.
    pub provider: DeviceId,
    /// Provider-specific MSI device identifier, such as the PCI requester ID.
    pub device: MsiDeviceId,
}

/// Owned allocation of PCI MSI-X vectors backed by an MSI provider.
///
/// The lease programs the endpoint's MSI-X table with masked entries during
/// allocation. Vectors are enabled explicitly through [`Self::enable`] or
/// [`Self::enable_source`]. Drop masks each entry and releases the allocation
/// only after all earlier deliveries have drained.
pub struct PciIrqLease {
    provider: DeviceId,
    allocation: Option<MsiAllocation>,
    table: MsixTableRegion,
    _table_mmio: mmio_api::Mmio,
    #[cfg(feature = "arm-smmu-v3")]
    msi_mappings: Vec<super::iommu_dma::MsiMapping>,
}

/// Compatibility name for a PCI MSI-X vector allocation lease.
pub type PciMsixAllocation = PciIrqLease;

impl PciIrqLease {
    /// Allocates and programs `vector_count` MSI-X vectors for a PCI endpoint.
    ///
    /// The provider and device ID come from the endpoint's firmware MSI
    /// routing. The MSI-X function is masked while table entries are programmed
    /// and disabled in the provider; the function-wide mask is then cleared
    /// while every individual vector remains masked. Any setup failure rolls
    /// back the allocation and masks the function.
    ///
    /// # Errors
    ///
    /// Returns [`OnProbeError`] if the endpoint has no usable MSI routing, the
    /// MSI-X table cannot be read or mapped, `vector_count` is zero or exceeds
    /// the table size, the provider is unavailable or busy, or programming a
    /// vector fails.
    pub fn allocate(
        endpoint: &mut Endpoint,
        info: PciInfo,
        vector_count: u16,
    ) -> Result<Self, OnProbeError> {
        Self::allocate_with_bar(endpoint, info, vector_count, Endpoint::bar_mmio)
    }

    /// A driver with live MMIO mappings must use the BARs it sized before
    /// enabling memory decoding. Re-probing BARs here could move its registers.
    pub(crate) fn allocate_with_bar(
        endpoint: &mut Endpoint,
        info: PciInfo,
        vector_count: u16,
        resolve: impl FnOnce(&Endpoint, u8) -> Option<core::ops::Range<usize>>,
    ) -> Result<Self, OnProbeError> {
        let target = msi_target_for_endpoint(info)?;
        let capability = endpoint
            .msix_capability()
            .ok_or_else(|| msix_probe_error(MsixError::MissingCapability))?;
        let table_info = pcie::MsixTableInfo::from_capability(&capability);
        let bar = (table_info.bar < 6)
            .then(|| resolve(endpoint, table_info.bar))
            .flatten()
            .ok_or_else(|| msix_probe_error(MsixError::InvalidTableBar))?;
        let table_range = table_info.table_range(bar).map_err(msix_probe_error)?;

        if vector_count == 0 || vector_count > table_info.entries {
            return Err(OnProbeError::other(format!(
                "PCI endpoint {} requested {vector_count} MSI-X vectors, table has {}",
                info.address, table_info.entries
            )));
        }

        let provider = rdrive::get::<Msi>(target.provider)
            .map_err(|err| msi_provider_lookup_error(info.address, target.provider, err))?;
        let mut provider = provider
            .lock()
            .map_err(|_| OnProbeError::other("failed to lock MSI provider"))?;
        // A provider may publish new dispatch routes during allocation.
        // No event may reach them until table programming and handler setup.
        let previous_mask = endpoint.msix_function_mask().map_err(msix_probe_error)?;
        endpoint
            .set_msix_function_mask(true)
            .map_err(msix_probe_error)?;
        let mut allocation = match provider.allocate(MsiRequest::new(target.device, vector_count)) {
            Ok(allocation) => Some(allocation),
            Err(err) => {
                endpoint
                    .set_msix_function_mask(previous_mask)
                    .map_err(msix_probe_error)?;
                return Err(OnProbeError::other(format!(
                    "failed to allocate {vector_count} MSI-X vectors for {}: {err:?}",
                    info.address
                )));
            }
        };

        #[cfg(feature = "arm-smmu-v3")]
        let mut msi_mappings = Vec::new();
        let setup = (|| {
            let table_mmio = axklib::mmio::ioremap(table_range.start.into(), table_range.len())
                .map_err(|err| OnProbeError::other(format!("failed to map MSI-X table: {err}")))?;
            let table =
                unsafe { MsixTableRegion::new(table_mmio.as_nonnull_ptr(), table_info.entries) };

            {
                let allocation_ref = allocation
                    .as_ref()
                    .ok_or_else(|| OnProbeError::other("MSI-X allocation was already consumed"))?;
                for vector in allocation_ref.vectors() {
                    let message = provider.compose_message(vector).map_err(|err| {
                        OnProbeError::other(format!(
                            "failed to compose MSI-X message for {} vector {:?}: {err:?}",
                            info.address, vector.index
                        ))
                    })?;
                    #[cfg(feature = "arm-smmu-v3")]
                    let message = if info.iommu.is_some() {
                        let mapping = super::iommu_backend(info)?
                            .map_mmio_page(message.address)
                            .map_err(|err| {
                                OnProbeError::other(format!(
                                    "failed to map MSI-X doorbell for {}: {err}",
                                    info.address
                                ))
                            })?;
                        let mapped_message =
                            MsiMessage::new(mapping.dma_address(message.address), message.data);
                        msi_mappings.push(mapping);
                        mapped_message
                    } else {
                        message
                    };
                    table
                        .program_masked(vector.index.0, message)
                        .map_err(msix_probe_error)?;
                    provider.set_vector_enabled(vector, false).map_err(|err| {
                        OnProbeError::other(format!("failed to disable MSI vector: {err:?}"))
                    })?;
                }
            }
            endpoint.set_msix_enabled(true).map_err(msix_probe_error)?;
            // Every table entry is still masked. Clear the function-wide mask
            // now so the IRQ runtime can enable individual sources only after
            // their hard handlers have been registered.
            endpoint
                .set_msix_function_mask(false)
                .map_err(msix_probe_error)?;

            Ok(Self {
                provider: target.provider,
                allocation: allocation.take(),
                table,
                _table_mmio: table_mmio,
                #[cfg(feature = "arm-smmu-v3")]
                msi_mappings: core::mem::take(&mut msi_mappings),
            })
        })();

        if setup.is_err() {
            let masked = endpoint.set_msix_function_mask(true).is_ok();
            let disabled = endpoint.set_msix_enabled(false).is_ok();
            if !masked && !disabled {
                warn!("cannot stop MSI-X writes after setup failure, retaining routes");
            } else if let Some(allocation) = allocation.take()
                && let Err(err) = provider.free(allocation)
            {
                warn!(
                    "failed to roll back MSI-X allocation for {}: {err:?}",
                    info.address
                );
            }
            #[cfg(feature = "arm-smmu-v3")]
            {
                // A posted MSI may still be in flight after the function is
                // masked. The domain outlives the endpoint, so retain its
                // doorbell translations for the domain lifetime.
                core::mem::forget(msi_mappings);
            }
        }
        setup
    }

    /// Returns the interrupt bindings for all allocated vectors.
    ///
    /// Each binding maps the vector-table index as its source ID to the
    /// vector's resolved [`rdif_msi::IrqId`].
    pub fn binding_info(&self) -> BindingInfo {
        binding_info_from_msi_vectors(self.vectors())
    }

    /// Returns all allocated vector bindings in vector order.
    pub fn irq_bindings(&self) -> Vec<BindingIrqBinding> {
        self.binding_info().irq_sources().to_vec()
    }

    /// Returns the MSI-X table indices of all allocated vectors.
    pub fn vector_indices(&self) -> Vec<u16> {
        self.vectors().iter().map(|vector| vector.index.0).collect()
    }

    /// Programs, enables, and unmasks every allocated vector.
    ///
    /// Failures for individual vectors are logged and remaining vectors are
    /// still processed. A vector whose unmask fails is disabled again.
    pub fn enable(&self) {
        if let Some(allocation) = &self.allocation
            && let Ok(provider) = rdrive::get::<Msi>(self.provider)
            && let Ok(mut provider) = provider.lock()
        {
            for (position, vector) in allocation.vectors().iter().enumerate() {
                let Ok(message) = provider.compose_message(vector) else {
                    warn!(
                        "failed to compose MSI-X message while enabling vector {:?}",
                        vector.index
                    );
                    continue;
                };
                let Ok(message) = self.translate_message(position, message) else {
                    warn!(
                        "failed to translate MSI-X message for vector {:?}",
                        vector.index
                    );
                    continue;
                };
                if let Err(err) = self.table.program_masked(vector.index.0, message) {
                    warn!(
                        "failed to program MSI-X table entry {:?}: {err}",
                        vector.index
                    );
                    continue;
                }
                if let Err(err) = provider.set_vector_enabled(vector, true) {
                    warn!("failed to enable MSI vector {:?}: {err:?}", vector.index);
                    continue;
                }
                if let Err(err) = self.table.unmask(vector.index.0) {
                    let _ = provider.set_vector_enabled(vector, false);
                    warn!(
                        "failed to unmask MSI-X table entry {:?}: {err}",
                        vector.index
                    );
                }
            }
        }
    }

    /// Programs, enables, and unmasks one allocated vector.
    ///
    /// `source_id` is the MSI-X table index of the vector, matching the source
    /// IDs in [`Self::binding_info`]. Unknown or invalid source IDs and provider
    /// or table failures are logged and ignored.
    pub fn enable_source(&self, source_id: usize) {
        self.try_enable_source(source_id);
    }

    pub(crate) fn try_enable_source(&self, source_id: usize) -> bool {
        let Ok(source_id) = u16::try_from(source_id) else {
            warn!("MSI-X source id {source_id} is outside the vector index range");
            return false;
        };
        let Some((position, vector)) = self
            .vectors()
            .iter()
            .enumerate()
            .find(|(_, vector)| vector.index.0 == source_id)
        else {
            warn!("MSI-X source id {source_id} is not owned by this allocation");
            return false;
        };
        let Ok(provider) = rdrive::get::<Msi>(self.provider) else {
            warn!("failed to find MSI provider while enabling vector {source_id}");
            return false;
        };
        let Ok(mut provider) = provider.lock() else {
            warn!("failed to lock MSI provider while enabling vector {source_id}");
            return false;
        };
        let Ok(message) = provider.compose_message(vector) else {
            warn!("failed to compose MSI-X message while enabling vector {source_id}");
            return false;
        };
        let Ok(message) = self.translate_message(position, message) else {
            warn!("failed to translate MSI-X message while enabling vector {source_id}");
            return false;
        };
        if let Err(err) = self.table.program_masked(vector.index.0, message) {
            warn!(
                "failed to program MSI-X table entry {:?}: {err}",
                vector.index
            );
            return false;
        }
        if let Err(err) = provider.set_vector_enabled(vector, true) {
            warn!("failed to enable MSI vector {:?}: {err:?}", vector.index);
            return false;
        }
        if let Err(err) = self.table.unmask(vector.index.0) {
            let _ = provider.set_vector_enabled(vector, false);
            warn!(
                "failed to unmask MSI-X table entry {:?}: {err}",
                vector.index
            );
            return false;
        }
        true
    }

    /// Masks every allocated MSI-X table entry and disables its provider vector.
    ///
    /// This is best-effort: failures do not prevent attempts to disable the
    /// remaining vectors, and the result is ignored.
    pub fn disable(&self) {
        let _ = self.disable_checked();
    }

    pub(crate) fn disable_checked(&self) -> bool {
        let mut disabled = true;
        if let Some(allocation) = &self.allocation {
            for vector in allocation.vectors() {
                // The mask write is posted. Read back this entry on the same
                // function before inspecting any receiving interrupt controller.
                match self.table.entry(vector.index.0) {
                    Ok(entry) => {
                        entry.mask();
                        if !entry.is_masked() {
                            warn!("MSI-X table entry {:?} stayed unmasked", vector.index);
                            disabled = false;
                        }
                    }
                    Err(err) => {
                        warn!("failed to mask MSI-X table entry {:?}: {err}", vector.index);
                        disabled = false;
                    }
                }
            }
            if let Ok(provider) = rdrive::get::<Msi>(self.provider)
                && let Ok(mut provider) = provider.lock()
            {
                for vector in allocation.vectors() {
                    if let Err(err) = provider.set_vector_enabled(vector, false) {
                        warn!("failed to disable MSI vector {:?}: {err:?}", vector.index);
                        disabled = false;
                    }
                }
            } else {
                disabled = false;
            }
        }
        disabled
    }

    // Do not spin under a provider/device lock. An interrupt already in
    // progress may need that lock to complete. On timeout the provider
    // retains the closed routes and their vector numbers cannot be reused.
    fn release_masked(&self, allocation: MsiAllocation) -> bool {
        const MAX_DRAIN_POLLS: usize = 65_536;
        let Ok(provider) = rdrive::get::<Msi>(self.provider) else {
            return false;
        };
        for _ in 0..MAX_DRAIN_POLLS {
            let Ok(mut guard) = provider.lock() else {
                return false;
            };
            match guard.quiesce(&allocation) {
                Ok(true) => {
                    drop(guard);
                    return Self::release_closed(&provider, allocation);
                }
                Ok(false) => drop(guard),
                Err(error) => {
                    warn!("failed to close MSI-X routes: {error:?}");
                    return false;
                }
            }
            core::hint::spin_loop();
        }
        false
    }

    fn release_closed(provider: &rdrive::Device<Msi>, allocation: MsiAllocation) -> bool {
        let Ok(mut guard) = provider.lock() else {
            return false;
        };
        for vector in allocation.vectors() {
            let fence = match guard.receiver_fence(vector) {
                Ok(None) => continue,
                Ok(Some(fence)) => fence,
                Err(error) => {
                    warn!("cannot check MSI-X receiver for {vector:?}: {error:?}");
                    return false;
                }
            };
            drop(guard);
            if let Err(error) = fence.drain() {
                warn!("MSI-X receiver drain failed for {vector:?}: {error:?}");
                return false;
            }
            let Ok(next) = provider.lock() else {
                return false;
            };
            guard = next;
        }
        guard.free(allocation).is_ok()
    }

    fn vectors(&self) -> &[rdif_msi::MsiVector] {
        self.allocation
            .as_ref()
            .map(MsiAllocation::vectors)
            .unwrap_or(&[])
    }

    fn translate_message(
        &self,
        position: usize,
        message: MsiMessage,
    ) -> Result<MsiMessage, OnProbeError> {
        #[cfg(feature = "arm-smmu-v3")]
        if !self.msi_mappings.is_empty() {
            let mapping = self.msi_mappings.get(position).ok_or_else(|| {
                OnProbeError::other("MSI-X doorbell mapping is missing for a vector")
            })?;
            return Ok(MsiMessage::new(
                mapping.dma_address(message.address),
                message.data,
            ));
        }
        #[cfg(not(feature = "arm-smmu-v3"))]
        let _ = position;
        Ok(message)
    }
}

impl crate::IrqBindingLease for PciIrqLease {
    fn binding_info(&self) -> BindingInfo {
        PciIrqLease::binding_info(self)
    }

    fn enable_binding_irq(&self) {
        self.enable();
    }

    fn enable_binding_source(&self, source_id: usize) {
        self.enable_source(source_id);
    }

    fn disable_binding_irq(&self) {
        self.disable();
    }
}

impl Drop for PciIrqLease {
    fn drop(&mut self) {
        let stopped = self.disable_checked();
        let Some(allocation) = self.allocation.take() else {
            return;
        };
        if !stopped || !self.release_masked(allocation) {
            warn!("MSI-X teardown incomplete, retaining affected vectors");
        }
        #[cfg(feature = "arm-smmu-v3")]
        {
            // MSI writes can remain posted after masking and freeing the
            // vector. Keep the doorbell IOVAs mapped until domain teardown.
            core::mem::forget(core::mem::take(&mut self.msi_mappings));
        }
    }
}

fn binding_info_from_msi_vectors(vectors: &[rdif_msi::MsiVector]) -> BindingInfo {
    let irqs = vectors
        .iter()
        .map(|vector| (usize::from(vector.index.0), BindingIrq::id(vector.irq)));
    BindingInfo::with_irq_sources(irqs)
}

/// Resolves the MSI provider and device ID for a PCI endpoint.
///
/// ACPI routing is preferred when available, otherwise FDT `msi-map` or
/// `msi-parent` routing is used.
///
/// # Errors
///
/// Returns [`OnProbeError::Unsupported`] when no MSI routing is available or
/// supported by the platform. Returns an error if the firmware mapping is
/// malformed or names an unregistered MSI provider.
pub fn msi_target_for_endpoint(info: PciInfo) -> Result<PciMsiTarget, OnProbeError> {
    match dynamic_msi_source() {
        Some(DynamicMsiSource::Fdt) => fdt_msi_target_for_endpoint(info),
        Some(DynamicMsiSource::Acpi) => acpi_msi_target_for_endpoint(info),
        None => Err(OnProbeError::Unsupported(
            "PCI MSI routing requires FDT msi-parent/msi-map or ACPI IORT",
        )),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DynamicMsiSource {
    Acpi,
    Fdt,
}

fn dynamic_msi_source() -> Option<DynamicMsiSource> {
    if rdrive::probe::acpi::with_acpi(|_| ()).is_some() {
        Some(DynamicMsiSource::Acpi)
    } else if rdrive::with_fdt(|_| ()).is_some() {
        Some(DynamicMsiSource::Fdt)
    } else {
        None
    }
}

#[cfg(target_arch = "x86_64")]
fn acpi_msi_target_for_endpoint(info: PciInfo) -> Result<PciMsiTarget, OnProbeError> {
    let provider = rdrive::get_one::<Msi>()
        .ok_or_else(|| OnProbeError::other("x86 local APIC MSI provider is not registered"))?;
    Ok(PciMsiTarget {
        provider: provider.descriptor().device_id(),
        device: MsiDeviceId(pci_requester_id(info.address)),
    })
}

#[cfg(not(target_arch = "x86_64"))]
fn acpi_msi_target_for_endpoint(_info: PciInfo) -> Result<PciMsiTarget, OnProbeError> {
    Err(OnProbeError::Unsupported(
        "ACPI IORT PCI MSI routing is not implemented",
    ))
}

fn fdt_msi_target_for_endpoint(info: PciInfo) -> Result<PciMsiTarget, OnProbeError> {
    let Some(result) = rdrive::with_fdt(|fdt| resolve_fdt_msi_target(fdt, info)) else {
        return Err(OnProbeError::Unsupported("live FDT not found"));
    };
    result
}

fn resolve_fdt_msi_target(fdt: &Fdt, info: PciInfo) -> Result<PciMsiTarget, OnProbeError> {
    let host = super::fdt::pci_host_for_endpoint(fdt, info)?;
    let rid = pci_requester_id(info.address);

    let host_node = fdt
        .node(host.id())
        .ok_or_else(|| OnProbeError::other("PCI host node disappeared while resolving MSI"))?;

    if let Some(target) = resolve_msi_map(host_node, rid)? {
        return Ok(target);
    }
    if let Some(target) = resolve_msi_parent(host_node, rid)? {
        return Ok(target);
    }

    Err(OnProbeError::Unsupported("PCI host has no FDT MSI routing"))
}

fn resolve_msi_parent(
    host: &fdt_edit::Node,
    rid: u32,
) -> Result<Option<PciMsiTarget>, OnProbeError> {
    let Some(prop) = host.get_property("msi-parent") else {
        return Ok(None);
    };
    let phandle = prop
        .get_u32_iter()
        .next()
        .map(Phandle::from)
        .ok_or_else(|| OnProbeError::other("PCI host msi-parent is empty"))?;
    Ok(Some(PciMsiTarget {
        provider: provider_for_phandle(phandle)?,
        device: MsiDeviceId(rid),
    }))
}

fn resolve_msi_map(host: &fdt_edit::Node, rid: u32) -> Result<Option<PciMsiTarget>, OnProbeError> {
    let Some(prop) = host.get_property("msi-map") else {
        return Ok(None);
    };
    let mask = host
        .get_property("msi-map-mask")
        .and_then(|prop| prop.get_u32())
        .unwrap_or(u32::MAX);
    let masked_rid = rid & mask;
    let cells: Vec<u32> = prop.get_u32_iter().collect();
    let mut offset = 0;
    while offset + 3 <= cells.len() {
        let rid_base = cells[offset] & mask;
        let phandle = Phandle::from(cells[offset + 1]);
        let msi_cells = msi_cells_for_phandle(phandle).unwrap_or(1);
        let tuple_len = 3 + msi_cells;
        if offset + tuple_len > cells.len() {
            return Err(OnProbeError::other("truncated PCI msi-map entry"));
        }
        let msi_base = cells[offset + 2];
        let length = cells[offset + 2 + msi_cells];
        let rid_end = rid_base
            .checked_add(length)
            .ok_or_else(|| OnProbeError::other("PCI msi-map rid range overflows u32"))?;
        if masked_rid >= rid_base && masked_rid < rid_end {
            let device = msi_base
                .checked_add(masked_rid - rid_base)
                .ok_or_else(|| OnProbeError::other("PCI msi-map device id overflows u32"))?;
            return Ok(Some(PciMsiTarget {
                provider: provider_for_phandle(phandle)?,
                device: MsiDeviceId(device),
            }));
        }
        offset += tuple_len;
    }
    Ok(None)
}

fn msi_cells_for_phandle(phandle: Phandle) -> Option<usize> {
    rdrive::with_fdt(|fdt| {
        fdt.get_by_phandle(phandle)
            .and_then(|node| node.as_node().get_property("#msi-cells"))
            .and_then(|prop| prop.get_u32())
            .map(|cells| cells as usize)
    })
    .flatten()
}

fn provider_for_phandle(phandle: Phandle) -> Result<DeviceId, OnProbeError> {
    rdrive::fdt_phandle_to_device_id(phandle).ok_or(OnProbeError::Unsupported(
        "PCI MSI provider phandle is not registered",
    ))
}

fn msi_provider_lookup_error(
    address: PciAddress,
    provider: DeviceId,
    err: rdrive::GetDeviceError,
) -> OnProbeError {
    match err {
        rdrive::GetDeviceError::NotFound => {
            OnProbeError::Unsupported("PCI MSI provider is not registered")
        }
        rdrive::GetDeviceError::TypeNotMatch | rdrive::GetDeviceError::DeviceReleased => {
            OnProbeError::Unsupported("PCI MSI provider interface is unavailable")
        }
        rdrive::GetDeviceError::UsedByOthers(_) | rdrive::GetDeviceError::UsedByUnknown => {
            OnProbeError::other(format!(
                "PCI endpoint {address} MSI provider {provider:?} is busy: {err}"
            ))
        }
    }
}

fn pci_requester_id(address: PciAddress) -> u32 {
    (u32::from(address.bus()) << 8)
        | (u32::from(address.device()) << 3)
        | u32::from(address.function())
}

fn msix_probe_error(err: MsixError) -> OnProbeError {
    OnProbeError::other(format!("{err}"))
}

#[cfg(test)]
mod tests {
    use irq_framework::{HwIrq, IrqDomainId, IrqId};
    use rdif_msi::{MsiEventId, MsiVector, MsiVectorIndex};

    use super::*;

    #[test]
    fn requester_id_uses_bus_device_function() {
        let address = PciAddress::new(0, 3, 4, 2);
        assert_eq!(pci_requester_id(address), 0x322);
    }

    #[test]
    fn msi_map_matches_masked_requester_id() {
        let mut host = fdt_edit::Node::new("pcie@0");
        host.set_property(prop_u32s("msi-map-mask", &[0xff]));
        host.set_property(prop_u32s("msi-map", &[0x40, 1, 0x1000, 0x40]));

        // Provider phandle lookup is intentionally outside this pure parser
        // test; the tuple walk should reject non-matching masked RIDs first.
        assert!(resolve_msi_map(&host, 0x20).unwrap().is_none());
    }

    #[test]
    fn missing_msi_provider_is_unsupported_for_legacy_fallback() {
        let err = msi_provider_lookup_error(
            PciAddress::new(0, 0, 1, 0),
            DeviceId::from(7),
            rdrive::GetDeviceError::NotFound,
        );

        assert!(matches!(
            err,
            OnProbeError::Unsupported("PCI MSI provider is not registered")
        ));
    }

    #[test]
    fn non_msi_controller_interface_is_unsupported_for_legacy_fallback() {
        let err = msi_provider_lookup_error(
            PciAddress::new(0, 0, 1, 0),
            DeviceId::from(7),
            rdrive::GetDeviceError::TypeNotMatch,
        );

        assert!(matches!(
            err,
            OnProbeError::Unsupported("PCI MSI provider interface is unavailable")
        ));
    }

    #[test]
    fn binding_info_uses_leaf_irq_not_parent_lpi() {
        let parent_irq = IrqId::new(IrqDomainId(7), HwIrq(8192));
        let leaf_irq = IrqId::new(IrqDomainId(8), HwIrq(0));
        let info = binding_info_from_msi_vectors(&[MsiVector::with_parent(
            MsiVectorIndex(0),
            MsiEventId(32),
            leaf_irq,
            parent_irq,
        )]);

        assert_eq!(
            info.irq_sources(),
            &[BindingIrqBinding {
                source_id: 0,
                irq: BindingIrq::id(leaf_irq),
            }]
        );
    }

    fn prop_u32s(name: &str, values: &[u32]) -> fdt_edit::Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(&value.to_be_bytes());
        }
        fdt_edit::Property::new(name, data)
    }
}
