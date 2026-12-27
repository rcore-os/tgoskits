use alloc::{collections::BTreeMap, vec::Vec};

use irq_framework::{HwIrq, IrqAffinity, IrqError, IrqId};
use rdif_msi::{
    Interface, Msi, MsiAllocation, MsiEventId, MsiMessage, MsiProviderId, MsiRequest, MsiVector,
    MsiVectorIndex,
};
use rdrive::DeviceId;
use x86_apic_driver::msi::compose_msi_message;

use super::IOAPIC_CPU_IF;
use crate::irq::route::{DynamicRoutes, RouteOwner};

pub(super) static MSI_ROUTES: ax_lazyinit::OnceLock<DynamicRoutes> = ax_lazyinit::OnceLock::new();

// Keep MSI vectors separate from QEMU's legacy I/O APIC range and from the
// runtime-reserved local APIC vectors at the top of the vector table.
const MSI_VECTOR_START: u8 = 0x80;
const MSI_VECTOR_END: u8 = 0xf2;

#[derive(Clone, Copy)]
struct MsiRoute {
    leaf_irq: IrqId,
    destination: u8,
    // The PCI lease owns the actual MSI-X table. Once armed, changing only
    // the message composer would leave hardware on the old destination.
    armed: bool,
}

pub(super) struct X86MsiProvider {
    owner: DeviceId,
    parent_domain: irq_framework::IrqDomainId,
    msix_domain: irq_framework::IrqDomainId,
    next_leaf: u32,
    routes: BTreeMap<u8, MsiRoute>,
}

impl X86MsiProvider {
    pub(super) fn new(owner: DeviceId) -> Result<Self, IrqError> {
        let parent_domain =
            crate::irq::register_root(owner, crate::irq::IrqDomainKind::X86Msi, None)?;
        let msix_domain = crate::irq::register_child(
            owner,
            parent_domain,
            crate::irq::IrqDomainKind::PciMsix,
            None,
        )?;
        let routes = DynamicRoutes::for_provider(parent_domain, msix_domain)?;
        MSI_ROUTES.call_once(|| routes);
        Ok(Self {
            owner,
            parent_domain,
            msix_domain,
            next_leaf: 0,
            routes: BTreeMap::new(),
        })
    }

    pub(super) fn provider_id(&self) -> MsiProviderId {
        MsiProviderId(u64::from(self.owner))
    }

    fn destination(affinity: IrqAffinity) -> Result<u8, IrqError> {
        let cpu_id = match affinity {
            IrqAffinity::Any => 0,
            IrqAffinity::Fixed(cpu_id) => cpu_id.0,
        };
        super::physical_destination(crate::irq::CpuId(cpu_id))
    }

