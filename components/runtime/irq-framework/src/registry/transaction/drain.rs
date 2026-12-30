//! Fence a published global route before replacing its target or last owner.

use super::{Transaction, add_target};
use crate::{CpuMask, IrqAffinity, IrqError, IrqOps};

impl<O: IrqOps> Transaction<'_, O> {
    pub(super) fn quiesce(&mut self) -> Result<(), IrqError> {
        let receivers = self.receivers(self.undo.target)?;
        self.drain_receivers(receivers)
    }

    pub(super) fn drain_receivers(&mut self, receivers: CpuMask) -> Result<(), IrqError> {
        // Narrow the initial reservation only once we know *all* possible
        // prior receivers. A lease can require more than the saved route.
        let mut targets = receivers;
        add_target(&mut targets, self.target);
        add_target(&mut targets, self.undo.target);
        self.with_descriptor(|desc| {
            let active = desc.change.updating();
            active.targets = targets;
            active.admitted = receivers;
        });
        self.undo.entries = Some(receivers);
        if self.applied.get(None) {
            self.undo.must_mask.set(None, true);
        }
        let result = self.drain();
        if result.is_err() && self.mask_error.is_none() {
            // The forward path has not changed the route or withdrawn an
            // owner. Cancel the handoff and restore enables with admission
            // still open. A rollback of a published route cannot do this.
            self.undo.entries = None;
        }
        result
    }

    /// Record the actual destination before unmask, even if the write fails.
    pub(super) fn record_receivers(&mut self, target: IrqAffinity) -> Result<(), IrqError> {
        self.undo.entries = Some(self.receivers(target)?);
        Ok(())
    }

    fn receivers(&mut self, target: IrqAffinity) -> Result<CpuMask, IrqError> {
        if let IrqAffinity::Fixed(cpu) = target {
            return Ok(CpuMask::from_cpu(cpu));
        }
        if let Some(reachable) = self.undo.reachable {
            return Ok(reachable);
        }
        // Unconstrained Default placement may have skipped capability
        // discovery. Without individual routing, fence every online CPU.
        let reachable = match self.registry.ops.reachable_cpus(self.irq) {
            Ok(mask) if !mask.is_empty() => mask,
            Ok(_) | Err(IrqError::Unsupported) => CpuMask::all(),
            Err(error) => return Err(error),
        };
        self.undo.reachable = Some(reachable);
        Ok(reachable)
    }

    pub(super) fn drain(&mut self) -> Result<(), IrqError> {
        for line in self.undo.must_mask.lines() {
            self.write_line(line, false)?;
        }
        let Some(receivers) = self.undo.entries else {
            return Ok(());
        };
        // Masking stops new hardware delivery only. Keep the published
        // action callable until all pre-mask claims have reached dispatch.
        let ops = &self.registry.ops;
        for cpu in receivers.iter().filter(|&cpu| ops.cpu_online(cpu)) {
            ops.synchronize_entry(self.irq, cpu)?;
        }
        self.with_descriptor(|desc| desc.change.updating().admitted = CpuMask::empty());
        self.wait_for_dispatch();
        self.undo.entries = None;
        Ok(())
    }
}
