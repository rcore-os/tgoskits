//! IRQ registration and lifetime. Metadata operations only select, reserve,
//! publish and detach. Hardware calls and waits run after releasing the lock.

use alloc::{boxed::Box, vec::Vec};
use core::{cell::UnsafeCell, mem};

#[cfg(not(target_has_atomic = "64"))]
use ax_atomic::AtomicExt;
use ax_atomic::{AtomicU64, Ordering};

use crate::{
    CpuId, CpuMask, IrqAffinity, IrqError, IrqExecution, IrqFault, IrqHandle, IrqId, IrqOps,
    IrqPlacement, IrqRequest, IrqScope, IrqStatus,
    action::Action,
    descriptor::Descriptor,
    lock::MetadataLock,
    threaded::{DispatchQueue, MAX_DISPATCH_CPUS},
};

mod dispatch;
mod placement;
mod transaction;

pub use dispatch::{ThreadedIrq, ThreadedRoute};
pub(crate) use transaction::Change;
pub use transaction::GlobalIrqReservation;
use transaction::Transaction;

/// Dynamic IRQ registry. There is one descriptor per complete IRQ identity.
pub struct Registry<O: IrqOps> {
    ops: O,
    lock: MetadataLock,
    state: UnsafeCell<RegistryState>,
    housekeeping: Option<HousekeepingIrqs>,
}

// SAFETY: the registry owns all linked boxes and their Send callbacks. Moving
// it exclusively cannot invalidate the boxes or any outstanding borrower.
unsafe impl<O: IrqOps + Send> Send for Registry<O> {}
// SAFETY: only with_state borrows the metadata. A dispatch reservation pins
// the action links while outside the lock. Concurrent handlers are Sync and
// FnMut handlers require an exclusive run guard. Platform calls require Sync.
unsafe impl<O: IrqOps + Sync> Sync for Registry<O> {}

struct RegistryState {
    descriptors: Vec<Descriptor>,
    ready: [DispatchQueue; MAX_DISPATCH_CPUS],
    starting_cpus: CpuMask,
    unavailable_global_targets: CpuMask,
}

#[derive(Clone, Copy)]
struct HousekeepingIrqs {
    cpus: CpuMask,
    default_cpu: CpuId,
}

// Handles can be passed between registries. Never reuse an action generation,
// even after a failed registration or teardown of the original registry.
static NEXT_ACTION: AtomicU64 = AtomicU64::new(1);

impl<O: IrqOps> Registry<O> {
    /// Creates an empty registry.
    pub fn new(ops: O) -> Self {
        Self {
            ops,
            lock: MetadataLock::new(),
            state: UnsafeCell::new(RegistryState {
                descriptors: Vec::new(),
                ready: core::array::from_fn(|_| DispatchQueue::default()),
                starting_cpus: CpuMask::empty(),
                unavailable_global_targets: CpuMask::empty(),
            }),
            housekeeping: None,
        }
    }

    /// Confines global routes to the housekeeping set for the registry's
    /// lifetime. CPU-local interrupt actions retain their own hardware scope.
    pub fn with_housekeeping(ops: O, cpus: CpuMask, default_cpu: CpuId) -> Result<Self, IrqError> {
        if !cpus.contains(default_cpu) {
            return Err(IrqError::InvalidCpu);
        }
        let mut registry = Self::new(ops);
        registry.housekeeping = Some(HousekeepingIrqs { cpus, default_cpu });
        Ok(registry)
    }