    fn reserve_vector(&self) -> Result<(u8, IrqId), IrqError> {
        for vector in available_vectors(&self.routes) {
            let parent_irq = IrqId::new(self.parent_domain, HwIrq(u32::from(vector)));
            match IOAPIC_CPU_IF.remember_vector_route(usize::from(vector), parent_irq) {
                Ok(true) => return Ok((vector, parent_irq)),
                Ok(false) | Err(IrqError::Busy) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(IrqError::NoMemory)
    }

    fn route_for(&self, vector: &MsiVector) -> Result<(u8, MsiRoute), IrqError> {
        if vector.parent_irq.domain != self.parent_domain {
            return Err(IrqError::InvalidIrq);
        }
        let raw = u8::try_from(vector.parent_irq.hwirq.0).map_err(|_| IrqError::InvalidIrq)?;
        let route = *self.routes.get(&raw).ok_or(IrqError::InvalidIrq)?;
        if route.leaf_irq != vector.irq {
            return Err(IrqError::InvalidIrq);
        }
        Ok((raw, route))
    }

    fn set_parent_affinity(
        &mut self,
        parent_irq: IrqId,
        affinity: crate::irq::IrqAffinity,
    ) -> Result<(), IrqError> {
        if parent_irq.domain != self.parent_domain {
            return Err(IrqError::InvalidIrq);
        }
        let vector = u8::try_from(parent_irq.hwirq.0).map_err(|_| IrqError::InvalidIrq)?;
        let destination = Self::destination(affinity)?;
        let route = self.routes.get_mut(&vector).ok_or(IrqError::InvalidIrq)?;
        if route.armed && route.destination != destination {
            return Err(IrqError::Busy);
        }
        route.destination = destination;
        Ok(())
    }

    fn release_vector(&mut self, vector: &MsiVector) -> Result<(), IrqError> {
        let (raw, _) = self.route_for(vector)?;
        if !self.quiesce_vector(vector)? {
            return Err(IrqError::Busy);
        }
        self.unbind_irq_route(vector.parent_irq, vector.irq)?;
        IOAPIC_CPU_IF.forget_vector_route(usize::from(raw), vector.parent_irq)?;
        self.routes.remove(&raw);
        Ok(())
    }
}

fn available_vectors(routes: &BTreeMap<u8, MsiRoute>) -> impl Iterator<Item = u8> + '_ {
    (MSI_VECTOR_START..=MSI_VECTOR_END).filter(|vector| !routes.contains_key(vector))
}

impl rdif_msi::DriverGeneric for X86MsiProvider {
    fn name(&self) -> &str {
        "x86-lapic-msi"
    }

    fn raw_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    fn raw_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        Some(self)
    }
}

impl RouteOwner for X86MsiProvider {
    fn validate_route(&self, physical: IrqId, logical: IrqId) -> Result<(), IrqError> {
        let vector = u8::try_from(physical.hwirq.0).map_err(|_| IrqError::InvalidIrq)?;
        if physical.domain != self.parent_domain
            || logical.domain != self.msix_domain
            || !(MSI_VECTOR_START..=MSI_VECTOR_END).contains(&vector)
            || IOAPIC_CPU_IF.irq_for_vector(usize::from(vector)) != Some(physical)
            || !self.routes.contains_key(&vector)
            || !self.routes.values().any(|entry| entry.leaf_irq == logical)
        {
            return Err(IrqError::InvalidIrq);
        }
        Ok(())
    }
}

impl Interface for X86MsiProvider {
    fn quiesce_vector(&mut self, vector: &MsiVector) -> Result<bool, IrqError> {
        let (raw, route) = self.route_for(vector)?;
        if route.armed {
            return Err(IrqError::Busy);
        }
        let physical = IOAPIC_CPU_IF.close_vector_route(usize::from(raw), vector.parent_irq)?;
        let logical = self.close_irq_route(vector.parent_irq, vector.irq)?;
        Ok(physical && logical)
    }

    fn allocate_vectors(&mut self, request: &MsiRequest) -> Result<Vec<MsiVector>, IrqError> {
        if request.vector_count == 0 {
            return Err(IrqError::InvalidIrq);
        }
        let destination = Self::destination(request.affinity)?;
        let mut vectors = Vec::with_capacity(usize::from(request.vector_count));
        for index in 0..request.vector_count {
            let (raw, parent_irq) = match self.reserve_vector() {
                Ok(vector) => vector,
                Err(error) => {
                    for vector in vectors.iter().rev() {
                        let _ = self.release_vector(vector);
                    }
                    return Err(error);
                }
            };
            let leaf_hwirq = self.next_leaf;
            self.next_leaf = match self.next_leaf.checked_add(1) {
                Some(next) => next,
                None => {
                    let _ = IOAPIC_CPU_IF.forget_vector_route(usize::from(raw), parent_irq);
                    for vector in vectors.iter().rev() {
                        let _ = self.release_vector(vector);
                    }
                    return Err(IrqError::NoMemory);
                }
            };
            let leaf_irq = IrqId::new(self.msix_domain, HwIrq(leaf_hwirq));
            self.routes.insert(
                raw,
                MsiRoute {
                    leaf_irq,
                    destination,
                    armed: false,
                },
            );
            if let Err(error) = self.bind_irq_route(parent_irq, leaf_irq) {
                self.routes.remove(&raw);
                let _ = IOAPIC_CPU_IF.forget_vector_route(usize::from(raw), parent_irq);
                for vector in vectors.iter().rev() {
                    let _ = self.release_vector(vector);
                }
                return Err(error);
            }
            vectors.push(MsiVector::with_parent(
                MsiVectorIndex(index),
                MsiEventId(u32::from(raw)),
                leaf_irq,
                parent_irq,
            ));
        }
        Ok(vectors)
    }

