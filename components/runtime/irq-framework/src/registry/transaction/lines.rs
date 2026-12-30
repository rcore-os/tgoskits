//! Hardware access and delayed activation. No registry lock is held when
//! calling an IRQ controller or running a thunk on a remote processor.

use super::{Registry, Transaction};
use crate::{CpuId, CpuMask, IrqAffinity, IrqError, IrqId, IrqLineState, IrqOps, IrqScope};

impl<O: IrqOps> Transaction<'_, O> {
    pub(super) fn snapshot_global(&mut self) -> Result<(), IrqError> {
        let state = match self.registry.ops.global_state(self.irq) {
            Err(IrqError::Unsupported)
                if self.target == IrqAffinity::Any && self.undo.target == IrqAffinity::Any =>
            {
                // Default-only platforms can still provide reversible masking.
                IrqLineState {
                    affinity: IrqAffinity::Any,
                    enabled: self.registry.ops.is_enabled(self.irq, None)?,
                }
            }
            result => result?,
        };
        if let IrqAffinity::Fixed(cpu) = state.affinity {
            if cpu.0 >= CpuMask::CAPACITY {
                return Err(IrqError::InvalidCpu);
            }
            if state.enabled
                && self
                    .registry
                    .with_state(|s| s.unavailable_global_targets.contains(cpu))
            {
                return Err(IrqError::CpuOffline);
            }
        }
        self.undo.target = state.affinity;
        self.undo.before.set(None, state.enabled);
        self.applied.set(None, state.enabled);
        Ok(())
    }

    pub(super) fn snapshot_local(
        &mut self,
        requested: CpuMask,
        first: bool,
    ) -> Result<(), IrqError> {
        // Disabled actions still own their CPUs. The reservation keeps this
        // set stable while the controller is queried outside the lock.
        let owned = self.with_descriptor(|desc| {
            desc.actions()
                .fold(CpuMask::empty(), |owned, action| match action.scope {
                    IrqScope::PerCpu { cpus } => owned.union(cpus),
                    IrqScope::Global => unreachable!("validated local descriptor"),
                })
        });
        for cpu in requested.without(owned).iter() {
            if !self.registry.ops.cpu_online(cpu) {
                continue;
            }
            let line = Some(cpu);
            let enabled = match self.registry.ops.is_enabled(self.irq, line) {
                Ok(enabled) => enabled,
                // Per-CPU timer and IPI enables belong to the local runtime.
                Err(IrqError::Unsupported) => self.applied.get(line),
                Err(error) => return Err(error),
            };
            self.undo.before.set(line, enabled);
            self.applied.set(line, enabled);
            if first && enabled {
                self.write_line(line, false)?;
            }
        }
        Ok(())
    }

    pub(super) fn apply_desired(&mut self) -> Result<(), IrqError> {
        self.apply_lines(self.scope.lines())
    }

    pub(super) fn apply_lines(
        &mut self,
        lines: impl Iterator<Item = Option<CpuId>>,
    ) -> Result<(), IrqError> {
        let (desired, starting) = self.registry.with_state(|state| {
            let desc = state.get(self.irq).expect("reserved descriptor");
            (desc.desired, state.starting_cpus)
        });
        for line in lines {
            let enabled = desired.get(line);
            if self.applied.get(line) == enabled {
                continue;
            }
            if let Some(cpu) = line {
                if !self.registry.ops.cpu_online(cpu) {
                    continue;
                }
            } else if enabled && let IrqAffinity::Fixed(cpu) = self.target {
                if starting.contains(cpu) {
                    continue;
                }
                if !self.registry.ops.cpu_online(cpu) {
                    return Err(IrqError::CpuOffline);
                }
            }
            if line.is_none() && enabled {
                self.record_receivers(self.target)?;
            }
            self.write_line(line, enabled)?;
        }
        Ok(())
    }

    pub(super) fn write_line(
        &mut self,
        line: Option<CpuId>,
        enabled: bool,
    ) -> Result<(), IrqError> {
        self.undo.touched.set(line, true);
        // A failed unmask can still have admitted an interrupt. Do not
        // release any published callback before masking and draining it.
        self.undo.must_mask.set(line, true);
        let result = self
            .registry
            .set_controller_enabled(self.irq, line, enabled);
        if !enabled {
            if let Err(error) = result {
                self.mask_error = Some(error);
            } else {
                self.undo.must_mask.set(line, false);
            }
        }
        result?;
        self.applied.set(line, enabled);
        Ok(())
    }
}

impl<O: IrqOps> Registry<O> {
    pub(in crate::registry) fn activate_pending(&self, cpu: CpuId) -> Result<(), IrqError> {
        // The desired/applied delta is the pending set. A disable or free
        // cancels it without leaving a second pending action list to clear.
        let mut cursor = None;
        loop {
            let next = self.with_state(|state| {
                let start = state.descriptors.partition_point(|d| Some(d.irq) <= cursor);
                for desc in &mut state.descriptors[start..] {
                    let local = desc.desired.get(Some(cpu)) && !desc.applied.get(Some(cpu));
                    let global = desc.global_affinity == IrqAffinity::Fixed(cpu)
                        && desc.desired.get(None)
                        && !desc.applied.get(None);
                    if !local && !global {
                        continue;
                    }
                    desc.change.check_idle()?;
                    let scope = if local {
                        IrqScope::PerCpu {
                            cpus: CpuMask::from_cpu(cpu),
                        }
                    } else {
                        IrqScope::Global
                    };
                    return Ok(Some(Transaction::begin(
                        self,
                        desc,
                        scope,
                        desc.global_affinity,
                    )));
                }
                Ok(None)
            });
            match next {
                Ok(Some(mut tx)) => {
                    cursor = Some(tx.irq);
                    let result = tx.apply_desired();
                    tx.finish(result)?;
                }
                Ok(None) => return Ok(()),
                Err(IrqError::Busy) => self.ops.wait_for_dispatch(),
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn set_controller_enabled(
        &self,
        irq: IrqId,
        cpu: Option<CpuId>,
        enabled: bool,
    ) -> Result<(), IrqError> {
        let Some(cpu) = cpu else {
            return self.ops.set_enabled(irq, None, enabled);
        };
        // Only the synchronous CPU bridge can keep the local decision
        // and the controller write on the same CPU.
        if self.ops.in_irq_context() && cpu != self.ops.current_cpu() {
            return Err(IrqError::InIrqContext);
        }
        let mut request = CpuEnable {
            ops: &self.ops,
            irq,
            cpu,
            enabled,
            result: Ok(()),
        };
        self.ops.run_on_cpu_sync(
            cpu,
            enable_on_cpu::<O>,
            (&mut request as *mut CpuEnable<'_, O>).cast(),
        )?;
        request.result
    }
}

struct CpuEnable<'a, O> {
    ops: &'a O,
    irq: IrqId,
    cpu: CpuId,
    enabled: bool,
    result: Result<(), IrqError>,
}

unsafe fn enable_on_cpu<O: IrqOps>(arg: *mut ()) {
    // SAFETY: run_on_cpu_sync holds the matching stack request exclusively
    // for this invocation and returns only after the target has finished.
    let request = unsafe { &mut *arg.cast::<CpuEnable<'_, O>>() };
    request.result = request
        .ops
        .set_enabled(request.irq, Some(request.cpu), request.enabled);
}