    /// Registers one action and applies its requested enable state atomically
    /// with respect to other control operations. A first global registration
    /// may wait for prior CPU entries even on a masked line. Call without
    /// handler locks and allow reciprocal IPIs when other CPUs are online.
    /// Returns [`IrqError::Busy`] on a conflicting change or if a shared
    /// append would overlap queued messages, even for a disabled action.
    /// Nothing is registered on rejection. Let the worker drain in task
    /// context, then build a new request for a retry. A persistent backlog
    /// can keep returning `Busy`. Never spin under a lock or wait for the
    /// current worker to drain its own queue.
    pub fn request(&self, irq: IrqId, mut request: IrqRequest) -> Result<IrqHandle, IrqError> {
        self.check_context()?;
        validate_request(&request)?;
        self.retry_retired(irq)?;
        let plan = self.plan_request(irq, &request)?;
        let id = NEXT_ACTION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| IrqError::NoMemory)?;
        let action = Box::new(Action::new(id, &mut request));
        let handle = IrqHandle { irq, id };

        let mut tx = self.reserve_line(irq, request.scope, &plan, |state| {
            if state.shared_target(irq, &request)? != plan.shared {
                return Err(IrqError::Busy);
            }
            Ok(())
        })?;
        let result = tx.apply_registration(action, &request, &plan);
        tx.finish(result)?;
        Ok(handle)
    }

    /// Changes only the caller's placement requirement. Other fixed owners
    /// are binding. Live migration waits for old dispatchers, including queued
    /// activations, before programming and publishing the new destination.
    pub fn set_affinity(&self, handle: IrqHandle, policy: IrqPlacement) -> Result<(), IrqError> {
        self.check_context()?;
        let plan = self.plan_migration(handle, policy)?;
        let mut tx = self.reserve_migration(handle, policy, &plan)?;
        let result = tx.apply_migration(&plan);
        tx.finish(result)
    }

    /// Returns the effective route, including preference fallback.
    pub fn affinity(&self, handle: IrqHandle) -> Result<IrqAffinity, IrqError> {
        self.with_state(|state| {
            let desc = state.descriptor(handle.irq)?;
            if desc.action(handle)?.scope != IrqScope::Global {
                return Err(IrqError::InvalidIrq);
            }
            desc.change.check_healthy()?;
            Ok(desc.global_affinity)
        })
    }

    /// Enables this action. Boot-time activation may wait for the chosen CPU.
    pub fn enable(&self, handle: IrqHandle) -> Result<(), IrqError> {
        self.change_enabled(handle, true)
    }

    /// Disables this action without disturbing other enabled sharers.
    pub fn disable(&self, handle: IrqHandle) -> Result<(), IrqError> {
        self.change_enabled(handle, false)
    }

    fn change_enabled(&self, handle: IrqHandle, enabled: bool) -> Result<(), IrqError> {
        let mut tx = self.reserve_action(handle)?;
        let result = tx.apply_enabled(handle, enabled);
        tx.finish(result)
    }

    /// Disables and detaches one registration. A successful return guarantees
    /// its callback and any retained dispatch generation have retired.
    /// The last global owner also waits for earlier hardware entries before
    /// the number can be reused, even when it was already disabled. As for
    /// registration, the caller must allow reciprocal interrupt delivery.
    pub fn free(&self, handle: IrqHandle) -> Result<(), IrqError> {
        let mut tx = self.reserve_action(handle)?;
        let result = tx.apply_free(handle);
        tx.finish(result)
    }

    /// Permanently relinquishes a device registration. Unlike [`Self::free`],
    /// the caller must stop using the handle even on failure. Until release
    /// succeeds, the registry retains the action and its routing constraints.
    /// Disable and synchronize first if the device backing must be reclaimed.
    pub fn retire(&self, handle: IrqHandle) -> Result<(), IrqError> {
        if let Err(error) = self.free(handle) {
            self.with_state(|state| {
                if let Some(desc) = state.get(handle.irq)
                    && let Ok(action) = desc.action(handle)
                {
                    action.retirement_pending.set(true);
                }
            });
            return Err(error);
        }
        Ok(())
    }

    /// Retries only terminal releases on this line, in task context. A new
    /// registration also runs this before considering shared constraints.
    pub fn retry_retired(&self, irq: IrqId) -> Result<(), IrqError> {
        while let Some(handle) = self.with_state(|state| {
            let action = state
                .get(irq)?
                .actions()
                .find(|a| a.retirement_pending.get())?;
            Some(IrqHandle { irq, id: action.id })
        }) {
            self.free(handle)?;
        }
        Ok(())
    }

    /// Waits until no dispatch is in flight. Disable first to stop new calls.
    pub fn synchronize(&self, handle: IrqHandle) -> Result<(), IrqError> {
        self.check_context()?;
        loop {
            let in_flight = self.with_state(|state| {
                let desc = state.descriptor(handle.irq)?;
                desc.action(handle)?;
                Ok::<_, IrqError>(desc.in_flight)
            })?;
            if in_flight == 0 {
                return Ok(());
            }
            self.ops.wait_for_dispatch();
        }
    }

    /// Gets the cause and rollback error even when registration returned no handle.
    pub fn fault(&self, irq: IrqId) -> Option<IrqFault> {
        self.with_state(|state| state.get(irq)?.change.fault())
    }

    /// Retries the saved rollback. No policy or replacement action is accepted.
    /// Control changes stay blocked until recovery succeeds. Unaffected
    /// and already restored per-CPU lines can continue dispatching.
    pub fn retry_recovery(&self, irq: IrqId) -> Result<(), IrqError> {
        self.check_context()?;
        Transaction::retry(self, irq)
    }

    /// Returns a best-effort snapshot. Platform queries run outside the
    /// metadata lock and may reflect a more recent controller transition.
    pub fn status(&self, handle: IrqHandle) -> Result<IrqStatus, IrqError> {
        let (scope, applied, mut status) = self.with_state(|state| {
            let desc = state.descriptor(handle.irq)?;
            let action = desc.action(handle)?;
            desc.change.check_healthy()?;
            Ok::<_, IrqError>((
                action.scope,
                desc.applied,
                IrqStatus {
                    action_enabled: action.enabled.load(Ordering::Acquire),
                    line_enabled: false,
                    pending: false,
                    in_service: false,
                    in_flight: desc.in_flight,
                    action_running: action.running.load(Ordering::Acquire),
                },
            ))
        })?;
        let cpu = (scope != IrqScope::Global).then(|| self.ops.current_cpu());
        let reported = |result, fallback| match result {
            Err(IrqError::Unsupported) => Ok(fallback),
            other => other,
        };
        status.line_enabled = reported(self.ops.is_enabled(handle.irq, cpu), applied.get(cpu))?;
        status.pending = reported(self.ops.is_pending(handle.irq, cpu), false)?;
        status.in_service = reported(self.ops.is_in_service(handle.irq, cpu), false)?;
        Ok(status)
    }

    /// Declares the set of CPUs which will enter IRQ service during boot.
    /// Call before the first registration and before marking CPUs online.
    pub fn prepare_boot_cpus(&self, cpus: CpuMask) -> Result<(), IrqError> {
        self.with_state(|state| {
            if !state.descriptors.is_empty() || !state.starting_cpus.is_empty() {
                return Err(IrqError::Busy);
            }
            state.starting_cpus = cpus;
            Ok(())
        })
    }

    /// Closes global route admission under the same metadata lock that
    /// protects registration, migration and live targets. Never waits on I/O.
    pub fn close_global_target(&self, cpu: CpuId) -> Result<(), IrqError> {
        if cpu.0 >= CpuMask::CAPACITY {
            return Err(IrqError::InvalidCpu);
        }
        self.with_state(|state| {
            if self.housekeeping.is_some_and(|hk| cpu == hk.default_cpu)
                || state.descriptors.iter().any(|desc| desc.needs_cpu(cpu))
            {
                return Err(IrqError::Busy);
            }
            state.unavailable_global_targets.insert(cpu);
            Ok(())
        })
    }

    /// Reopens global route admission on a bootstrapped CPU.
    pub fn reopen_global_target(&self, cpu: CpuId) {
        self.with_state(|state| state.unavailable_global_targets.remove(cpu));
    }

    /// Applies pending local and deferred global enables for a newly online CPU.
    pub fn cpu_online(&self, cpu: CpuId) -> Result<(), IrqError> {
        if cpu.0 >= CpuMask::CAPACITY {
            return Err(IrqError::InvalidCpu);
        }
        if !self.ops.cpu_online(cpu) {
            return Err(IrqError::CpuOffline);
        }
        self.with_state(|state| state.starting_cpus.remove(cpu));
        self.activate_pending(cpu)
    }

    /// Checks that a platform CPU has already gone offline.
    pub fn cpu_offline(&self, cpu: CpuId) -> Result<(), IrqError> {
        if self.ops.cpu_online(cpu) {
            return Err(IrqError::Unsupported);
        }
        self.close_global_target(cpu)
    }

    fn check_context(&self) -> Result<(), IrqError> {
        if self.ops.in_irq_context() {
            Err(IrqError::InIrqContext)
        } else {
            Ok(())
        }
    }

    fn with_state<T>(&self, f: impl FnOnce(&mut RegistryState) -> T) -> T {
        let _guard = self.lock.guard(&self.ops);
        // SAFETY: the IRQ-saving metadata lock grants exclusive access for
        // this closure. Its result cannot borrow any protected field.
        f(unsafe { &mut *self.state.get() })
    }

    // Only a new descriptor can require table growth. Prepare the replacement
    // vector outside the lock and return the old allocation for unlocked drop.
    fn prepare_capacity(&self, irq: IrqId) -> Result<Vec<Descriptor>, IrqError> {
        let capacity = self.with_state(|state| {
            let table = &state.descriptors;
            if table.len() == table.capacity() && state.get(irq).is_none() {
                table.len().saturating_mul(2).max(4)
            } else {
                0
            }
        });
        let mut spare = Vec::new();
        spare
            .try_reserve_exact(capacity)
            .map_err(|_| IrqError::NoMemory)?;
        Ok(spare)
    }
}

