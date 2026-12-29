//! Retained physical external-IRQ completions for RISC-V passthrough devices.

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
use ax_plat::irq::{
    ControllerIrqTrigger, HwIrq, IrqDomainId, IrqError, IrqId, IrqSource, RiscvHvIrqIf,
};
#[cfg(all(target_arch = "riscv64", feature = "hv"))]
use somehal::irq::RiscvExternalIrqClaimSlot;

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
use super::{InterruptController, RISCV_EXTERNAL_SOURCE_COUNT};

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
static HOST_EXTERNAL_CLAIMS: [RiscvExternalIrqClaimSlot; RISCV_EXTERNAL_SOURCE_COUNT] =
    [const { RiscvExternalIrqClaimSlot::new() }; RISCV_EXTERNAL_SOURCE_COUNT];

/// Once detached, a claim belongs to the guest even if its ingress is closing.
/// The slot lock is released before publication can enter the binding gate.
#[cfg(all(target_arch = "riscv64", feature = "hv"))]
pub(super) fn forward_guest_claim(active: &mut somehal::irq::ActiveIrq, irq: IrqId) -> bool {
    let physical = active.physical_irq();
    let Some(index) = super::external_source_index(physical, somehal::irq::external_irq_domain())
    else {
        return false;
    };
    let slot = &HOST_EXTERNAL_CLAIMS[index];
    let Some(claim) = active.defer_riscv_external_completion() else {
        return false;
    };
    let source = claim.source();
    if !slot
        .try_store(claim)
        .expect("one fixed slot per physical source")
    {
        error!("duplicate outstanding external IRQ {physical:?}");
        return true;
    }
    if (physical != irq || !ax_plat::irq::riscv64_hv::publish_physical_external_claim(source))
        && let Err(error) = slot.complete()
    {
        error!("retained rejected external IRQ {physical:?}: {error:?}");
    }
    true
}

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
fn active_external_domain() -> Result<IrqDomainId, IrqError> {
    somehal::irq::external_irq_domain().ok_or(IrqError::Unsupported)
}

#[cfg(all(target_arch = "riscv64", feature = "hv"))]
#[ax_plat::impl_plat_interface]
impl RiscvHvIrqIf for InterruptController {
    fn resolve_guest_external_irq(controller: u32, source: u32) -> Result<IrqId, IrqError> {
        let domain = active_external_domain()?;
        let owner =
            rdrive::fdt_phandle_to_device_id(controller.into()).ok_or(IrqError::NotFound)?;
        if !somehal::irq::domain_by_id(domain).is_some_and(|active| active.owner == owner) {
            return Err(IrqError::Unsupported);
        }
        let irq = somehal::irq::resolve_irq_source(IrqSource::ControllerLine {
            domain,
            hwirq: HwIrq(source),
        })?;
        if super::external_source_index(irq, Some(domain)).is_none()
            || irq.hwirq.0 != source
            || somehal::irq::resolve_irq_route(irq) != irq
        {
            return Err(IrqError::Unsupported);
        }
        Ok(irq)
    }

    fn activate_guest_external_sources(
        domain: IrqDomainId,
        sources: &[(u32, Option<ControllerIrqTrigger>)],
        target_cpu: usize,
    ) -> Result<(), IrqError> {
        if domain != active_external_domain()? {
            return Err(IrqError::Unsupported);
        }
        if !ax_irq::is_cpu_online(target_cpu) {
            return Err(IrqError::CpuOffline);
        }
        if somehal::irq::domain_is_kind(domain, somehal::irq::IrqDomainKind::RiscvAplic) {
            return somehal::irq::activate_guest_aplic_sources(sources, target_cpu);
        }
        somehal::irq::activate_guest_plic_sources(sources, target_cpu)
    }

    fn deactivate_guest_external_source(domain: IrqDomainId, source: u32) -> Result<(), IrqError> {
        if domain != active_external_domain()? {
            return Err(IrqError::Unsupported);
        }
        if somehal::irq::domain_is_kind(domain, somehal::irq::IrqDomainKind::RiscvAplic) {
            return somehal::irq::retire_guest_aplic_source(source);
        }
        somehal::irq::deactivate_guest_plic_source(source)
    }

    fn complete_guest_external_source(source: u32) -> Result<(), IrqError> {
        HOST_EXTERNAL_CLAIMS
            .get(source as usize)
            .ok_or(IrqError::InvalidIrq)?
            .complete()
    }
}
