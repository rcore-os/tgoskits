//! RISC-V hypervisor physical-PLIC lifecycle extension.
//!
//! The platform owns the pre-registered host slot that keeps one real PLIC
//! claim alive. AxVM never receives the claim itself: it receives an opaque
//! [`RiscvPlicClaimToken`] that names the complete host IRQ and the claim
//! generation. The token cannot be copied, so only one path can hand the claim
//! back for completion.

use super::{IrqError, IrqId};

/// Explicit guest-to-host binding for one guest-owned physical PLIC line.
///
/// The dynamic platform issues the binding when a guest route is registered.
/// It names the complete host [`IrqId`], never a bare source number. Host slots
/// are registered once for the platform lifetime, so the host identity is the
/// complete binding; a reused hardware line gets a new claim generation on
/// every claim, not a new registration identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostPlicBinding {
    irq: IrqId,
}

impl HostPlicBinding {
    /// Builds the binding for one registered platform slot.
    ///
    /// Only the dynamic platform issues bindings; guest owners receive them
    /// from [`RiscvHvIrqIf::register_guest_plic_irq`].
    #[doc(hidden)]
    pub const fn new(irq: IrqId) -> Self {
        Self { irq }
    }

    /// Returns the complete host IRQ identity protected by this binding.
    pub const fn irq(&self) -> IrqId {
        self.irq
    }
}

/// One-shot completion capability for a claim held in a platform host slot.
///
/// The token is neither `Copy` nor `Clone` and does not contain the claim. It
/// is only a completion index: the platform still owns the unique claim and
/// checks the host IRQ and claim generation before taking it out of the slot.
#[derive(Debug, Eq, PartialEq)]
pub struct RiscvPlicClaimToken {
    binding: HostPlicBinding,
    generation: u64,
}

impl RiscvPlicClaimToken {
    /// Builds the token a platform slot issues after it has accepted a claim.
    ///
    /// The generation distinguishes this claim from an earlier or later claim
    /// on the same host line. The constructor is an implementation detail of
    /// the platform's host-claim registry.
    #[doc(hidden)]
    pub const fn new(binding: HostPlicBinding, generation: u64) -> Self {
        Self {
            binding,
            generation,
        }
    }

    /// Returns the host IRQ identity of the claim this token can complete.
    pub const fn irq(&self) -> IrqId {
        self.binding.irq
    }

    /// Returns the guest binding the token was issued for.
    pub const fn binding(&self) -> HostPlicBinding {
        self.binding
    }

    /// Returns the claim generation the token was issued for.
    #[doc(hidden)]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

/// Failed completion of one claim token.
///
/// The token is returned to its caller so a drain or guest EOI path can keep
/// the unique completion owner instead of turning a failed stop into a later
/// successful no-op.
#[derive(Debug)]
pub struct RiscvPlicClaimCompletionError {
    token: RiscvPlicClaimToken,
    error: IrqError,
}

impl RiscvPlicClaimCompletionError {
    /// Builds one failed completion result.
    ///
    /// Only the platform's host-claim registry constructs this value.
    #[doc(hidden)]
    pub const fn new(token: RiscvPlicClaimToken, error: IrqError) -> Self {
        Self { token, error }
    }

    /// Splits the failure into the original token and its error.
    pub fn into_parts(self) -> (RiscvPlicClaimToken, IrqError) {
        (self.token, self.error)
    }
}

/// Fixed IRQ-safe ingress implemented by the hypervisor runtime.
///
/// The dynamic platform invokes this interface only after it has accepted the
/// matching host PLIC claim into its slot. Implementations must perform no
/// allocation, VM lookup, ordinary-lock acquisition, or subscriber callback.
/// Returning the token unchanged is the only failure: the platform then
/// retrieves the same claim and completes it locally.
#[ax_crate_interface::def_interface]
pub trait RiscvHvIrqSink {
    /// Publishes one detached host PLIC claim to its pre-registered VM binding.
    fn publish_physical_plic_claim(token: RiscvPlicClaimToken) -> Result<(), RiscvPlicClaimToken>;
}

/// Publishes one detached host PLIC claim to the fixed hypervisor ingress.
///
/// On failure the original token is returned so the platform keeps the claim.
#[inline]
pub fn publish_physical_plic_claim(token: RiscvPlicClaimToken) -> Result<(), RiscvPlicClaimToken> {
    ax_crate_interface::call_interface!(RiscvHvIrqSink::publish_physical_plic_claim, token)
}

/// Dynamic-platform operations for guest-owned physical PLIC sources.
///
/// Every method carries the complete host identity (or the binding/token
/// derived from it); a bare source number is only accepted where firmware
/// configuration still has to resolve it once.
#[def_plat_interface]
pub trait RiscvHvIrqIf {
    /// Resolves one firmware PLIC source to its host IRQ identity.
    ///
    /// The single-PLIC restriction of the hypervisor passthrough path is
    /// enforced here: ambiguity, an unregistered domain or a source outside
    /// the controller capacity is rejected before a VM binding exists.
    fn resolve_guest_plic_source(source: u32) -> Result<IrqId, IrqError>;

    /// Registers the host slot for one resolved guest PLIC line.
    fn register_guest_plic_irq(irq: IrqId) -> Result<HostPlicBinding, IrqError>;

    /// Routes and enables one physical source after the VM binding is ready.
    fn activate_guest_plic_irq(binding: HostPlicBinding, target_cpu: usize)
    -> Result<(), IrqError>;

    /// Disables one guest-owned physical source and restores host affinity.
    fn deactivate_guest_plic_irq(binding: HostPlicBinding) -> Result<(), IrqError>;

    /// Consumes one claim token and completes the host claim it names.
    ///
    /// A stale, duplicated or mismatched token is rejected without completing
    /// any other claim, and the token is returned so the caller retains the
    /// only completion owner for a later retry.
    fn complete_guest_plic_claim(
        token: RiscvPlicClaimToken,
    ) -> Result<(), RiscvPlicClaimCompletionError>;
}
