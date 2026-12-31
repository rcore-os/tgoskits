//! Explicit, retryable rollback. No controller operation is delegated to Drop.

use alloc::boxed::Box;
use core::mem;

use super::{Change, FaultedLine, Registry, Transaction};
use crate::{
    CpuId, CpuMask, IrqAffinity, IrqError, IrqFault, IrqHandle, IrqId, IrqOps, IrqScope,
    descriptor::{Descriptor, LineStateSnapshot},
};

pub(super) enum UndoAction {
    None,
    Remove(IrqHandle),
    Enable(IrqHandle, bool),
}

pub(super) struct Rollback {
    pub(super) fresh: bool,
    pub(super) before: LineStateSnapshot,
    pub(super) target: IrqAffinity,
    pub(super) touched: LineStateSnapshot,
    // must_mask covers writes that may have admitted more interrupts.
    // entries survives a successful mask until both the CPU entry barrier
    // and the infallible in-flight wait finish. Never infer it from target,
    // which records the *original* destination throughout rollback.
    pub(super) must_mask: LineStateSnapshot,
    pub(super) entries: Option<CpuMask>,
    pub(super) reachable: Option<CpuMask>,
    pub(super) deferred: Option<CpuId>,
    pub(super) restore_target: bool,
    pub(super) action: UndoAction,
}

impl Rollback {
    pub(super) fn new(desc: &Descriptor) -> Self {
        Self {
            fresh: false,
            before: desc.applied,
            target: desc.global_affinity,
            touched: LineStateSnapshot::default(),
            must_mask: LineStateSnapshot::default(),
            entries: None,
            reachable: None,
            deferred: None,
            restore_target: false,
            action: UndoAction::None,
        }
    }
}

