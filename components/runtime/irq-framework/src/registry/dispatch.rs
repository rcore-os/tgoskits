//! Dispatch reservations pin the action chain across controller completion.
//! Closing admission blocks new generations but never strands a queued one.

use core::ptr;

use ax_atomic::Ordering;

use super::{Registry, RegistryState};
use crate::{
    CpuId, IrqContext, IrqError, IrqExecution, IrqId, IrqOps, IrqOrigin, IrqOutcome, IrqReturn,
    IrqScope,
    action::Action,
    descriptor::action_matches_cpu,
    threaded::{DeferredActivation, MAX_DISPATCH_CPUS, PendingDispatch},
};

impl<O: IrqOps> Registry<O> {
    /// Dispatches an IRQ on the given CPU.
    pub fn dispatch(&self, irq: IrqId, cpu: CpuId, origin: IrqOrigin) -> IrqOutcome {
        let Some(head) = self.begin_dispatch(irq, cpu) else {
            return IrqOutcome::default();
        };
        let _guard = DispatchGuard {
            registry: self,
            irq,
        };

        Self::dispatch_actions(head, IrqContext { irq, cpu, origin })
    }

    /// Publishes one IRQ occurrence without allocating. Each descriptor owns
    /// one queue node. Repeated global messages stay on the first worker.
    /// A CPU-local message cannot be queued and returns [`IrqError::Unsupported`].
    ///
    /// The owner must have a dispatcher before acknowledging the source.
    /// An audited hard handler returns a pinned dispatch to the caller.
    pub fn publish_threaded(
        &self,
        irq: IrqId,
        cpu: CpuId,
        activation: DeferredActivation,
    ) -> Result<ThreadedRoute<ThreadedIrq<'_, O>>, IrqError> {
        if cpu.0 >= MAX_DISPATCH_CPUS {
            return Err(IrqError::InvalidCpu);
        }
        self.with_state(|state| {
            let Some(descriptor) = state.get_mut(irq) else {
                return Ok(ThreadedRoute::Unclaimed);
            };
            if !descriptor.admits_dispatch(cpu) {
                return Ok(ThreadedRoute::Unclaimed);
            }
            if descriptor.hard_handler {
                descriptor.in_flight += 1;
                return Ok(ThreadedRoute::Immediate(self.retain_dispatch(
                    IrqContext {
                        irq,
                        cpu,
                        origin: IrqOrigin::Kernel,
                    },
                    descriptor.head.expose_provenance(),
                )));
            }
            // A single pending CPU cannot identify the receiver of each
            // counted message. Shared actions all have the same scope class.
            if activation == DeferredActivation::Message {
                let Some(action) = descriptor.actions().next() else {
                    return Ok(ThreadedRoute::Unclaimed);
                };
                if matches!(action.scope, IrqScope::PerCpu { .. }) {
                    return Err(IrqError::Unsupported);
                }
            }
            if let Some(pending) = &mut descriptor.pending {
                if pending.activation != DeferredActivation::Message
                    || activation != DeferredActivation::Message
                {
                    return Err(IrqError::Busy);
                }
                pending.count = pending.count.checked_add(1).ok_or(IrqError::Busy)?;
                return Ok(ThreadedRoute::Queued(pending.cpu));
            }
            // The pending node holds a reference to this action generation.
            descriptor.in_flight += 1;
            descriptor.pending = Some(PendingDispatch {
                activation,
                cpu,
                head: descriptor.head.expose_provenance(),
                count: 1,
            });
            state.push_ready(cpu, irq);
            Ok(ThreadedRoute::Queued(cpu))
        })
    }

    /// Claims one callback and its retained activation on the current CPU.
    pub fn take_threaded(&self, cpu: CpuId) -> Option<(ThreadedIrq<'_, O>, DeferredActivation)> {
        assert_eq!(cpu, self.ops.current_cpu());
        self.with_state(|state| {
            let irq = state.pop_ready(cpu)?;
            let descriptor = state.get_mut(irq).expect("queued descriptor");
            let mut pending = descriptor
                .pending
                .take()
                .expect("queued IRQ has an activation");
            pending.count -= 1;
            if pending.count != 0 {
                // One reference stays with the next message. The claim
                // owns a separate reference until its callbacks finish.
                descriptor.in_flight += 1;
                descriptor.pending = Some(pending);
                state.push_ready(cpu, irq);
            }
            Some((
                self.retain_dispatch(
                    IrqContext {
                        irq,
                        cpu,
                        origin: IrqOrigin::Kernel,
                    },
                    pending.head,
                ),
                pending.activation,
            ))
        })
    }

    fn retain_dispatch(&self, context: IrqContext, head: usize) -> ThreadedIrq<'_, O> {
        ThreadedIrq {
            ran: false,
            _reservation: DispatchGuard {
                registry: self,
                irq: context.irq,
            },
            head,
            context,
        }
    }

    fn dispatch_actions(head: *mut Action, ctx: IrqContext) -> IrqOutcome {
        let mut outcome = IrqOutcome::default();
        let mut next = head;
        while !next.is_null() {
            // SAFETY: the dispatch reservation pins every existing link
            // until the walker and controller completion have both returned.
            let action = unsafe { &*next };
            next = action.next;
            if action.detached.load(Ordering::Acquire)
                || !action.enabled.load(Ordering::Acquire)
                || !action_matches_cpu(action.scope, ctx.cpu)
            {
                continue;
            }

            let Some(_guard) = ActionRunGuard::enter(action) else {
                continue;
            };

            outcome.called += 1;
            match action.call(ctx) {
                IrqReturn::Unhandled => {}
                IrqReturn::Handled => outcome.handled = true,
                IrqReturn::Wake => {
                    outcome.handled = true;
                    outcome.wake = true;
                }
            }
        }

        outcome
    }

    fn begin_dispatch(&self, irq: IrqId, cpu: CpuId) -> Option<*mut Action> {
        self.with_state(|state| {
            let descriptor = state.get_mut(irq)?;
            if !descriptor.admits_dispatch(cpu) {
                return None;
            }
            descriptor.in_flight += 1;
            Some(descriptor.head)
        })
    }

    fn end_dispatch(&self, irq: IrqId) {
        self.with_state(|state| {
            state.get_mut(irq).expect("pinned descriptor").in_flight -= 1;
        });
    }
}

