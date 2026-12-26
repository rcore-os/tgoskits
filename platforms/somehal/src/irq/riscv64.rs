//! Opaque completion ownership for guest-forwarded physical RISC-V IRQs.

use ax_sync::RawSpinLock;

use super::{IrqDomainId, IrqError, IrqId};

/// Domain of the supervisor external controller installed at boot.
pub fn external_irq_domain() -> Option<IrqDomainId> {
    crate::arch::external_irq_domain()
}

/// A detached external interrupt completion, consumable on any host CPU.
///
/// The private representation retains the originating controller's completion
/// state. Successful completion disarms rollback. Errors retain the original claim.
/// Completion neither allocates nor acquires an ordinary device or routing lock.
#[derive(Debug)]
#[must_use = "a detached external IRQ must eventually be completed"]
pub struct RiscvExternalIrqClaim {
    inner: crate::arch::ExternalIrqClaim,
    completed: bool,
}

impl RiscvExternalIrqClaim {
    pub(crate) const fn new(inner: crate::arch::ExternalIrqClaim) -> Self {
        Self {
            inner,
            completed: false,
        }
    }

    /// Physical controller-local source identity, including after completion.
    pub const fn source(&self) -> u32 {
        self.inner.source()
    }

    /// Complete on the original controller. An error leaves ownership intact.
    pub fn complete(&mut self) -> Result<(), IrqError> {
        if self.completed {
            return Err(IrqError::NotFound);
        }
        if !crate::arch::complete_external_claim(&self.inner) {
            return Err(IrqError::Controller);
        }
        self.completed = true;
        Ok(())
    }
}

impl Drop for RiscvExternalIrqClaim {
    fn drop(&mut self) {
        if !self.completed && self.complete().is_err() {
            warn!("failed to roll back detached external IRQ");
        }
    }
}

/// Preallocated ownership slot for one detached external IRQ completion.
///
/// Lock order: binding gate, slot, controller. Ingress releases the controller
/// and slot before publishing to a binding. Completion never calls a VM.
#[derive(Debug, Default)]
pub struct RiscvExternalIrqClaimSlot {
    claim: RawSpinLock<ClaimState>,
}

#[derive(Debug, Default)]
struct ClaimState {
    owner: Option<RiscvExternalIrqClaim>,
    conflict: Option<RiscvExternalIrqClaim>,
}

impl RiscvExternalIrqClaimSlot {
    /// Creates an empty slot without allocating.
    pub const fn new() -> Self {
        Self {
            claim: RawSpinLock::new(ClaimState {
                owner: None,
                conflict: None,
            }),
        }
    }

    /// Store the detached claim. A duplicate from the same physical source
    /// violates the one-in-flight contract: freeze both owners until reset.
    /// Completed claims and claims for another source are returned unchanged.
    pub fn try_store(&self, claim: RiscvExternalIrqClaim) -> Result<bool, RiscvExternalIrqClaim> {
        if claim.completed {
            return Err(claim);
        }
        let mut slot = self.claim.lock_irqsave();
        if let Some(owner) = &slot.owner {
            if owner.source() != claim.source() || slot.conflict.is_some() {
                return Err(claim);
            }
            slot.conflict = Some(claim);
            return Ok(false);
        }
        slot.owner = Some(claim);
        Ok(true)
    }

    /// Retain the owner until the controller acknowledges the completion.
    pub fn complete(&self) -> Result<(), IrqError> {
        let mut slot = self.claim.lock_irqsave();
        if slot.conflict.is_some() {
            return Err(IrqError::Busy);
        }
        slot.owner.as_mut().ok_or(IrqError::NotFound)?.complete()?;
        slot.owner = None;
        Ok(())
    }
}

/// Configures and enables guest-owned APLIC sources after validating the whole batch.
/// The sources stay at this target until retired and cannot be reused before reset.
pub fn activate_guest_aplic_sources(
    sources: &[(u32, Option<rdif_intc::Trigger>)],
    target_cpu: usize,
) -> Result<(), IrqError> {
    crate::arch::activate_guest_aplic_sources(sources, target_cpu)
}

/// Routes and enables PLIC sources after validating the whole batch.
pub fn activate_guest_plic_sources(
    sources: &[(u32, Option<rdif_intc::Trigger>)],
    target_cpu: usize,
) -> Result<(), IrqError> {
    crate::arch::activate_guest_plic_sources(sources, target_cpu)
}

/// Reserves an external line until the corresponding host action is removed.
pub fn claim_host_external_line(irq: IrqId) -> Result<(), IrqError> {
    crate::arch::claim_host_external_line(irq)
}

/// Releases a reservation made for a host action.
pub fn release_host_external_line(irq: IrqId) {
    crate::arch::release_host_external_line(irq);
}

/// Finishes an in-service guest claim before masking its PLIC source until reset.
pub fn deactivate_guest_plic_source(source: u32) -> Result<(), IrqError> {
    let source = core::num::NonZeroU32::new(source).ok_or(IrqError::InvalidIrq)?;
    crate::arch::deactivate_guest_plic_source(source)
}

/// Masks and permanently retires a guest-owned APLIC source until reset.
pub fn retire_guest_aplic_source(source: u32) -> Result<(), IrqError> {
    let source = core::num::NonZeroU32::new(source).ok_or(IrqError::InvalidIrq)?;
    crate::arch::retire_guest_aplic_source(source)
}