impl<O: IrqOps> Transaction<'_, O> {
    pub(super) fn abort(self, cause: IrqError) -> IrqError {
        if self.undo.touched.lines().next().is_none()
            && !self.undo.restore_target
            && matches!(self.undo.action, UndoAction::None)
        {
            // A rejected snapshot never changed hardware or published an
            // action. Do not close a live dispatch path even momentarily.
            self.release_reservation();
            return cause;
        }
        self.suppress_withdrawn();
        if self.scope == IrqScope::Global
            && let Some(mask_error) = self.mask_error
        {
            return self.quarantine(cause, mask_error);
        }
        self.recover(cause).err().unwrap_or(cause)
    }

    fn suppress_withdrawn(&self) {
        self.with_descriptor(|desc| {
            if let UndoAction::Remove(handle) | UndoAction::Enable(handle, false) = self.undo.action
            {
                // Queued walkers retain their storage but must skip the withdrawn action.
                desc.set_action_enabled(handle, false);
                if self.scope == IrqScope::Global {
                    desc.change.updating().admitted = CpuMask::empty();
                }
            }
            if matches!(self.scope, IrqScope::PerCpu { .. }) {
                // Also guard a failed disable before restoring the old action
                // on siblings. A failing mask may have left its CPU armed.
                let admitted = &mut desc.change.updating().admitted;
                for cpu in self.undo.must_mask.lines().flatten() {
                    admitted.remove(cpu);
                }
            }
        });
    }

    pub(in crate::registry) fn retry(registry: &Registry<O>, irq: IrqId) -> Result<(), IrqError> {
        let faulted = registry.with_state(|state| {
            let desc = state.get_mut(irq).ok_or(IrqError::NotFound)?;
            let reservation = match &desc.change {
                Change::Idle => return Err(IrqError::NotFound),
                Change::Updating(_) => return Err(IrqError::Busy),
                Change::Faulted(saved) => Change::Updating(saved.reservation),
            };
            let Change::Faulted(saved) = mem::replace(&mut desc.change, reservation) else {
                unreachable!("checked under the metadata lock")
            };
            Ok(saved)
        })?;
        let FaultedLine {
            fault,
            rollback,
            scope,
            ..
        } = *faulted;
        let tx = Transaction {
            registry,
            irq,
            scope,
            target: rollback.target,
            policy: None,
            applied: rollback.before,
            undo: rollback,
            mask_error: None,
        };
        tx.recover(fault.cause)
    }

    fn recover(mut self, cause: IrqError) -> Result<(), IrqError> {
        if let Err(error) = self.restore() {
            return Err(self.quarantine(cause, error));
        }
        self.release_reservation();
        Ok(())
    }

    fn release_reservation(&self) {
        self.registry
            .release_reservation(self.irq, self.undo.fresh, |applied| {
                *applied = self.undo.before;
            });
    }

    fn restore(&mut self) -> Result<(), IrqError> {
        if matches!(self.scope, IrqScope::PerCpu { .. }) {
            return self.restore_local();
        }
        self.drain()?;
        self.restore_action();
        if self.undo.restore_target {
            self.restore_route()?;
        }
        self.publish_target(self.undo.target);
        self.restore_global_enable()
    }

    fn restore_action(&mut self) {
        match mem::replace(&mut self.undo.action, UndoAction::None) {
            UndoAction::Remove(handle) => self.detach_and_drain(handle),
            UndoAction::Enable(handle, enabled) => {
                self.with_descriptor(|desc| desc.set_action_enabled(handle, enabled));
            }
            UndoAction::None => {}
        }
    }

    fn restore_local(&mut self) -> Result<(), IrqError> {
        // A failed mask remains pending until an explicit retry. Independent
        // siblings can still finish, including a partially taken snapshot.
        let mut failure = self.mask_error;
        if failure.is_none() {
            for line in self.undo.must_mask.lines() {
                if let Err(error) = self.write_line(line, false) {
                    failure.get_or_insert(error);
                }
            }
        }
        // A failed disable can span other CPUs that never needed a write.
        // Restore their owner now. Retain withdrawn storage until masked.
        if failure.is_none() || !matches!(self.undo.action, UndoAction::Remove(_)) {
            self.restore_action();
        }
        for cpu in self.undo.touched.lines().flatten() {
            let line = Some(cpu);
            if self.undo.must_mask.get(line) {
                continue;
            }
            // A controller can deliver before the unmask call returns.
            self.with_descriptor(|desc| desc.change.updating().admitted.insert(cpu));
            if self.undo.before.get(line)
                && let Err(error) = self.write_line(line, true)
            {
                self.with_descriptor(|desc| desc.change.updating().admitted.remove(cpu));
                failure.get_or_insert(error);
                // A failed write may have enabled this CPU. write_line
                // records a failed compensating mask for the next retry.
                let _ = self.write_line(line, false);
                continue;
            }
            self.undo.must_mask.set(line, false);
            self.undo.touched.set(line, false);
        }
        failure.map_or(Ok(()), Err)
    }

    fn restore_route(&mut self) -> Result<(), IrqError> {
        self.registry.ops.set_affinity(self.irq, self.undo.target)?;
        let actual = self.registry.ops.global_state(self.irq)?;
        if actual.affinity != self.undo.target || actual.enabled {
            if actual.enabled {
                self.undo.must_mask.set(None, true);
                self.drain()?;
            }
            return Err(IrqError::Controller);
        }
        self.undo.restore_target = false;
        Ok(())
    }

    fn restore_global_enable(&mut self) -> Result<(), IrqError> {
        // The old boot CPU may have become ready while a tentative route
        // was published. Its one online event could not see the old target.
        if let Some(cpu) = self.undo.deferred
            && !self
                .registry
                .with_state(|state| state.starting_cpus.contains(cpu))
            && self.registry.ops.cpu_online(cpu)
        {
            self.undo.before.set(None, true);
            self.undo.touched.set(None, true);
        }
        if self.undo.touched.get(None) && self.undo.before.get(None) {
            self.record_receivers(self.undo.target)?;
            if let Err(error) = self.write_line(None, true) {
                // The old target may itself have accepted a claim. Preserve
                // its pending drain on timeout and record mask errors apart
                // from the failure to restore the enable.
                if let Err(sync_error) = self.drain()
                    && self.mask_error.is_none()
                {
                    return Err(sync_error);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    fn quarantine(self, cause: IrqError, recovery: IrqError) -> IrqError {
        let fault = IrqFault {
            cause,
            recovery,
            mask_error: self.mask_error,
        };
        let reservation = self.with_descriptor(|desc| {
            let active = desc.change.updating();
            if matches!(self.scope, IrqScope::PerCpu { .. }) {
                for cpu in self.undo.touched.lines().flatten() {
                    active.admitted.remove(cpu);
                }
                return *active;
            }
            active.admitted = active
                .admitted
                .intersection(self.undo.entries.unwrap_or_default());
            if self.mask_error.is_none() && self.undo.entries.is_none() {
                // Only after both drains may the temporary CPU go offline
                // while a failed route write still needs the old owner.
                active.targets = CpuMask::empty();
                if self.undo.before.get(None) || !desc.head.is_null() {
                    super::add_target(&mut active.targets, self.undo.target);
                }
            }
            *active
        });
        let saved = Box::new(FaultedLine {
            fault,
            rollback: self.undo,
            scope: self.scope,
            reservation,
        });
        self.registry.with_state(|state| {
            state.get_mut(self.irq).expect("reserved descriptor").change = Change::Faulted(saved);
        });
        log::error!("IRQ {irq:?} quarantined: {fault:?}", irq = self.irq);
        IrqError::Quarantined
    }
}

impl<O: IrqOps> Registry<O> {
    // Both failed transactions and successful exclusive owners return
    // through this commit. Drop any unneeded descriptor outside the lock.
    pub(super) fn release_reservation(
        &self,
        irq: IrqId,
        fresh: bool,
        restore: impl FnOnce(&mut LineStateSnapshot),
    ) {
        let retired = self.with_state(|state| {
            let index = state.position(irq).expect("reserved descriptor");
            if fresh {
                return Some(state.descriptors.remove(index));
            }
            let desc = &mut state.descriptors[index];
            restore(&mut desc.applied);
            desc.change = Change::Idle;
            None
        });
        drop(retired);
    }
}
