//! Keep the original PLIC completion port and context through guest delivery.

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
use ax_plat::irq::{HwIrq, IrqError, RiscvHvIrqIf};
use ax_plat::irq::{IrqDomainId, IrqId};

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
use super::InterruptController;
use super::RISCV_PLIC_SOURCE_COUNT;

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
static GUEST_DOMAIN: ax_lazyinit::OnceLock<IrqDomainId> = ax_lazyinit::OnceLock::new();

fn source_index(irq: IrqId, guest_domain: Option<IrqDomainId>) -> Option<usize> {
    let source = irq.hwirq.0 as usize;
    (Some(irq.domain) == guest_domain && (1..RISCV_PLIC_SOURCE_COUNT).contains(&source))
        .then_some(source)
}

// A source-only guest binding can identify exactly one physical PLIC. The
// activation path verifies that constraint before enabling any delivery.
struct ClaimSlot<T>(Option<T>);

impl<T> ClaimSlot<T> {
    fn reserve(&mut self, claim: T) -> Result<(), T> {
        if self.0.is_some() {
            return Err(claim);
        }
        self.0 = Some(claim);
        Ok(())
    }

    fn finish(&mut self, complete: impl FnOnce(T) -> Result<(), T>) -> bool {
        let Some(claim) = self.0.take() else {
            return false;
        };
        if let Err(claim) = complete(claim) {
            self.0 = Some(claim);
            return false;
        }
        true
    }
}

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
use {ax_sync::RawSpinLock, somehal::irq::RiscvPlicClaim};

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
static HOST_PLIC_CLAIMS: [RawSpinLock<ClaimSlot<RiscvPlicClaim>>; RISCV_PLIC_SOURCE_COUNT] =
    [const { RawSpinLock::new(ClaimSlot(None)) }; RISCV_PLIC_SOURCE_COUNT];

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
pub(super) fn publish_claim(claim: RiscvPlicClaim) -> Result<(), RiscvPlicClaim> {
    let source = claim.id().hwirq.0;
    let Some(index) = source_index(claim.id(), GUEST_DOMAIN.get().copied()) else {
        return Err(claim);
    };
    let slot = &HOST_PLIC_CLAIMS[index];
    slot.lock_irqsave().reserve(claim)?;
    // A guest may complete immediately. Never enter the sink with a slot locked.
    if ax_plat::irq::riscv64_hv::publish_physical_plic_claim(source) {
        return Ok(());
    }
    match slot.lock_irqsave().0.take() {
        Some(claim) => Err(claim),
        None => Ok(()),
    }
}

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
fn complete_guest_plic_source(source: u32) -> bool {
    HOST_PLIC_CLAIMS
        .get(source as usize)
        .is_some_and(|slot| slot.lock_irqsave().finish(RiscvPlicClaim::complete))
}

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
fn resolve_plic_irq(source: u32) -> Result<IrqId, IrqError> {
    if source == 0 || source as usize >= RISCV_PLIC_SOURCE_COUNT {
        return Err(IrqError::InvalidIrq);
    }
    let domain = somehal::irq::unique_domain(somehal::irq::IrqDomainKind::RiscvPlic)
        .map_err(|_| IrqError::Unsupported)?
        .ok_or(IrqError::Unsupported)?
        .id;
    let irq = IrqId::new(domain, HwIrq(source));
    somehal::irq::validate_controller_irq(irq)?;
    GUEST_DOMAIN.call_once(|| domain);
    Ok(irq)
}

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
#[ax_plat::impl_plat_interface]
impl RiscvHvIrqIf for InterruptController {
    fn activate_guest_plic_source(source: u32, target_cpu: usize) -> Result<(), IrqError> {
        let irq = resolve_plic_irq(source)?;
        somehal::irq::irq_set_affinity(
            irq,
            somehal::irq::IrqAffinity::Fixed(super::CpuId(target_cpu)),
        )?;
        if let Err(error) = somehal::irq::irq_set_enable(irq, true) {
            let _ = somehal::irq::irq_set_affinity(irq, somehal::irq::IrqAffinity::Any);
            return Err(error);
        }
        Ok(())
    }

    fn deactivate_guest_plic_source(source: u32) -> Result<(), IrqError> {
        let irq = resolve_plic_irq(source)?;
        somehal::irq::irq_set_enable(irq, false)?;
        somehal::irq::irq_set_affinity(irq, somehal::irq::IrqAffinity::Any)
    }

    fn complete_guest_plic_source(source: u32) -> bool {
        complete_guest_plic_source(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarding_requires_the_bound_domain_and_a_real_source() {
        use ax_plat::irq::{CPU_LOCAL_IRQ_DOMAIN, HwIrq};
        let domain = IrqDomainId(3);
        let index = |id, source| source_index(IrqId::new(id, HwIrq(source)), Some(domain));
        assert_eq!(index(domain, 10), Some(10));
        assert_eq!(index(IrqDomainId(4), 10), None);
        assert_eq!(index(CPU_LOCAL_IRQ_DOMAIN, 10), None);
        assert_eq!(index(domain, 0), None);
        assert_eq!(index(domain, RISCV_PLIC_SOURCE_COUNT as u32), None);
        assert_eq!(source_index(IrqId::new(domain, HwIrq(10)), None), None);
    }

    #[test]
    fn claim_is_retained_on_failure_and_completed_exactly_once() {
        let mut slot = ClaimSlot(None);
        slot.reserve((2, 7)).unwrap();
        assert_eq!(slot.reserve((3, 7)), Err((3, 7)));
        assert!(!slot.finish(Err));
        assert!(slot.finish(|claim| {
            assert_eq!(claim, (2, 7));
            Ok(())
        }));
        assert!(!slot.finish(|_| panic!("completed twice")));
        slot.reserve((3, 7)).unwrap();
    }
}