    fn compose_message(&self, vector: &MsiVector) -> Result<MsiMessage, IrqError> {
        let (raw, route) = self.route_for(vector)?;
        Ok(msi_message(raw, route.destination))
    }

    fn set_vector_enabled(&mut self, vector: &MsiVector, enabled: bool) -> Result<(), IrqError> {
        let (raw, _) = self.route_for(vector)?;
        self.routes.get_mut(&raw).ok_or(IrqError::InvalidIrq)?.armed = enabled;
        Ok(())
    }

    fn set_vector_affinity(
        &mut self,
        vector: &MsiVector,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        self.route_for(vector)?;
        self.set_parent_affinity(vector.parent_irq, affinity)
    }

    fn free_vectors(&mut self, allocation: MsiAllocation) -> Result<(), IrqError> {
        for vector in allocation.vectors() {
            self.route_for(vector)?;
        }
        for vector in allocation.vectors() {
            self.release_vector(vector)?;
        }
        Ok(())
    }
}

fn msi_message(vector: u8, destination: u8) -> MsiMessage {
    let target = compose_msi_message(vector, destination);
    MsiMessage::new(target.address, target.data)
}

fn with_provider<T>(
    irq: IrqId,
    operation: impl FnOnce(&mut X86MsiProvider) -> Result<T, IrqError>,
) -> Result<T, IrqError> {
    let domain = crate::irq::domain_by_id(irq.domain).ok_or(IrqError::InvalidIrq)?;
    if domain.kind != crate::irq::IrqDomainKind::X86Msi {
        return Err(IrqError::InvalidIrq);
    }
    let provider = rdrive::get::<Msi>(domain.owner).map_err(|_| IrqError::Unsupported)?;
    let mut provider = provider.try_lock().map_err(|_| IrqError::Busy)?;
    let provider = provider
        .typed_mut::<X86MsiProvider>()
        .ok_or(IrqError::Unsupported)?;
    if provider.parent_domain != irq.domain
        || IOAPIC_CPU_IF.irq_for_vector(irq.hwirq.0 as usize) != Some(irq)
    {
        return Err(IrqError::InvalidIrq);
    }
    operation(provider)
}

pub(super) fn validate_irq(irq: IrqId) -> Result<(), IrqError> {
    with_provider(irq, |provider| {
        let vector = u8::try_from(irq.hwirq.0).map_err(|_| IrqError::InvalidIrq)?;
        provider
            .routes
            .contains_key(&vector)
            .then_some(())
            .ok_or(IrqError::InvalidIrq)
    })
}

pub(super) fn set_irq_affinity(
    irq: IrqId,
    affinity: crate::irq::IrqAffinity,
) -> Result<(), IrqError> {
    with_provider(irq, |provider| provider.set_parent_affinity(irq, affinity))
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;

    use irq_framework::{HwIrq, IrqDomainId, IrqId};

    use super::{MsiRoute, available_vectors};

    #[test]
    fn vector_allocator_does_not_reuse_a_route_owned_by_the_provider() {
        let mut routes = BTreeMap::new();
        routes.insert(
            0x80,
            MsiRoute {
                leaf_irq: IrqId::new(IrqDomainId(9), HwIrq(0)),
                destination: 0,
                armed: false,
            },
        );

        assert_eq!(available_vectors(&routes).next(), Some(0x81));
    }
}