impl RegistryState {
    // A sorted descriptor table may move entries on insertion. Queue links
    // use the stable IRQ identity and never point into that table.
    fn push_ready(&mut self, cpu: CpuId, irq: IrqId) {
        if let Some(last) = self.ready[cpu.0].last {
            self.get_mut(last).expect("queued tail").next_ready = Some(irq);
        } else {
            self.ready[cpu.0].first = Some(irq);
        }
        self.ready[cpu.0].last = Some(irq);
    }

    fn pop_ready(&mut self, cpu: CpuId) -> Option<IrqId> {
        let irq = self.ready.get(cpu.0)?.first?;
        let next = self.get_mut(irq).expect("queued head").next_ready.take();
        let ready = &mut self.ready[cpu.0];
        ready.first = next;
        if next.is_none() {
            ready.last = None;
        }
        Some(irq)
    }
}

/// Owners selected by the controller's task-capable dispatcher.
pub enum ThreadedRoute<D> {
    /// The source has no registered action.
    Unclaimed,
    /// The scheduler must notify this CPU to run the pending callback.
    Queued(CpuId),
    /// An audited hard handler must capture this IRQ before returning.
    Immediate(D),
}

/// A pinned dispatch generation reserved for an IRQ worker.
#[must_use = "dispatch the acknowledgement before releasing its reservation"]
pub struct ThreadedIrq<'a, O: IrqOps> {
    _reservation: DispatchGuard<'a, O>,
    ran: bool,
    head: usize,
    context: IrqContext,
}

impl<O: IrqOps> ThreadedIrq<'_, O> {
    /// Returns the callback's registered interrupt.
    pub const fn irq(&self) -> IrqId {
        self.context.irq
    }

    /// Runs the selected action generation on its owning CPU, then completes
    /// the physical activation before allowing registration teardown.
    pub fn run<E>(
        mut self,
        complete: impl FnOnce() -> Result<(), E>,
    ) -> Result<IrqOutcome, (Self, E)> {
        assert_eq!(
            self.context.cpu,
            self._reservation.registry.ops.current_cpu()
        );
        let outcome = if self.ran {
            IrqOutcome::default()
        } else {
            self.ran = true;
            let head = ptr::with_exposed_provenance_mut(self.head);
            Registry::<O>::dispatch_actions(head, self.context)
        };
        match complete() {
            Ok(()) => Ok(outcome),
            Err(error) => Err((self, error)),
        }
    }
}

struct DispatchGuard<'a, O: IrqOps> {
    registry: &'a Registry<O>,
    irq: IrqId,
}

struct ActionRunGuard<'a> {
    action: &'a Action,
}

impl<'a> ActionRunGuard<'a> {
    fn enter(action: &'a Action) -> Option<Self> {
        match action.execution {
            IrqExecution::Concurrent => Some(Self { action }),
            IrqExecution::NonReentrant => action
                .running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .ok()
                .map(|_| Self { action }),
        }
    }
}

impl Drop for ActionRunGuard<'_> {
    fn drop(&mut self) {
        if self.action.execution == IrqExecution::NonReentrant {
            self.action.running.store(false, Ordering::Release);
        }
    }
}

impl<O: IrqOps> Drop for DispatchGuard<'_, O> {
    fn drop(&mut self) {
        self.registry.end_dispatch(self.irq);
    }
}
