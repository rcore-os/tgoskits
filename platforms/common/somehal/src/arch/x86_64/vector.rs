//! Local vectors and the atomic external-vector assignment cache.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq, IrqDomainId, IrqError, IrqId, X86_LAPIC_DOMAIN};

pub(super) const APIC_TIMER_VECTOR: usize = 0x20;
pub(super) const APIC_IPI_VECTOR: usize = 0xf3;
/// LVT vector for local-APIC internal errors; dedicated by the driver's
/// bring-up (LVT error entry programming) and never routed to a handler.
pub(super) const APIC_ERROR_VECTOR: usize = 0xf4;
pub(super) const SPURIOUS_VECTOR: usize = 0xff;

pub(super) fn lapic_timer_irq_id() -> IrqId {
    IrqId::new(X86_LAPIC_DOMAIN, HwIrq(0))
}

pub(super) fn lapic_ipi_irq_id() -> IrqId {
    IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(APIC_IPI_VECTOR as u32))
}

#[cfg(test)]
pub(super) fn ioapic_gsi_irq_id(gsi: u32) -> IrqId {
    IrqId::new(crate::irq::IrqDomainId(7), HwIrq(gsi))
}

pub(super) fn local_vector_irq_id(raw: usize) -> Option<IrqId> {
    if raw == APIC_TIMER_VECTOR {
        return Some(lapic_timer_irq_id());
    }

    if raw == APIC_IPI_VECTOR {
        return Some(lapic_ipi_irq_id());
    }

    None
}

fn validate_external_vector(vector: usize) -> Result<u8, IrqError> {
    let vector_u8 = u8::try_from(vector).map_err(|_| IrqError::InvalidIrq)?;
    if vector < 0x20
        || matches!(
            vector,
            APIC_TIMER_VECTOR | APIC_IPI_VECTOR | APIC_ERROR_VECTOR | SPURIOUS_VECTOR
        )
    {
        return Err(IrqError::Busy);
    }
    Ok(vector_u8)
}

// One publication word holds the domain (16 bits), line (32 bits), a
// 14-bit reader count and two admission flags. A successful CAS selects
// the physical vector and pins that assignment in the same operation.
const IRQ_ROUTE_VALID: u64 = 1 << 63;
const IRQ_ROUTE_CLOSING: u64 = 1 << 62;
const IRQ_ROUTE_READER: u64 = 1 << 48;
const IRQ_ROUTE_READERS: u64 = IRQ_ROUTE_CLOSING - IRQ_ROUTE_READER;

pub(super) struct VectorClaim<'a> {
    slot: &'a AtomicU64,
    pub(super) irq: IrqId,
}

impl Drop for VectorClaim<'_> {
    fn drop(&mut self) {
        self.slot.fetch_sub(IRQ_ROUTE_READER, Ordering::Release);
    }
}

pub(super) struct X86IoApicCpuInterface {
    vector_routes: [AtomicU64; 256],
}

impl X86IoApicCpuInterface {
    pub(super) const fn new() -> Self {
        Self {
            vector_routes: [const { AtomicU64::new(0) }; 256],
        }
    }

    pub(super) fn remember_vector_route(
        &self,
        vector: usize,
        irq: IrqId,
    ) -> Result<bool, IrqError> {
        let vector_u8 = validate_external_vector(vector)?;
        let encoded = encode_irq_id(irq);
        let slot = &self.vector_routes[usize::from(vector_u8)];

        match slot.compare_exchange(0, encoded, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(true),
            Err(existing) if existing & !IRQ_ROUTE_READERS == encoded => Ok(false),
            Err(_) => Err(IrqError::Busy),
        }
    }

    pub(super) fn irq_for_vector(&self, vector: usize) -> Option<IrqId> {
        let vector = u8::try_from(vector).ok()?;
        decode_irq_id(self.vector_routes[usize::from(vector)].load(Ordering::Acquire))
    }

    pub(super) fn claim_vector(&self, vector: usize) -> Option<VectorClaim<'_>> {
        let slot = self.vector_routes.get(vector)?;
        let previous = slot
            .try_update(Ordering::Acquire, Ordering::Relaxed, |value| {
                if value & (IRQ_ROUTE_VALID | IRQ_ROUTE_CLOSING) != IRQ_ROUTE_VALID
                    || value & IRQ_ROUTE_READERS == IRQ_ROUTE_READERS
                {
                    return None;
                }
                Some(value + IRQ_ROUTE_READER)
            })
            .ok()?;
        Some(VectorClaim {
            slot,
            irq: decode_irq_id(previous).expect("pinned a valid vector"),
        })
    }

    // A masked, recyclable MSI vector may be between vector selection and
    // logical route lookup. Wait outside the provider lock for this owner.
    pub(super) fn close_vector_route(&self, vector: usize, irq: IrqId) -> Result<bool, IrqError> {
        let slot = &self.vector_routes[usize::from(validate_external_vector(vector)?)];
        let previous = slot
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (decode_irq_id(value) == Some(irq)).then_some(value | IRQ_ROUTE_CLOSING)
            })
            .map_err(|_| IrqError::InvalidIrq)?;
        Ok(previous & IRQ_ROUTE_READERS == 0)
    }

    pub(super) fn forget_vector_route(&self, vector: usize, irq: IrqId) -> Result<(), IrqError> {
        let slot = &self.vector_routes[usize::from(validate_external_vector(vector)?)];
        slot.try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
            (decode_irq_id(value) == Some(irq) && value & IRQ_ROUTE_READERS == 0).then_some(0)
        })
        .map(|_| ())
        .map_err(|value| {
            if decode_irq_id(value) == Some(irq) {
                IrqError::Busy
            } else {
                IrqError::InvalidIrq
            }
        })
    }
}

fn encode_irq_id(irq: IrqId) -> u64 {
    IRQ_ROUTE_VALID | ((u64::from(irq.domain.0)) << 32) | u64::from(irq.hwirq.0)
}

fn decode_irq_id(encoded: u64) -> Option<IrqId> {
    if encoded & IRQ_ROUTE_VALID == 0 {
        return None;
    }

    let domain = IrqDomainId(((encoded >> 32) & u64::from(u16::MAX)) as u16);
    let hwirq = HwIrq((encoded & u64::from(u32::MAX)) as u32);
    Some(IrqId::new(domain, hwirq))
}
