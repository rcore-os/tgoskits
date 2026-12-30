//! One exclusive lease and at most one in-flight claim per physical source.

use core::{
    mem,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_sync::RawSpinLock;

use super::{CpuId, IrqError, IrqId};

// Reserve a new identity on every acquisition, even for the same slot and IRQ.
// Neither slot moves nor allocator address reuse can make old bindings current.
static NEXT_IDENTITY: AtomicUsize = AtomicUsize::new(1);

/// Identity used to compare an installed route with an incoming claim.
/// A binding grants neither control of the host line nor completion rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostIrqBinding {
    irq: IrqId,
    identity: usize,
    receiver: CpuId,
}

impl HostIrqBinding {
    /// Returns the only host CPU that may receive this source.
    pub const fn receiver(self) -> CpuId {
        self.receiver
    }

    /// Returns the complete controller and source identity.
    pub const fn irq(self) -> IrqId {
        self.irq
    }
}

/// Exclusive right to release this registration after all claims retire.
#[derive(Debug)]
#[must_use = "release the slot after masking and draining the line"]
pub struct HostSlotLease(HostIrqBinding);

impl HostSlotLease {
    /// Identifies this registration to its guest route.
    pub const fn binding(&self) -> HostIrqBinding {
        self.0
    }
}

/// Single-use capability issued only after the slot accepts a claim.
#[derive(Debug)]
#[must_use = "complete the claim or return this token to its issuer"]
pub struct ExternalClaimToken {
    binding: HostIrqBinding,
    generation: u64,
}

impl ExternalClaimToken {
    /// Identifies the issuing slot, its lease and the full host IRQ.
    pub const fn binding(&self) -> HostIrqBinding {
        self.binding
    }

    /// Returns the original physical interrupt identity.
    pub const fn irq(&self) -> IrqId {
        self.binding.irq
    }

    /// Returns the original capability to a caller when no slot is available.
    pub fn reject(self, error: IrqError) -> ClaimCompletionError {
        ClaimCompletionError { token: self, error }
    }
}

/// Failed completion retaining the unique right to retry it.
#[derive(Debug)]
#[must_use = "retain the returned token for recovery"]
pub struct ClaimCompletionError {
    token: ExternalClaimToken,
    error: IrqError,
}

impl ClaimCompletionError {
    /// Recovers ownership and the reason the operation failed.
    pub fn into_parts(self) -> (ExternalClaimToken, IrqError) {
        (self.token, self.error)
    }
}

/// Why no token was issued for a hardware acknowledgement.
#[derive(Debug, Eq, PartialEq)]
pub enum ClaimRejection<C> {
    /// No matching slot can take ownership. The caller still owns this claim.
    Unclaimed(C),
    /// A controller returned a second outstanding request for the bound
    /// source. Both owners stay frozen until reset. If the slot was already
    /// isolated, return the excess acknowledgement without authorizing EOI.
    Quarantined(Option<C>),
}

/// Platform-owned, IRQ-safe storage for one non-copyable controller transaction.
pub struct HostClaimSlot<C> {
    state: RawSpinLock<SlotState<C>>,
}

struct SlotState<C> {
    binding: Option<HostIrqBinding>,
    generation: u64,
    claim: Claim<C>,
}

enum Claim<C> {
    Empty,
    Held(C),
    // The ingress returned the token. Only the issuing platform can retry
    // local completion before releasing the slot.
    Returned(C),
    Completing,
    // The controller broke the one-request-per-gateway invariant. An EOI
    // for either owner could release the wrong request.
    Conflict { _first: C, _second: C },
}

impl<C> Default for HostClaimSlot<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> HostClaimSlot<C> {
    /// Creates a vacant slot suitable for static storage.
    pub const fn new() -> Self {
        Self {
            state: RawSpinLock::new(SlotState {
                binding: None,
                generation: 0,
                claim: Claim::Empty,
            }),
        }
    }

