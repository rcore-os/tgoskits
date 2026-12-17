//! Host PLIC completion ownership for RISC-V passthrough devices.
//!
//! The platform keeps one real `somehal` PLIC claim in a fixed host slot and
//! hands AxVM an opaque, non-copyable completion token. The token names the
//! complete host `IrqId` and the claim generation, so a stale token cannot
//! complete a later claim that reuses the same host line.

use ax_plat::irq::{
    HwIrq, IrqError, IrqId,
    riscv64_hv::{HostPlicBinding, RiscvPlicClaimCompletionError, RiscvPlicClaimToken},
};
use ax_sync::RawSpinLock;

use super::{IrqIfImpl, RISCV_PLIC_SOURCE_COUNT};

/// One host slot's registration and claim bookkeeping.
///
/// A slot is registered for the platform lifetime: there is no unregister, and
/// re-registering the same `IrqId` is idempotent. Only the claim generation
/// changes, so a token from an earlier claim cannot complete a later claim on
/// the same host line.
struct HostClaimSlotState<C> {
    registered: Option<IrqId>,
    /// Generation of the current claim. Zero means no claim has been issued.
    claim_generation: u64,
    claim: Option<C>,
}

impl<C> HostClaimSlotState<C> {
    const fn new() -> Self {
        Self {
            registered: None,
            claim_generation: 0,
            claim: None,
        }
    }

    /// Registers `irq` in this slot and returns the binding guest owners use.
    ///
    /// Re-registering the same `IrqId` is idempotent: an already running guest
    /// route keeps a valid binding. A different identity on the same hardware
    /// line is a real conflict and is rejected.
    fn register(&mut self, irq: IrqId) -> Result<HostPlicBinding, IrqError> {
        match self.registered {
            Some(registered) if registered != irq => Err(IrqError::Busy),
            Some(_) => Ok(HostPlicBinding::new(irq)),
            None => {
                self.registered = Some(irq);
                Ok(HostPlicBinding::new(irq))
            }
        }
    }

    /// Reserves the slot for one claim and returns the token identity.
    ///
    /// Fails without touching the slot when it has no registration, already
    /// holds a claim, or a completion still owns the previous claim. Once the
    /// generation would overflow, every later claim is refused instead of
    /// reusing a value a live token may still carry.
    fn reserve_claim(&mut self, irq: IrqId) -> Result<(HostPlicBinding, u64), IrqError> {
        if self.registered != Some(irq) || self.claim.is_some() {
            return Err(IrqError::Busy);
        }
        let generation = self.claim_generation.checked_add(1).ok_or(IrqError::Busy)?;
        self.claim_generation = generation;
        Ok((HostPlicBinding::new(irq), generation))
    }

    /// Stores the claim a successful [`Self::reserve_claim`] made room for.
    fn hold_claim(&mut self, claim: C) {
        debug_assert!(self.claim.is_none());
        self.claim = Some(claim);
    }

    /// Takes the claim a token names, or nothing for a stale/mismatched token.
    fn take_matching(&mut self, token: &RiscvPlicClaimToken) -> Option<C> {
        if self.registered != Some(token.irq()) || self.claim_generation != token.generation() {
            return None;
        }
        self.claim.take()
    }
}

struct HostClaimSlot<C> {
    state: RawSpinLock<HostClaimSlotState<C>>,
}

impl<C> HostClaimSlot<C> {
    const fn new() -> Self {
        Self {
            state: RawSpinLock::new(HostClaimSlotState::new()),
        }
    }
}

static HOST_PLIC_CLAIMS: [HostClaimSlot<somehal::irq::RiscvPlicClaim>; RISCV_PLIC_SOURCE_COUNT] =
    [const { HostClaimSlot::new() }; RISCV_PLIC_SOURCE_COUNT];

fn host_slot(irq: IrqId) -> Option<&'static HostClaimSlot<somehal::irq::RiscvPlicClaim>> {
    let index = irq.hwirq.0 as usize;
    if index == 0 || index >= RISCV_PLIC_SOURCE_COUNT {
        return None;
    }
    Some(&HOST_PLIC_CLAIMS[index])
}