fn validate_request(request: &IrqRequest) -> Result<(), IrqError> {
    if request.execution == IrqExecution::Concurrent && !request.supports_concurrent() {
        return Err(IrqError::Busy);
    }
    if let IrqScope::PerCpu { cpus } = request.scope {
        if cpus.is_empty() {
            return Err(IrqError::InvalidCpu);
        }
        if request.placement != IrqPlacement::Default {
            return Err(IrqError::InvalidIrq);
        }
    }
    Ok(())
}

impl RegistryState {
    fn position(&self, irq: IrqId) -> Result<usize, usize> {
        self.descriptors.binary_search_by_key(&irq, |desc| desc.irq)
    }

    fn get(&self, irq: IrqId) -> Option<&Descriptor> {
        self.position(irq).ok().map(|i| &self.descriptors[i])
    }

    fn get_mut(&mut self, irq: IrqId) -> Option<&mut Descriptor> {
        self.position(irq).ok().map(|i| &mut self.descriptors[i])
    }

    fn descriptor(&self, irq: IrqId) -> Result<&Descriptor, IrqError> {
        self.get(irq).ok_or(IrqError::NotFound)
    }

    fn insert_descriptor(
        &mut self,
        irq: IrqId,
        spare: &mut Vec<Descriptor>,
    ) -> Option<&mut Descriptor> {
        let index = match self.position(irq) {
            Ok(index) => index,
            Err(index) => {
                let table = &mut self.descriptors;
                if table.len() == table.capacity() {
                    if spare.capacity() <= table.len() {
                        return None;
                    }
                    spare.append(table);
                    mem::swap(spare, table);
                }
                table.insert(index, Descriptor::new(irq));
                index
            }
        };
        Some(&mut self.descriptors[index])
    }
}