    /// Binds a nonzero source once. A later lease receives a fresh identity.
    pub fn acquire(&self, irq: IrqId, receiver: CpuId) -> Result<HostSlotLease, IrqError> {
        if irq.hwirq.0 == 0 {
            return Err(IrqError::InvalidIrq);
        }
        let mut state = self.state.lock_irqsave();
        if state.binding.is_some() {
            return Err(IrqError::Busy);
        }
        let identity = NEXT_IDENTITY
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| IrqError::NoMemory)?;
        let binding = HostIrqBinding {
            irq,
            identity,
            receiver,
        };
        state.binding = Some(binding);
        state.generation = 0;
        Ok(HostSlotLease(binding))
    }

    /// Invalidates only this lease. A failed release leaves it live for retry.
    pub fn release(&self, lease: &mut HostSlotLease) -> Result<(), IrqError> {
        let mut state = self.state.lock_irqsave();
        if state.binding != Some(lease.binding()) {
            return Err(IrqError::InvalidIrq);
        }
        if !matches!(state.claim, Claim::Empty) {
            return Err(IrqError::Busy);
        }
        state.binding = None;
        Ok(())
    }

    /// Stores the physical owner and issues one token. A foreign IRQ
    /// returns its original port untouched. Two outstanding acknowledgements
    /// of the same physical line quarantine the slot until platform reset.
    pub fn issue_claim(
        &self,
        irq: IrqId,
        claim: C,
    ) -> Result<ExternalClaimToken, ClaimRejection<C>> {
        let mut state = self.state.lock_irqsave();
        let Some(binding) = state.binding.filter(|key| key.irq == irq) else {
            return Err(ClaimRejection::Unclaimed(claim));
        };
        match state.claim {
            Claim::Empty => {}
            Claim::Completing => return Err(ClaimRejection::Unclaimed(claim)),
            Claim::Conflict { .. } => return Err(ClaimRejection::Quarantined(Some(claim))),
            Claim::Held(_) | Claim::Returned(_) => {
                let (Claim::Held(first) | Claim::Returned(first)) =
                    mem::replace(&mut state.claim, Claim::Empty)
                else {
                    unreachable!("same slot lock protects both owners")
                };
                state.claim = Claim::Conflict {
                    _first: first,
                    _second: claim,
                };
                return Err(ClaimRejection::Quarantined(None));
            }
        }
        let Some(generation) = state.generation.checked_add(1) else {
            return Err(ClaimRejection::Unclaimed(claim));
        };
        state.generation = generation;
        state.claim = Claim::Held(claim);
        Ok(ExternalClaimToken {
            binding,
            generation,
        })
    }

    /// Checks the live issuing slot and generation before guest publication.
    pub fn owns(&self, token: &ExternalClaimToken) -> bool {
        self.state.lock_irqsave().validate(token).is_ok()
    }

    /// Returns a refused ingress to its original synchronous completion path.
    pub fn recover_claim(&self, token: ExternalClaimToken) -> Result<C, ClaimCompletionError> {
        self.take(token, Claim::Empty).map(|(_, claim)| claim)
    }

    /// Takes back a rejected token without making the hardware owner
    /// available to another guest. Invalid tokens retain their original rights.
    pub fn return_claim(&self, token: ExternalClaimToken) -> Result<(), ClaimCompletionError> {
        let mut state = self.state.lock_irqsave();
        if let Err(error) = state.validate(&token) {
            return Err(token.reject(error));
        }
        let Claim::Held(claim) = mem::replace(&mut state.claim, Claim::Empty) else {
            unreachable!("validated the held claim under the slot lock")
        };
        state.claim = Claim::Returned(claim);
        Ok(())
    }

    /// Completes a refused ingress locally. A hardware failure leaves the
    /// same owner in the slot for a retry during teardown. A token still
    /// held by the guest cannot be completed through this path.
    pub fn finish_returned(
        &self,
        binding: HostIrqBinding,
        complete: impl FnOnce(C) -> Result<(), C>,
    ) -> Result<(), IrqError> {
        let claim = {
            let mut state = self.state.lock_irqsave();
            if state.binding != Some(binding) {
                return Err(IrqError::InvalidIrq);
            }
            match state.claim {
                Claim::Empty => return Ok(()),
                Claim::Returned(_) => {}
                _ => return Err(IrqError::Busy),
            }
            let Claim::Returned(claim) = mem::replace(&mut state.claim, Claim::Completing) else {
                unreachable!("checked returned owner under lock")
            };
            claim
        };
        self.finish(complete(claim), Claim::Returned)
    }

    /// Completes through the saved controller port outside the slot lock.
    /// Release and further claims remain excluded until the operation returns.
    pub fn complete_claim(
        &self,
        token: ExternalClaimToken,
        complete: impl FnOnce(C) -> Result<(), C>,
    ) -> Result<(), ClaimCompletionError> {
        let (token, claim) = self.take(token, Claim::Completing)?;
        self.finish(complete(claim), Claim::Held)
            .map_err(|error| token.reject(error))
    }

    fn finish(&self, result: Result<(), C>, retry: fn(C) -> Claim<C>) -> Result<(), IrqError> {
        let mut state = self.state.lock_irqsave();
        debug_assert!(matches!(state.claim, Claim::Completing));
        match result {
            Ok(()) => {
                state.claim = Claim::Empty;
                Ok(())
            }
            Err(claim) => {
                state.claim = retry(claim);
                Err(IrqError::Controller)
            }
        }
    }

    fn take(
        &self,
        token: ExternalClaimToken,
        next: Claim<C>,
    ) -> Result<(ExternalClaimToken, C), ClaimCompletionError> {
        let mut state = self.state.lock_irqsave();
        if let Err(error) = state.validate(&token) {
            return Err(token.reject(error));
        }
        let Claim::Held(claim) = mem::replace(&mut state.claim, next) else {
            unreachable!("validated the held claim under the slot lock")
        };
        Ok((token, claim))
    }
}

