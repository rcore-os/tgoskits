//! One physical acknowledgement and its logical dispatch identity.
use super::{IrqId, ipi_irq, route::ResolvedIrq};
use crate::{arch::Plat, common::PlatOp};

#[must_use = "dropping ActiveIrq completes the interrupt in the interrupt controller"]
/// An acknowledged interrupt whose controller completion runs when dropped.
pub struct ActiveIrq {
    // Field order keeps the route pinned until hardware completion.
    inner: <Plat as PlatOp>::ActiveIrq,
    resolved: ResolvedIrq,
}

/// Begins one controller transaction, resolves the logical dispatch ID and
/// pins the route until the hardware acknowledgement finishes. Spurious or
/// closed routes never dispatch. A rejected claim completes on this CPU.
pub fn handle_irq(raw: usize, dispatch: impl FnOnce(&mut ActiveIrq)) -> Option<IrqId> {
    if !super::topology::runtime_ready() {
        return None;
    }
    let inner = Plat::begin_irq(raw)?;
    let resolved = Plat::resolve_active_irq(Plat::active_irq_id(&inner))?;
    let mut active = ActiveIrq { inner, resolved };
    dispatch(&mut active);
    Some(active.id())
}

impl ActiveIrq {
    /// Returns the framework IRQ identifier after resolving any route from the
    /// controller-visible parent IRQ to its leaf IRQ.
    pub fn id(&self) -> IrqId {
        self.resolved.id
    }

    /// Returns whether the claimed interrupt originates from a host controller
    /// whose lines the active hypervisor backend may forward to a guest.
    ///
    /// The answer comes from the claim transaction itself; it never queries the
    /// domain registry from the hard-IRQ path.
    pub fn is_guest_forwardable(&self) -> bool {
        Plat::active_irq_is_guest_forwardable(&self.inner)
    }

    /// Acknowledges the controller state that must be cleared before an IPI
    /// handler may make its logical delivery edge reusable.
    ///
    /// The remaining controller completion, if any, is still owned by this
    /// token and is performed when it is dropped.
    pub fn acknowledge_ipi(&mut self) {
        debug_assert_eq!(self.id(), ipi_irq());
        Plat::acknowledge_ipi(&mut self.inner);
    }

    /// Transfers the unique external IRQ owner to a guest route. A rejected claim
    /// is put back before host dispatch, so normal RAII completion and the
    /// original controller context remain intact.
    #[cfg(target_arch = "riscv64")]
    pub fn forward_external(
        &mut self,
        publish: impl FnOnce(RiscvExternalIrqClaim) -> Result<(), RiscvExternalIrqClaim>,
    ) -> bool {
        if self.id() != self.inner.id() {
            return false;
        }
        self.inner.forward_external(|inner| {
            publish(RiscvExternalIrqClaim { inner }).map_err(|rejected| rejected.inner)
        })
    }
}

/// A detached RISC-V PLIC or APLIC claim whose completion may run on another CPU.
///
/// The type is opaque on purpose. Consumers can read the host IRQ identity,
/// move the value into a pre-registered slot, or drop it to complete the
/// original claim; they cannot rewrite the context/source identity.
#[cfg(target_arch = "riscv64")]
#[must_use = "dropping a detached claim completes it through the original port"]
pub struct RiscvExternalIrqClaim {
    inner: crate::arch::ExternalIrqClaim,
}

#[cfg(target_arch = "riscv64")]
impl RiscvExternalIrqClaim {
    /// Returns the complete host IRQ identity of the claimed transaction.
    pub fn id(&self) -> IrqId {
        self.inner.id()
    }

    /// Attempts the hardware completion while keeping the claim recoverable.
    ///
    /// On failure the original claim is returned so a fixed platform slot can
    /// retain it for a retry. A retry after the completion register was
    /// written only repairs the temporary route. Dropping the returned
    /// claim makes one best-effort attempt at its unfinished steps.
    pub fn complete(self) -> Result<(), Self> {
        match self.inner.try_complete() {
            Ok(()) => Ok(()),
            Err(inner) => Err(Self { inner }),
        }
    }
}
