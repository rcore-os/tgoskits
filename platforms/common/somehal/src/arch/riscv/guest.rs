//! Task-side handoff of supervisor external interrupt sources.
//!
//! The caller holds the registry reservation. Each hardware transition
//! rechecks the device identity under the same Intc guard as host control.
//! Hard IRQ completion uses the saved port and never needs this guard.

use ax_irq::riscv64_hv::{GuestIrqControl, HostClaimSlot, HostSlotLease};
use rdif_intc::{GuestIrqUse, IrqDomainId, IrqError, IrqId, IrqTranslation};

use super::{
    aia::RiscvAplic,
    irq::{ExternalIrqBackend, external_backend},
    plic::RiscvPlic,
};
use crate::irq::{IrqDomainKind, RiscvExternalIrqClaim, unique_domain, with_intc_by_domain};

/// Returns the unique supervisor domain representable by a guest vPLIC.
/// A host with several PLICs may still dispatch its own interrupts.
pub fn external_irq_domain() -> Option<IrqDomainId> {
    match external_backend()? {
        ExternalIrqBackend::AplicImsic(controller) => Some(controller.domain()),
        ExternalIrqBackend::Plic => Some(unique_domain(IrqDomainKind::RiscvPlic).ok()??.id),
    }
}

enum Controller<'a> {
    Plic(&'a mut RiscvPlic),
    Aplic(&'a mut RiscvAplic),
}

fn with_controller<T>(
    irq: IrqId,
    f: impl FnOnce(Controller<'_>) -> Result<T, IrqError>,
) -> Result<T, IrqError> {
    if external_irq_domain() != Some(irq.domain) {
        return Err(IrqError::Unsupported);
    }
    with_intc_by_domain(irq.domain, |intc| {
        intc.validate_irq(irq)?;
        match external_backend() {
            Some(ExternalIrqBackend::Plic) => f(Controller::Plic(
                intc.typed_mut().ok_or(IrqError::Controller)?,
            )),
            Some(ExternalIrqBackend::AplicImsic(_)) => f(Controller::Aplic(
                intc.typed_mut().ok_or(IrqError::Controller)?,
            )),
            None => Err(IrqError::Unsupported),
        }
    })
}

impl Controller<'_> {
    fn release(
        &mut self,
        irq: IrqId,
        unbind: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<(), IrqError> {
        match self {
            Self::Plic(plic) => plic.config_mut(irq.hwirq)?.release_guest(unbind),
            Self::Aplic(aplic) => aplic.release_guest(irq.hwirq, unbind),
        }
    }
}

/// Checks electrical compatibility and hardware ownership before the
/// registry evaluates placement. A live or previously used source is busy
/// regardless of the requested CPU. Binding rechecks under the device lock.
pub fn validate_guest_source(route: IrqTranslation, usage: GuestIrqUse) -> Result<(), IrqError> {
    with_controller(route.id, |controller| match controller {
        Controller::Plic(_) if route.trigger.is_some() => Err(IrqError::Unsupported),
        Controller::Plic(plic) => plic.config_mut(route.id.hwirq)?.check_guest(),
        Controller::Aplic(aplic) => {
            if usage != GuestIrqUse::AssignedDevice {
                return Err(IrqError::Unsupported);
            }
            crate::riscv_aia::source_mode(route.trigger.ok_or(IrqError::Unsupported)?)?;
            aplic.check_guest(route.id.hwirq)
        }
    })
}

fn one(control: &GuestIrqControl<'_>) -> Result<IrqId, IrqError> {
    match control.routes() {
        [route] => Ok(route.id),
        _ => Err(IrqError::InvalidIrq),
    }
}

/// Reserves the idle line and its fixed claim slot after the registry has
/// excluded host actions. Failure unwinds the unarmed reservation.
pub fn bind_guest_source(
    control: &GuestIrqControl<'_>,
    slot: &HostClaimSlot<RiscvExternalIrqClaim>,
) -> Result<HostSlotLease, IrqError> {
    let irq = one(control)?;
    // Under the same controller guard, validate the owner first and commit
    // Reserved only after acquiring the slot. Nothing can fail after binding.
    let bind = || slot.acquire(irq, control.receiver());
    with_controller(irq, |controller| match controller {
        Controller::Plic(plic) => plic.config_mut(irq.hwirq)?.reserve_guest(bind),
        Controller::Aplic(aplic) => aplic.reserve_guest(irq.hwirq, bind),
    })
}

/// Opens an entire group after its owner has published every route. Only
/// the lease supplies the authorized sources, destination and retirement rule.
/// On failure mask and drain all reservations before unbinding them.
pub fn activate_guest_sources(control: &GuestIrqControl<'_>) -> Result<(), IrqError> {
    let routes = control.routes();
    let cpu = control.receiver();
    let usage = control.usage();
    with_controller(routes[0].id, |controller| match controller {
        Controller::Plic(plic) => plic.activate_guest(routes, cpu, usage),
        Controller::Aplic(aplic) => aplic.activate_guest(routes, cpu, usage),
    })
}

/// Stops new claims. A pending owner keeps its original completion port.
pub fn mask_guest_source(control: &GuestIrqControl<'_>) -> Result<(), IrqError> {
    let irq = one(control)?;
    with_controller(irq, |controller| match controller {
        Controller::Plic(plic) => plic.mask_guest(irq.hwirq),
        Controller::Aplic(aplic) => aplic.mask_guest(irq.hwirq),
    })
}

/// Retires an empty claim slot after masking and synchronizing the target.
/// The controller checks retirement before the final slot operation. Both
/// reservations survive failure. Assigned devices stay isolated until reset.
pub fn unbind_guest_source(
    control: &GuestIrqControl<'_>,
    slot: &HostClaimSlot<RiscvExternalIrqClaim>,
    lease: &mut HostSlotLease,
) -> Result<(), IrqError> {
    let irq = one(control)?;
    if lease.binding().irq() != irq || lease.binding().receiver() != control.receiver() {
        return Err(IrqError::InvalidIrq);
    }
    // Order: Intc, controller state, slot. Hard-IRQ handoff and completion
    // never hold a slot lock while entering the controller.
    with_controller(irq, |mut controller| {
        controller.release(irq, || slot.release(lease))
    })
}