impl<C> SlotState<C> {
    fn validate(&self, token: &ExternalClaimToken) -> Result<(), IrqError> {
        if self.binding != Some(token.binding) || self.generation != token.generation {
            return Err(IrqError::InvalidIrq);
        }
        match self.claim {
            Claim::Held(_) => Ok(()),
            Claim::Conflict { .. } => Err(IrqError::Busy),
            _ => Err(IrqError::InvalidIrq),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HwIrq, IrqDomainId};

    const IRQ: IrqId = IrqId::new(IrqDomainId(3), HwIrq(10));

    #[test]
    fn rejection_recovers_only_the_issuing_slot_and_current_generation() {
        let slot = HostClaimSlot::new();
        let other = HostClaimSlot::new();
        let mut owner = slot.acquire(IRQ, CpuId(0)).unwrap();
        let mut peer = other.acquire(IRQ, CpuId(0)).unwrap();
        assert!(matches!(slot.acquire(IRQ, CpuId(0)), Err(IrqError::Busy)));
        let foreign = IrqId::new(IrqDomainId(4), IRQ.hwirq);
        assert_eq!(
            slot.issue_claim(foreign, 41).unwrap_err(),
            ClaimRejection::Unclaimed(41)
        );
        let token = slot.issue_claim(IRQ, 42).unwrap();
        let parallel = other.issue_claim(IRQ, 43).unwrap();
        let (token, error) = other.recover_claim(token).unwrap_err().into_parts();
        assert_eq!(error, IrqError::InvalidIrq);
        assert_eq!(other.recover_claim(parallel).unwrap(), 43);
        assert_eq!(slot.release(&mut peer), Err(IrqError::InvalidIrq));
        other.release(&mut peer).unwrap();

        // Only this private module can construct a malformed generation.
        let stale = ExternalClaimToken {
            binding: token.binding(),
            generation: token.generation,
        };
        assert_eq!(slot.recover_claim(token).unwrap(), 42);
        let next = slot.issue_claim(IRQ, 44).unwrap();
        assert!(!slot.owns(&stale));
        let (_, error) = slot
            .complete_claim(stale, |_| panic!("stale completion"))
            .unwrap_err()
            .into_parts();
        assert_eq!(error, IrqError::InvalidIrq);
        assert_eq!(slot.recover_claim(next).unwrap(), 44);
        slot.release(&mut owner).unwrap();
        let mut renewed = slot.acquire(IRQ, CpuId(0)).unwrap();
        assert_eq!(slot.release(&mut owner), Err(IrqError::InvalidIrq));
        slot.state.lock_irqsave().generation = u64::MAX;
        assert_eq!(
            slot.issue_claim(IRQ, 45).unwrap_err(),
            ClaimRejection::Unclaimed(45)
        );
        slot.release(&mut renewed).unwrap();
    }

    #[test]
    fn conflicting_hardware_claims_never_complete_or_reopen_the_source() {
        use core::sync::atomic::AtomicUsize;

        struct Owner<'a>(&'a AtomicUsize);
        impl Drop for Owner<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let drops = AtomicUsize::new(0);
        let slot = HostClaimSlot::new();
        let mut lease = slot.acquire(IRQ, CpuId(1)).unwrap();
        let first = slot.issue_claim(IRQ, Owner(&drops)).ok().unwrap();
        assert!(slot.issue_claim(IRQ, Owner(&drops)).is_err());
        assert_eq!(
            drops.load(Ordering::Relaxed),
            0,
            "duplicate claim would EOI the live source"
        );
        assert!(!slot.owns(&first));
        let (first, error) = slot
            .complete_claim(first, |_| panic!("ambiguous EOI"))
            .unwrap_err()
            .into_parts();
        assert_eq!(error, IrqError::Busy);
        assert!(slot.recover_claim(first).is_err());
        assert_eq!(slot.release(&mut lease), Err(IrqError::Busy));
        assert_eq!(drops.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn failed_completion_restores_the_same_owner_and_never_holds_the_slot_lock() {
        let slot = HostClaimSlot::new();
        let mut lease = slot.acquire(IRQ, CpuId(0)).unwrap();
        let token = slot.issue_claim(IRQ, (2, 10)).unwrap();
        assert_eq!(slot.release(&mut lease), Err(IrqError::Busy));
        let failure = slot
            .complete_claim(token, |claim| {
                assert_eq!(slot.release(&mut lease), Err(IrqError::Busy));
                assert_eq!(
                    slot.issue_claim(IRQ, (3, 10)).unwrap_err(),
                    ClaimRejection::Unclaimed((3, 10))
                );
                Err(claim)
            })
            .unwrap_err();
        let (token, error) = failure.into_parts();
        assert_eq!(error, IrqError::Controller);
        assert!(slot.owns(&token));
        slot.complete_claim(token, |claim| {
            assert_eq!(claim, (2, 10));
            Ok(())
        })
        .unwrap();
        let returned = slot.issue_claim(IRQ, (3, 10)).unwrap();
        assert_eq!(
            slot.finish_returned(lease.binding(), |_| panic!("guest still owns token")),
            Err(IrqError::Busy)
        );
        slot.return_claim(returned).unwrap();
        assert_eq!(
            slot.finish_returned(lease.binding(), Err),
            Err(IrqError::Controller)
        );
        assert_eq!(slot.release(&mut lease), Err(IrqError::Busy));
        slot.finish_returned(lease.binding(), |claim| {
            assert_eq!(claim, (3, 10));
            assert_eq!(slot.release(&mut lease), Err(IrqError::Busy));
            Ok(())
        })
        .unwrap();
        slot.finish_returned(lease.binding(), |_| panic!("duplicate completion"))
            .unwrap();
        slot.release(&mut lease).unwrap();
        assert_eq!(
            slot.issue_claim(IRQ, (4, 10)).unwrap_err(),
            ClaimRejection::Unclaimed((4, 10))
        );
    }
}
