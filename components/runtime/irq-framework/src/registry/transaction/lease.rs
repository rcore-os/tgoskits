//! An exclusive controller user that dispatches outside the action list.

use super::{Registry, Transaction, add_target};
use crate::{CpuId, CpuMask, IrqAffinity, IrqError, IrqId, IrqOps, IrqScope};

/// Exclusive access to an otherwise unused, masked global interrupt.
///
/// This pins the receiver and any saved fixed target. The platform owns
/// programming, shutdown and restoration or retirement of the hardware.
/// Dropping this value without explicit release keeps the line unavailable.
#[must_use = "retain the reservation until hardware and claims are quiescent"]
pub struct GlobalIrqReservation<'a, O: IrqOps> {
    registry: &'a Registry<O>,
    irq: IrqId,
    cpu: CpuId,
    fresh: bool,
}

impl<O: IrqOps> Registry<O> {
    /// Reserves a global line in task context, draining possible old entries
    /// without programming the controller. Any host action, even a disabled
    /// one, or an enabled unmanaged source prevents acquisition.
    pub fn reserve_global(
        &self,
        irq: IrqId,
        cpu: CpuId,
    ) -> Result<GlobalIrqReservation<'_, O>, IrqError> {
        self.check_context()?;
        let plan = self.plan_lease(irq, cpu)?;
        let reachable = plan.reachable()?;
        let mut tx = self.reserve_line(irq, IrqScope::Global, &plan, |state| {
            if let Some(desc) = state.get(irq) {
                desc.change.check_idle()?;
                if !desc.head.is_null() {
                    return Err(IrqError::Busy);
                }
            }
            Ok(())
        })?;
        if let Err(error) = tx.prepare_lease(reachable) {
            return Err(tx.abort(error));
        }
        Ok(tx.into_reservation(cpu))
    }
}

impl<'a, O: IrqOps> Transaction<'a, O> {
    fn prepare_lease(&mut self, reachable: CpuMask) -> Result<(), IrqError> {
        self.snapshot_global()?;
        if self.applied.get(None) {
            return Err(IrqError::Busy);
        }
        // An unmanaged forwarder may have used any reachable CPU, even
        // outside housekeeping. Only the lease and its saved fixed route
        // need to pin CPUs after the old entries have retired.
        let receivers = match self.undo.target {
            IrqAffinity::Any => reachable,
            IrqAffinity::Fixed(cpu) => reachable.union(CpuMask::from_cpu(cpu)),
        };
        self.drain_receivers(receivers)?;
        self.with_descriptor(|desc| {
            let targets = &mut desc.change.updating().targets;
            *targets = CpuMask::empty();
            add_target(targets, self.target);
            if self.undo.target != IrqAffinity::Any {
                add_target(targets, self.undo.target);
            }
        });
        Ok(())
    }

    // Leave Change::Updating in place. Only the token can return it to Idle.
    fn into_reservation(self, cpu: CpuId) -> GlobalIrqReservation<'a, O> {
        GlobalIrqReservation {
            registry: self.registry,
            irq: self.irq,
            cpu,
            fresh: self.undo.fresh,
        }
    }
}

impl<O: IrqOps> GlobalIrqReservation<'_, O> {
    /// Fences earlier controller acknowledgements on the reserved CPU.
    /// Call from task context after masking. A timeout retains ownership.
    pub fn synchronize_entry(&self) -> Result<(), IrqError> {
        self.registry.check_context()?;
        self.registry.ops.synchronize_entry(self.irq, self.cpu)
    }

    /// Returns the descriptor after the owner has drained all claims and
    /// released the masked hardware. Never changes a route or reopens a
    /// retired source at the controller.
    pub fn release(self) {
        self.registry
            .release_reservation(self.irq, self.fresh, |applied| {
                applied.set(None, false);
            });
    }
}