/// Returns the single registered PLIC domain, rejecting ambiguous topology.
///
/// The hypervisor passthrough path supports exactly one host PLIC. A missing
/// or ambiguous controller registration is rejected here instead of being
/// guessed from a bare source number later.
fn unique_host_domain() -> Result<somehal::irq::IrqDomainId, IrqError> {
    match somehal::irq::unique_domain(somehal::irq::IrqDomainKind::RiscvPlic) {
        Ok(Some(domain)) => Ok(domain.id),
        Ok(None) | Err(_) => Err(IrqError::Unsupported),
    }
}

/// Resolves one firmware PLIC source to its guaranteed-unique host identity.
fn resolve_source(source: u32) -> Result<IrqId, IrqError> {
    if source == 0 || source as usize >= RISCV_PLIC_SOURCE_COUNT {
        return Err(IrqError::InvalidIrq);
    }
    let domain = unique_host_domain()?;
    let irq = IrqId::new(domain, HwIrq(source));
    somehal::irq::validate_controller_irq(irq)?;
    Ok(irq)
}

/// Validates one host identity against the single-PLIC passthrough topology.
fn checked_host_irq(irq: IrqId) -> Result<(), IrqError> {
    if irq.domain != unique_host_domain()? {
        return Err(IrqError::InvalidIrq);
    }
    somehal::irq::validate_controller_irq(irq)
}

fn register_host_slot(irq: IrqId) -> Result<HostPlicBinding, IrqError> {
    checked_host_irq(irq)?;
    let host = host_slot(irq).ok_or(IrqError::InvalidIrq)?;
    host.state.lock_irqsave().register(irq)
}

fn binding_is_live(binding: HostPlicBinding) -> bool {
    host_slot(binding.irq())
        .is_some_and(|host| host.state.lock_irqsave().registered == Some(binding.irq()))
}

fn take_claim(token: &RiscvPlicClaimToken) -> Option<somehal::irq::RiscvPlicClaim> {
    let host = host_slot(token.irq())?;
    host.state.lock_irqsave().take_matching(token)
}

/// Publishes one detached host claim to its registered guest binding.
///
/// Returns the claim unchanged when the slot is unregistered, already holds a
/// claim, or the hypervisor ingress refuses the token. Every failure leaves the
/// caller holding the only claim, so it can be completed in the current
/// context without losing the hardware transaction.
pub(super) fn publish_claim(
    claim: somehal::irq::RiscvPlicClaim,
) -> Result<(), somehal::irq::RiscvPlicClaim> {
    let irq = claim.id();
    let Some(host) = host_slot(irq) else {
        return Err(claim);
    };
    // Hardware can deliver the next edge as soon as the EOI write lands.
    // Serialize with that short transaction, then drop the slot before AxVM.
    let mut state = host.state.lock_irqsave();
    let Ok((binding, generation)) = state.reserve_claim(irq) else {
        return Err(claim);
    };
    state.hold_claim(claim);
    drop(state);

    let token = RiscvPlicClaimToken::new(binding, generation);
    match ax_plat::irq::riscv64_hv::publish_physical_plic_claim(token) {
        Ok(()) => Ok(()),
        Err(token) => {
            // The token was issued from this slot a moment ago, so it must
            // still name the claim we stored. Recover it instead of dropping
            // the only completion owner.
            let claim =
                take_claim(&token).expect("a freshly issued claim token must match its own slot");
            Err(claim)
        }
    }
}

#[impl_plat_interface]
impl ax_plat::irq::riscv64_hv::RiscvHvIrqIf for IrqIfImpl {
    fn resolve_guest_plic_source(source: u32) -> Result<IrqId, IrqError> {
        resolve_source(source)
    }

    fn register_guest_plic_irq(irq: IrqId) -> Result<HostPlicBinding, IrqError> {
        register_host_slot(irq)
    }

