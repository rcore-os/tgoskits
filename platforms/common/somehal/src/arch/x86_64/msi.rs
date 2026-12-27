use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use irq_framework::{CpuId, CpuMask, HwIrq, IrqAffinity, IrqError, IrqId};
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

struct MsiRoute {
    leaf_irq: IrqId,
    destination: CpuId,
    // A masked entry can be retargeted while its previous receiver still
    // has an interrupt in IRR. Retain every exposed CPU until retirement.
    receivers: Arc<Receivers>,
    state: Delivery,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Delivery {
    Masked,
    Armed,
    Closing,
}

impl MsiRoute {
    fn new(raw: u8, leaf_irq: IrqId, destination: CpuId) -> Self {
        Self {
            leaf_irq,
            destination,
            receivers: Arc::new(Receivers {
                vector: raw,
                cpus: CpuMask::empty(),
                drained: AtomicBool::new(false),
            }),
            state: Delivery::Masked,
        }
    }

    fn recyclable(&self) -> bool {
        self.receivers.cpus.is_empty() || self.receivers.drained.load(Ordering::Acquire)
    }

    fn retarget(&mut self, destination: CpuId) -> Result<(), IrqError> {
        if self.state == Delivery::Closing
            || (self.state == Delivery::Armed && self.destination != destination)
        {
            return Err(IrqError::Busy);
        }
        self.destination = destination;
        Ok(())
    }
}

// Only the provider can expose another destination. Once closed, the
// immutable snapshot can outlive its allocation but cannot affect a new one.
struct Receivers {
    vector: u8,
    cpus: CpuMask,
    drained: AtomicBool,
}

impl rdif_msi::ReceiverFence for Receivers {
    fn drain(&self) -> Result<(), IrqError> {
        self.drain_with(super::lapic::vector_busy)
    }
}

impl Receivers {
    fn drain_with(
        &self,
        mut busy: impl FnMut(CpuId, u8) -> Result<bool, IrqError>,
    ) -> Result<(), IrqError> {
        const MAX_RECEIVER_PROBES: usize = 8;
        for cpu in self.cpus.iter() {
            // Give a lower-priority interrupt a chance to run after the
            // inspecting IPI. A stuck or inaccessible CPU keeps the reservation.
            let mut attempts = 0;
            while busy(cpu, self.vector)? {
                attempts += 1;
                if attempts == MAX_RECEIVER_PROBES {
                    return Err(IrqError::Busy);
                }
                core::hint::spin_loop();
            }
        }
        self.drained.store(true, Ordering::Release);
        Ok(())
    }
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

