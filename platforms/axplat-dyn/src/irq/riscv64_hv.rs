//! One guest vPLIC over a physical supervisor PLIC or APLIC/IMSIC.

use ax_irq::{
    HwIrq, IrqError, IrqId, IrqSource,
    riscv64_hv::{
        ClaimCompletionError, ClaimRejection, ExternalClaimToken, GuestIrqControl, GuestIrqUse,
        HostClaimSlot, HostSlotLease, IrqTranslation, RiscvHvIrqIf,
        publish_physical_external_claim,
    },
};
use ax_riscv_plic::SOURCE_COUNT;
use somehal::irq::{self, RiscvExternalIrqClaim};

use super::InterruptController;

static HOST_EXTERNAL_CLAIMS: [HostClaimSlot<RiscvExternalIrqClaim>; SOURCE_COUNT] =
    [const { HostClaimSlot::new() }; SOURCE_COUNT];

fn slot(irq: IrqId) -> Option<&'static HostClaimSlot<RiscvExternalIrqClaim>> {
    HOST_EXTERNAL_CLAIMS.get(irq.hwirq.0 as usize)
}

/// On refusal the interrupt handler still owns the original transaction.
/// Claims cannot be reissued or released between publication and recovery.
pub(super) fn publish_claim(claim: RiscvExternalIrqClaim) -> Result<(), RiscvExternalIrqClaim> {
    let irq = claim.id();
    let Some(slot) = slot(irq) else {
        return Err(claim);
    };
    let token = match slot.issue_claim(irq, claim) {
        Ok(token) => token,
        Err(ClaimRejection::Unclaimed(claim)) => return Err(claim),
        Err(ClaimRejection::Quarantined(extra)) => {
            // The static slot retains the first two conflicting owners.
            // Any further acknowledgement has only a static port reference.
            // It must never run its EOI destructor on this isolated gateway.
            if let Some(excess) = extra {
                core::mem::forget(excess);
            } else {
                error!("duplicate outstanding guest IRQ {irq:?}, retaining both until reset");
            }
            return Ok(());
        }
    };
    let binding = token.binding();
    if let Err(rejected) = publish_physical_external_claim(token) {
        // A bound source never becomes a host interrupt on guest refusal.
        // Retry a failed local completion from the same slot at teardown.
        if let Err(failure) = slot.return_claim(rejected) {
            // A conflicting hardware claim can quarantine the original
            // during publication. Neither acknowledgement may be completed.
            let (_, error) = failure.into_parts();
            error!("guest IRQ {irq:?} cannot be returned to its issuing slot: {error}");
            return Ok(());
        }
        if let Err(error) = slot.finish_returned(binding, RiscvExternalIrqClaim::complete) {
            error!("retaining rejected guest IRQ {irq:?}: {error}");
        }
    }
    Ok(())
}

#[ax_plat::impl_plat_interface]
impl RiscvHvIrqIf for InterruptController {
    fn resolve_guest_external_irq(controller: u32, source: u32) -> Result<IrqId, IrqError> {
        let domain = irq::external_irq_domain().ok_or(IrqError::Unsupported)?;
        let owner =
            rdrive::fdt_phandle_to_device_id(controller.into()).ok_or(IrqError::NotFound)?;
        if !irq::domain_by_id(domain).is_some_and(|active| active.owner == owner) {
            return Err(IrqError::Unsupported);
        }
        let id = irq::resolve_irq_source(IrqSource::ControllerLine {
            domain,
            hwirq: HwIrq(source),
        })?;
        if id.hwirq.0 != source || id.domain != domain || irq::resolve_irq_route(id) != id {
            return Err(IrqError::Unsupported);
        }
        Ok(id)
    }

    fn validate_guest_irq(route: IrqTranslation, usage: GuestIrqUse) -> Result<(), IrqError> {
        let id = route.id;
        if irq::resolve_irq_route(id) != id {
            return Err(IrqError::Unsupported);
        }
        if id.hwirq.0 == 0 || slot(id).is_none() {
            return Err(IrqError::InvalidIrq);
        }
        irq::validate_guest_source(route, usage)
    }