    fn activate_guest_plic_irq(
        binding: HostPlicBinding,
        target_cpu: usize,
    ) -> Result<(), IrqError> {
        if !binding_is_live(binding) {
            return Err(IrqError::InvalidIrq);
        }
        let irq = binding.irq();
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

    fn deactivate_guest_plic_irq(binding: HostPlicBinding) -> Result<(), IrqError> {
        if !binding_is_live(binding) {
            return Err(IrqError::InvalidIrq);
        }
        let irq = binding.irq();
        somehal::irq::irq_set_enable(irq, false)?;
        somehal::irq::irq_set_affinity(irq, somehal::irq::IrqAffinity::Any)
    }

    fn complete_guest_plic_claim(
        token: RiscvPlicClaimToken,
    ) -> Result<(), RiscvPlicClaimCompletionError> {
        let Some(host) = host_slot(token.irq()) else {
            return Err(RiscvPlicClaimCompletionError::new(
                token,
                IrqError::InvalidIrq,
            ));
        };
        let mut state = host.state.lock_irqsave();
        let Some(claim) = state.take_matching(&token) else {
            return Err(RiscvPlicClaimCompletionError::new(
                token,
                IrqError::InvalidIrq,
            ));
        };
        claim.complete().map_err(|claim| {
            state.hold_claim(claim);
            RiscvPlicClaimCompletionError::new(token, IrqError::Controller)
        })
    }
}

#[cfg(test)]
mod tests {
    use ax_plat::irq::IrqDomainId;

    use super::*;

    fn irq(source: u32) -> IrqId {
        IrqId::new(IrqDomainId(7), HwIrq(source))
    }

    #[test]
    fn registration_is_idempotent_for_the_same_host_irq() {
        let mut state = HostClaimSlotState::<u32>::new();

        let first = state.register(irq(1)).unwrap();
        let second = state.register(irq(1)).unwrap();

        assert_eq!(first, second);
        assert_eq!(state.registered, Some(irq(1)));
    }

    #[test]
    fn registration_rejects_a_different_host_irq_in_one_slot() {
        let mut state = HostClaimSlotState::<u32>::new();
        state.register(irq(1)).unwrap();

        assert_eq!(state.register(irq(2)), Err(IrqError::Busy));
        assert_eq!(state.registered, Some(irq(1)));
    }

    #[test]
    fn reserve_requires_a_registered_empty_slot() {
        let mut state = HostClaimSlotState::<u32>::new();

        assert_eq!(state.reserve_claim(irq(1)), Err(IrqError::Busy));

        state.register(irq(1)).unwrap();
        let (binding, generation) = state.reserve_claim(irq(1)).unwrap();
        state.hold_claim(11);

        assert_eq!(state.reserve_claim(irq(1)), Err(IrqError::Busy));

        let token = RiscvPlicClaimToken::new(binding, generation);
        assert_eq!(state.take_matching(&token), Some(11));
        assert_eq!(state.take_matching(&token), None);
    }

    #[test]
    fn stale_token_cannot_take_a_newer_claim() {
        let mut state = HostClaimSlotState::<u32>::new();
        state.register(irq(1)).unwrap();

        let (first_binding, first_generation) = state.reserve_claim(irq(1)).unwrap();
        state.hold_claim(1);
        let stale = RiscvPlicClaimToken::new(first_binding, first_generation);
        assert_eq!(state.take_matching(&stale), Some(1));

        let (second_binding, second_generation) = state.reserve_claim(irq(1)).unwrap();
        assert!(second_generation > first_generation);
        state.hold_claim(2);

        assert_eq!(state.take_matching(&stale), None);
        let current = RiscvPlicClaimToken::new(second_binding, second_generation);
        assert_eq!(state.take_matching(&current), Some(2));
    }

    #[test]
    fn failed_completion_retains_the_generation_for_retry() {
        let mut state = HostClaimSlotState::<u32>::new();
        state.register(irq(1)).unwrap();

        let (binding, generation) = state.reserve_claim(irq(1)).unwrap();
        state.hold_claim(1);
        let token = RiscvPlicClaimToken::new(binding, generation);
        assert_eq!(state.take_matching(&token), Some(1));

        // Restore the failed claim before the slot lock is released.
        state.hold_claim(1);
        assert_eq!(state.reserve_claim(irq(1)), Err(IrqError::Busy));
        assert_eq!(state.take_matching(&token), Some(1));
    }

    #[test]
    fn generation_overflow_refuses_a_new_claim() {
        let mut state = HostClaimSlotState::<u32>::new();
        state.register(irq(1)).unwrap();
        state.claim_generation = u64::MAX;

        assert_eq!(state.reserve_claim(irq(1)), Err(IrqError::Busy));
    }
}