    fn destination(affinity: IrqAffinity) -> Result<CpuId, IrqError> {
        let cpu = match affinity {
            IrqAffinity::Any => CpuId(0),
            IrqAffinity::Fixed(cpu) => cpu,
        };
        if cpu.0 >= CpuMask::CAPACITY {
            return Err(IrqError::InvalidCpu);
        }
        super::physical_destination(cpu)?;
        Ok(cpu)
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

    fn route_for(&self, vector: &MsiVector) -> Result<(u8, &MsiRoute), IrqError> {
        if vector.parent_irq.domain != self.parent_domain {
            return Err(IrqError::InvalidIrq);
        }
        let raw = u8::try_from(vector.parent_irq.hwirq.0).map_err(|_| IrqError::InvalidIrq)?;
        let route = self.routes.get(&raw).ok_or(IrqError::InvalidIrq)?;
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
        self.routes
            .get_mut(&vector)
            .ok_or(IrqError::InvalidIrq)?
            .retarget(destination)
    }

    fn release_vector(&mut self, vector: &MsiVector) -> Result<(), IrqError> {
        let (raw, route) = self.route_for(vector)?;
        // A never-armed allocation can roll back without a CPU rendezvous.
        if !route.recyclable() || !self.quiesce_vector(vector)? {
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
            || self
                .routes
                .get(&vector)
                .is_none_or(|route| route.leaf_irq != logical)
        {
            return Err(IrqError::InvalidIrq);
        }
        Ok(())
    }
}

impl Interface for X86MsiProvider {
    fn quiesce_vector(&mut self, vector: &MsiVector) -> Result<bool, IrqError> {
        let (raw, route) = self.route_for(vector)?;
        if route.state == Delivery::Armed {
            return Err(IrqError::Busy);
        }
        self.routes.get_mut(&raw).ok_or(IrqError::InvalidIrq)?.state = Delivery::Closing;
        let physical = IOAPIC_CPU_IF.close_vector_route(usize::from(raw), vector.parent_irq)?;
        let logical = self.close_irq_route(vector.parent_irq, vector.irq)?;
        Ok(physical && logical)
    }

    fn receiver_fence(
        &self,
        vector: &MsiVector,
    ) -> Result<Option<Arc<dyn rdif_msi::ReceiverFence>>, IrqError> {
        let (_, route) = self.route_for(vector)?;
        if route.state != Delivery::Closing {
            return Err(IrqError::Busy);
        }
        if route.recyclable() {
            return Ok(None);
        }
        Ok(Some(route.receivers.clone()))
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
            self.routes
                .insert(raw, MsiRoute::new(raw, leaf_irq, destination));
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
        if route.state == Delivery::Closing {
            return Err(IrqError::Busy);
        }
        Ok(msi_message(
            raw,
            super::physical_destination(route.destination)?,
        ))
    }

    fn set_vector_enabled(&mut self, vector: &MsiVector, enabled: bool) -> Result<(), IrqError> {
        let (raw, _) = self.route_for(vector)?;
        let route = self.routes.get_mut(&raw).ok_or(IrqError::InvalidIrq)?;
        if route.state == Delivery::Closing {
            return Err(IrqError::Busy);
        }
        route.state = if enabled {
            Arc::get_mut(&mut route.receivers)
                .ok_or(IrqError::Busy)?
                .cpus
                .insert(route.destination);
            Delivery::Armed
        } else {
            Delivery::Masked
        };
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
            let (_, route) = self.route_for(vector)?;
            if !route.recyclable() {
                return Err(IrqError::Busy);
            }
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

pub(super) fn global_state(irq: IrqId) -> Result<crate::irq::IrqLineState, IrqError> {
    with_provider(irq, |provider| {
        let vector = u8::try_from(irq.hwirq.0).map_err(|_| IrqError::InvalidIrq)?;
        let route = provider.routes.get(&vector).ok_or(IrqError::InvalidIrq)?;
        if route.state != Delivery::Masked {
            // Only the PCI lease can mask and rewrite a live table entry.
            return Err(IrqError::Unsupported);
        }
        Ok(crate::irq::IrqLineState {
            affinity: IrqAffinity::Fixed(route.destination),
            enabled: false,
        })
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
    use super::*;
    use crate::irq::{self, IrqDomainKind};

    #[test]
    fn vector_reuse_waits_for_delivery_on_the_old_receiver() {
        irq::with_test_domains(|| {
            let owner = DeviceId::new();
            let parent_domain = irq::register_root(owner, IrqDomainKind::X86Msi, None).unwrap();
            let msix_domain =
                irq::register_child(owner, parent_domain, IrqDomainKind::PciMsix, None).unwrap();
            let routes = DynamicRoutes::for_provider(parent_domain, msix_domain).unwrap();
            let mut provider = X86MsiProvider {
                owner,
                parent_domain,
                msix_domain,
                next_leaf: 1,
                routes: BTreeMap::new(),
            };
            let (raw, parent) = provider.reserve_vector().unwrap();
            let leaf = IrqId::new(msix_domain, HwIrq(0));
            let vector =
                MsiVector::with_parent(MsiVectorIndex(0), MsiEventId(u32::from(raw)), leaf, parent);
            provider
                .routes
                .insert(raw, MsiRoute::new(raw, leaf, CpuId(0)));
            provider.bind_irq_route(parent, leaf).unwrap();
            provider.set_vector_enabled(&vector, true).unwrap();
            assert_eq!(routes.resolve(parent).unwrap().id, leaf);

            // A posted message can be in the target's IRR without a VectorClaim.
            // No CPU has acknowledged that the old delivery is gone.
            provider.set_vector_enabled(&vector, false).unwrap();
            provider
                .routes
                .get_mut(&raw)
                .unwrap()
                .retarget(CpuId(1))
                .unwrap();
            provider.set_vector_enabled(&vector, true).unwrap();
            provider.set_vector_enabled(&vector, false).unwrap();
            assert_eq!(provider.quiesce_vector(&vector), Ok(true));
            assert_eq!(provider.release_vector(&vector), Err(IrqError::Busy));
            assert_eq!(available_vectors(&provider.routes).next(), Some(raw + 1));
            assert!(IOAPIC_CPU_IF.claim_vector(usize::from(raw)).is_none());
            assert_eq!(
                provider.set_vector_enabled(&vector, true),
                Err(IrqError::Busy)
            );
            assert!(provider.receiver_fence(&vector).unwrap().is_some());

            let receivers = Arc::clone(&provider.routes[&raw].receivers);
            assert_eq!(
                receivers.drain_with(|cpu, _| Ok(cpu == CpuId(0))),
                Err(IrqError::Busy)
            );
            assert_eq!(
                receivers.drain_with(|cpu, _| {
                    if cpu == CpuId(1) {
                        Err(IrqError::CpuOffline)
                    } else {
                        Ok(false)
                    }
                }),
                Err(IrqError::CpuOffline)
            );
            assert_eq!(provider.release_vector(&vector), Err(IrqError::Busy));

            let mut probed = Vec::new();
            receivers
                .drain_with(|cpu, vector| {
                    probed.push((cpu, vector));
                    Ok(false)
                })
                .unwrap();
            assert_eq!(probed, [(CpuId(0), raw), (CpuId(1), raw)]);
            provider.release_vector(&vector).unwrap();

            // Reuse maps to a new logical IRQ. An allocation that was
            // never unmasked can still be rolled back without a rendezvous.
            assert_eq!(provider.reserve_vector().unwrap(), (raw, parent));
            let next = IrqId::new(msix_domain, HwIrq(1));
            provider
                .routes
                .insert(raw, MsiRoute::new(raw, next, CpuId(1)));
            provider.bind_irq_route(parent, next).unwrap();
            assert_eq!(routes.resolve(parent).unwrap().id, next);
            assert_eq!(provider.release_vector(&vector), Err(IrqError::InvalidIrq));
            provider
                .release_vector(&MsiVector::with_parent(
                    vector.index,
                    MsiEventId(u32::from(raw)),
                    next,
                    parent,
                ))
                .unwrap();
        });
    }
}