    fn bind_guest_irq_slot(control: &GuestIrqControl<'_>) -> Result<HostSlotLease, IrqError> {
        let slot = slot(control.routes()[0].id).ok_or(IrqError::InvalidIrq)?;
        irq::bind_guest_source(control, slot)
    }

    fn activate_guest_irqs(control: &GuestIrqControl<'_>) -> Result<(), IrqError> {
        if !ax_irq::is_cpu_online(control.receiver().0) {
            return Err(IrqError::CpuOffline);
        }
        irq::activate_guest_sources(control)
    }

    fn mask_guest_irq(control: &GuestIrqControl<'_>) -> Result<(), IrqError> {
        irq::mask_guest_source(control)
    }

    fn unbind_guest_irq_slot(
        control: &GuestIrqControl<'_>,
        lease: &mut HostSlotLease,
    ) -> Result<(), IrqError> {
        let slot = slot(lease.binding().irq()).ok_or(IrqError::InvalidIrq)?;
        slot.finish_returned(lease.binding(), RiscvExternalIrqClaim::complete)?;
        irq::unbind_guest_source(control, slot, lease)
    }

    fn valid_guest_external_claim(token: &ExternalClaimToken) -> bool {
        slot(token.irq()).is_some_and(|slot| slot.owns(token))
    }

    fn complete_guest_external_claim(
        token: ExternalClaimToken,
        publish_idle: &mut (dyn FnMut() + Send),
    ) -> Result<(), ClaimCompletionError> {
        let Some(slot) = slot(token.irq()).filter(|slot| slot.owns(&token)) else {
            return Err(token.reject(IrqError::InvalidIrq));
        };
        let receiver = token.binding().receiver();
        let _pin = ax_sync::PreemptGuard::new();
        let mut completion = Completion {
            slot,
            token: Some(token),
            publish_idle,
            result: Ok(()),
        };
        if super::current_irq_cpu() == receiver {
            completion.commit();
        } else if !ax_cpu::interrupt::irqs_enabled() {
            return Err(completion.cancel(IrqError::InIrqContext));
        } else {
            // SAFETY: the token and Send callback are exclusively borrowed
            // by the synchronous call until the receiver has finished or the
            // request has been cancelled before execution. Neither the slot
            // nor the route lock is held while waiting.
            let response = unsafe {
                ax_irq::run_on_cpu_sync(
                    receiver,
                    complete_on_receiver,
                    core::ptr::from_mut(&mut completion).cast(),
                )
            };
            if let Err(error) = response {
                return Err(completion.cancel(error));
            }
        }
        completion.result
    }
}

// Unmasking may immediately expose another gateway request on this CPU.
// Keep local IRQs disabled through completion and the consumer's Idle
// publication. The controller never calls back into the VM under a lock.
struct Completion<'a> {
    slot: &'static HostClaimSlot<RiscvExternalIrqClaim>,
    token: Option<ExternalClaimToken>,
    publish_idle: &'a mut (dyn FnMut() + Send),
    result: Result<(), ClaimCompletionError>,
}

impl Completion<'_> {
    fn commit(&mut self) {
        let _guard = ax_sync::PreemptIrqSaveGuard::new();
        let token = self
            .token
            .take()
            .expect("one completion per synchronous call");
        self.result = self
            .slot
            .complete_claim(token, RiscvExternalIrqClaim::complete);
        if self.result.is_ok() {
            (self.publish_idle)();
        }
    }

    fn cancel(self, error: IrqError) -> ClaimCompletionError {
        self.token
            .expect("cancelled before execution")
            .reject(error)
    }
}

/// # Safety
/// The argument must point to the live, exclusively borrowed completion
/// for this synchronous call on the reserved receiver.
unsafe fn complete_on_receiver(argument: *mut ()) {
    // SAFETY: the sender passes this aligned stack object only to the
    // designated CPU and waits for this single invocation to return.
    unsafe { &mut *argument.cast::<Completion<'_>>() }.commit();
}
