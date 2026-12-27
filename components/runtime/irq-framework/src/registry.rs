mod placement;

use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::{
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    CpuId, CpuMask, IrqAffinity, IrqContext, IrqError, IrqExecution, IrqHandle, IrqId, IrqOps,
    IrqOrigin, IrqOutcome, IrqPlacement, IrqRequest, IrqReturn, IrqScope, IrqStatus,
    action::Action,
    descriptor::{Descriptor, action_matches_cpu, recompute_scope_line_desired},
    lock::MetadataLock,
    threaded::{DeferredActivation, DispatchQueue, MAX_DISPATCH_CPUS, PendingDispatch},
};

/// Dynamic IRQ registry.
pub struct Registry<O: IrqOps> {
    ops: O,
    lock: MetadataLock,
    next_id: AtomicU64,
    state: UnsafeCell<RegistryState>,
    housekeeping: Option<HousekeepingIrqs>,
}

// SAFETY: linked actions own Send callbacks. Metadata and intrusive links
// travel with the registry and are only mutated under the IRQ-saving lock.
unsafe impl<O: IrqOps + Send> Send for Registry<O> {}
// SAFETY: the lock serializes metadata, dispatch pins each action generation,
// and operations on the shared platform adapter may run concurrently.
unsafe impl<O: IrqOps + Sync> Sync for Registry<O> {}

struct RegistryState {
    descriptors: Vec<Descriptor>,
    descriptor_ids: BTreeMap<IrqId, usize>,
    ready: [DispatchQueue; MAX_DISPATCH_CPUS],
    starting_cpus: CpuMask,
    unavailable_global_targets: CpuMask,
}

impl RegistryState {
    fn new() -> Self {
        Self {
            descriptors: Vec::new(),
            descriptor_ids: BTreeMap::new(),
            ready: core::array::from_fn(|_| DispatchQueue::default()),
            starting_cpus: CpuMask::empty(),
            unavailable_global_targets: CpuMask::empty(),
        }
    }

    fn insert_action(
        &mut self,
        irq: IrqId,
        request: &IrqRequest,
        plan: placement::Placement,
        action: *mut Action,
    ) -> Result<(), IrqError> {
        if self.shared_target(irq, request)? != plan.shared {
            return Err(IrqError::Busy);
        }
        if let IrqAffinity::Fixed(cpu) = plan.affinity
            && self.unavailable_global_targets.contains(cpu)
        {
            return Err(IrqError::CpuOffline);
        }
        let index = *self.descriptor_ids.entry(irq).or_insert_with(|| {
            let index = self.descriptors.len();
            self.descriptors.push(Descriptor::new(irq, request));
            index
        });
        let descriptor = &mut self.descriptors[index];
        if plan.shared.is_none() {
            descriptor.start_line(request, plan.affinity);
        }
        // SAFETY: the fresh box has not escaped. Existing dispatchers only
        // walk the previous head and cannot see this link until publication.
        unsafe { (*action).next = descriptor.head };
        descriptor.head = action;
        recompute_scope_line_desired(descriptor, request.scope);
        Ok(())
    }

    fn push_ready(&mut self, cpu: CpuId, index: usize) {
        let ready = &mut self.ready[cpu.0];
        if let Some(last) = ready.last {
            self.descriptors[last].next_ready = Some(index);
        } else {
            ready.first = Some(index);
        }
        ready.last = Some(index);
    }

    fn pop_ready(&mut self, cpu: CpuId) -> Option<usize> {
        let ready = self.ready.get_mut(cpu.0)?;
        let index = ready.first?;
        ready.first = self.descriptors[index].next_ready.take();
        if ready.first.is_none() {
            ready.last = None;
        }
        Some(index)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HousekeepingIrqs {
    cpus: CpuMask,
    default_cpu: CpuId,
}

impl<O: IrqOps> Registry<O> {
    /// Creates an empty registry.
    pub fn new(ops: O) -> Self {
        Self {
            ops,
            lock: MetadataLock::new(),
            next_id: AtomicU64::new(1),
            state: UnsafeCell::new(RegistryState::new()),
            housekeeping: None,
        }
    }

    /// Creates a registry with global hardware routes confined to housekeeping.
    ///
    /// This contract is fixed before any IRQ actions are registered. CPU-local
    /// interrupt actions have their own hardware scope and use their owning CPU.
    pub fn with_housekeeping(ops: O, cpus: CpuMask, default_cpu: CpuId) -> Result<Self, IrqError> {
        if !cpus.contains(default_cpu) {
            return Err(IrqError::InvalidCpu);
        }
        let mut registry = Self::new(ops);
        registry.housekeeping = Some(HousekeepingIrqs { cpus, default_cpu });
        Ok(registry)
    }

    fn with_state<T>(&self, f: impl FnOnce(&mut RegistryState) -> T) -> T {
        let _guard = self.lock.guard(&self.ops);
        // SAFETY: the lock exclusively guards registry metadata for the
        // closure. Its result cannot borrow the state after unlocking.
        f(unsafe { &mut *self.state.get() })
    }

    /// Declares the logical CPUs that will enter the IRQ runtime during boot.
    /// Call once before the first registration and before marking CPUs online.
    pub fn prepare_boot_cpus(&self, cpus: CpuMask) -> Result<(), IrqError> {
        self.with_state(|state| {
            if !state.descriptors.is_empty() || !state.starting_cpus.is_empty() {
                return Err(IrqError::Busy);
            }
            state.starting_cpus = cpus;
            Ok(())
        })
    }

    /// Closes admission of global IRQ routes on a CPU before it goes offline.
    ///
    /// The default IRQ target or an owner with live routes must remain online.
    pub fn close_global_target(&self, cpu: CpuId) -> Result<(), IrqError> {
        if cpu.0 >= CpuMask::CAPACITY {
            return Err(IrqError::InvalidCpu);
        }
        let irq_state = self.lock.lock(&self.ops);
        // SAFETY: the metadata lock exclusively owns descriptor and target state.
        let state = unsafe { &mut *self.state.get() };
        let busy = self.housekeeping.is_some_and(|hk| cpu == hk.default_cpu)
            || state.descriptors.iter().any(|descriptor| {
                descriptor.global_affinity == IrqAffinity::Fixed(cpu)
                    && descriptor.actions().any(|action| {
                        // SAFETY: the descriptor lock pins linked actions.
                        let action = unsafe { &*action };
                        action.scope == IrqScope::Global && !action.detached.load(Ordering::Acquire)
                    })
            });
        let result = if busy {
            Err(IrqError::Busy)
        } else {
            state.unavailable_global_targets.insert(cpu);
            Ok(())
        };
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    /// Reopens global route admission on a bootstrapped CPU.
    pub fn reopen_global_target(&self, cpu: CpuId) {
        self.with_state(|state| state.unavailable_global_targets.remove(cpu));
    }

    /// Returns the global route selected for this live registration.
    pub fn affinity(&self, handle: IrqHandle) -> Result<IrqAffinity, IrqError> {
        self.with_action(handle, |action| {
            if action.scope != IrqScope::Global {
                return Err(IrqError::Unsupported);
            }
            Ok(self
                .descriptor(handle.irq)
                .expect("live action")
                .global_affinity)
        })?
    }

    /// Registers an IRQ action.
    pub fn request(&self, irq: IrqId, mut request: IrqRequest) -> Result<IrqHandle, IrqError> {
        self.validate_request(&request)?;
        let plan = self.plan_request(irq, &request)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let action = Box::new(Action::new(id, &mut request));
        let snapshot = if plan.shared.is_none() {
            Some(self.snapshot_and_disable_scope_line(irq, request.scope)?)
        } else {
            None
        };

        let action = Box::into_raw(action);
        let result = self.with_state(|state| state.insert_action(irq, &request, plan, action));
        if let Err(err) = result {
            // SAFETY: insertion failed before publishing the owned action.
            unsafe { drop(Box::from_raw(action)) };
            if let Some(snapshot) = snapshot {
                self.restore_scope_line_snapshot(irq, request.scope, &snapshot)?;
            }
            return Err(err);
        }

        let handle = IrqHandle { irq, id };
        if let Some(snapshot) = snapshot {
            if plan.configure
                && let Err(err) = self.ops.set_affinity(irq, plan.affinity)
            {
                self.drop_detached_action(handle);
                self.restore_scope_line_snapshot(irq, request.scope, &snapshot)?;
                return Err(err);
            }
            if !self.target_starting(plan.affinity)
                && let Err(err) = self.restore_scope_line_snapshot(irq, request.scope, &snapshot)
            {
                self.drop_detached_action(handle);
                return Err(err);
            }
        }
        Ok(handle)
    }

    /// Frees an IRQ action.
    pub fn free(&self, handle: IrqHandle) -> Result<(), IrqError> {
        if self.ops.in_irq_context() {
            return Err(IrqError::InIrqContext);
        }
        let (action, scope) = self.detach_action(handle)?;
        let mut result = self.apply_scope_line_state(handle.irq, scope);
        if let Err(err) = self.wait_and_remove_action(handle.irq, action)
            && result.is_ok()
        {
            result = Err(err);
        }
        unsafe {
            drop(Box::from_raw(action));
        }
        result
    }

    /// Enables an IRQ action and its backing line.
    pub fn enable(&self, handle: IrqHandle) -> Result<(), IrqError> {
        let scope = self.set_action_enabled(handle, true)?;

        if let Err(err) = self.apply_enabled(handle, scope, true) {
            let _ = self.disable(handle);
            return Err(err);
        }
        Ok(())
    }

    /// Disables an IRQ action and its backing line.
    pub fn disable(&self, handle: IrqHandle) -> Result<(), IrqError> {
        let scope = self.set_action_enabled(handle, false)?;
        self.apply_enabled(handle, scope, false)
    }

    /// Waits until no handler is in flight for this IRQ descriptor.
    pub fn synchronize(&self, handle: IrqHandle) -> Result<(), IrqError> {
        if self.ops.in_irq_context() {
            return Err(IrqError::InIrqContext);
        }
        loop {
            let in_flight = self.with_action(handle, |_| {
                self.descriptor(handle.irq)
                    .map(|desc| desc.in_flight.load(Ordering::Acquire))
                    .unwrap_or(0)
            })?;
            if in_flight == 0 {
                return Ok(());
            }
            self.ops.wait_for_dispatch();
        }
    }

    fn set_action_enabled(&self, handle: IrqHandle, enabled: bool) -> Result<IrqScope, IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            let state = unsafe { &mut *self.state.get() };
            let descriptor = state
                .descriptors
                .iter_mut()
                .find(|descriptor| descriptor.irq == handle.irq)
                .ok_or(IrqError::NotFound)?;
            let action = descriptor
                .actions()
                .find(|action| unsafe { (**action).id == handle.id })
                .ok_or(IrqError::NotFound)?;
            unsafe {
                if (*action).detached.load(Ordering::Acquire) {
                    return Err(IrqError::NotFound);
                }
                (*action).enabled.store(enabled, Ordering::Release);
                (*action).clear_pending_enable_all();
                let scope = (*action).scope;
                recompute_scope_line_desired(descriptor, scope);
                Ok(scope)
            }
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    /// Returns a status snapshot for an IRQ action.
    pub fn status(&self, handle: IrqHandle) -> Result<IrqStatus, IrqError> {
        let (scope, action_enabled, in_flight) = self.with_action(handle, |action| {
            let in_flight = self
                .descriptor(handle.irq)
                .map(|desc| desc.in_flight.load(Ordering::Acquire))
                .unwrap_or(0);
            (
                action.scope,
                action.enabled.load(Ordering::Acquire),
                in_flight,
            )
        })?;
        let action_running =
            self.with_action(handle, |action| action.running.load(Ordering::Acquire))?;
        let cpu = status_cpu(scope, self.ops.current_cpu());
        let line_enabled = match self.ops.is_enabled(handle.irq, cpu) {
            Ok(enabled) => enabled,
            Err(IrqError::Unsupported) => self.framework_line_enabled(handle.irq, cpu)?,
            Err(err) => return Err(err),
        };
        let pending = match self.ops.is_pending(handle.irq, cpu) {
            Ok(pending) => pending,
            Err(IrqError::Unsupported) => false,
            Err(err) => return Err(err),
        };
        let in_service = match self.ops.is_in_service(handle.irq, cpu) {
            Ok(in_service) => in_service,
            Err(IrqError::Unsupported) => false,
            Err(err) => return Err(err),
        };
        Ok(IrqStatus {
            action_enabled,
            line_enabled,
            pending,
            in_service,
            in_flight,
            action_running,
        })
    }

    /// Dispatches an IRQ on the given CPU.
    pub fn dispatch(&self, irq: IrqId, cpu: CpuId, origin: IrqOrigin) -> IrqOutcome {
        let Some(head) = self.begin_dispatch(irq) else {
            return IrqOutcome::default();
        };
        let _guard = DispatchGuard {
            registry: self,
            irq,
        };

        Self::dispatch_actions(head, IrqContext { irq, cpu, origin })
    }

    /// Publishes one IRQ occurrence without allocating. Each descriptor owns
    /// one queue node. Repeated messages keep their count on the same worker.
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
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            // SAFETY: metadata and queue links are serialized by self.lock.
            let state = unsafe { &mut *self.state.get() };
            let Some(&index) = state.descriptor_ids.get(&irq) else {
                return Ok(ThreadedRoute::Unclaimed);
            };
            let descriptor = &mut state.descriptors[index];
            if descriptor.head.is_null() {
                return Ok(ThreadedRoute::Unclaimed);
            }
            if descriptor.hard_handler {
                descriptor.in_flight.fetch_add(1, Ordering::AcqRel);
                return Ok(ThreadedRoute::Immediate(self.retain_dispatch(
                    IrqContext {
                        irq,
                        cpu,
                        origin: IrqOrigin::Kernel,
                    },
                    descriptor.head.expose_provenance(),
                )));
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
            descriptor.in_flight.fetch_add(1, Ordering::AcqRel);
            descriptor.pending = Some(PendingDispatch {
                activation,
                cpu,
                head: descriptor.head.expose_provenance(),
                count: 1,
            });
            state.push_ready(cpu, index);
            Ok(ThreadedRoute::Queued(cpu))
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    /// Claims one callback and its retained activation on the current CPU.
    pub fn take_threaded(&self, cpu: CpuId) -> Option<(ThreadedIrq<'_, O>, DeferredActivation)> {
        assert_eq!(cpu, self.ops.current_cpu());
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            // SAFETY: metadata and queue links are serialized by self.lock.
            let state = unsafe { &mut *self.state.get() };
            let index = state.pop_ready(cpu)?;
            let descriptor = &mut state.descriptors[index];
            let mut pending = descriptor
                .pending
                .take()
                .expect("queued IRQ has an activation");
            let irq = descriptor.irq;
            pending.count -= 1;
            if pending.count != 0 {
                // One reference stays with the next message. The claim
                // owns a separate reference until its callbacks finish.
                descriptor.in_flight.fetch_add(1, Ordering::AcqRel);
                descriptor.pending = Some(pending);
                state.push_ready(cpu, index);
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
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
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

    /// Marks a CPU online and applies pending per-CPU enables for that CPU.
    pub fn cpu_online(&self, cpu: CpuId) -> Result<(), IrqError> {
        if !self.ops.cpu_online(cpu) {
            return Err(IrqError::CpuOffline);
        }
        self.with_state(|state| state.starting_cpus.remove(cpu));
        let pending = self.pending_enables_for_cpu(cpu);
        for (irq, line_cpu) in pending {
            self.apply_line_state(irq, line_cpu)?;
            if line_cpu.is_some() {
                self.clear_pending_enable_for_cpu(irq, cpu);
            }
        }
        Ok(())
    }

    /// Marks a CPU offline from the framework's perspective.
    pub fn cpu_offline(&self, cpu: CpuId) -> Result<(), IrqError> {
        if self.ops.cpu_online(cpu) {
            return Err(IrqError::Unsupported);
        }
        Ok(())
    }

    fn validate_request(&self, request: &IrqRequest) -> Result<(), IrqError> {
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

    fn detach_action(&self, handle: IrqHandle) -> Result<(*mut Action, IrqScope), IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            let state = unsafe { &mut *self.state.get() };
            let descriptor = state
                .descriptors
                .iter_mut()
                .find(|descriptor| descriptor.irq == handle.irq)
                .ok_or(IrqError::NotFound)?;
            let action = descriptor
                .actions()
                .find(|action| unsafe { (**action).id == handle.id })
                .ok_or(IrqError::NotFound)?;
            unsafe {
                if (*action).detached.swap(true, Ordering::AcqRel) {
                    return Err(IrqError::NotFound);
                }
                (*action).enabled.store(false, Ordering::Release);
                (*action).clear_pending_enable_all();
                let scope = (*action).scope;
                recompute_scope_line_desired(descriptor, scope);
                Ok((action, scope))
            }
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn wait_and_remove_action(&self, irq: IrqId, action: *mut Action) -> Result<(), IrqError> {
        loop {
            match self.try_remove_action(irq, action) {
                Err(IrqError::Busy) => self.ops.wait_for_dispatch(),
                result => return result,
            }
        }
    }

    fn try_remove_action(&self, irq: IrqId, action: *mut Action) -> Result<(), IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            let state = unsafe { &mut *self.state.get() };
            let descriptor = state
                .descriptors
                .iter_mut()
                .find(|descriptor| descriptor.irq == irq)
                .ok_or(IrqError::NotFound)?;
            if descriptor.in_flight.load(Ordering::Acquire) != 0 {
                return Err(IrqError::Busy);
            }
            let mut link = &mut descriptor.head as *mut *mut Action;
            while unsafe { !(*link).is_null() } {
                let current = unsafe { *link };
                if current == action {
                    unsafe {
                        *link = (*current).next;
                        (*current).next = ptr::null_mut();
                    }
                    return Ok(());
                }
                link = unsafe { &mut (*current).next as *mut *mut Action };
            }
            Err(IrqError::NotFound)
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn drop_detached_action(&self, handle: IrqHandle) {
        if let Ok((action, _scope)) = self.detach_action(handle)
            && self.wait_and_remove_action(handle.irq, action).is_ok()
        {
            unsafe {
                drop(Box::from_raw(action));
            }
        }
    }

    fn with_action<T>(
        &self,
        handle: IrqHandle,
        f: impl FnOnce(&Action) -> T,
    ) -> Result<T, IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            let action = self.find_action(handle).ok_or(IrqError::NotFound)?;
            Ok(f(action))
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn apply_enabled(
        &self,
        handle: IrqHandle,
        scope: IrqScope,
        enabled: bool,
    ) -> Result<(), IrqError> {
        match scope {
            IrqScope::Global => self.apply_line_state(handle.irq, None),
            IrqScope::PerCpu { cpus } => {
                for cpu in cpus.iter() {
                    self.apply_percpu_enabled(handle, cpu, enabled)?;
                }
                Ok(())
            }
        }
    }

    fn target_starting(&self, affinity: IrqAffinity) -> bool {
        matches!(affinity, IrqAffinity::Fixed(cpu)
            if self.with_state(|state| state.starting_cpus.contains(cpu)))
    }

    fn apply_percpu_enabled(
        &self,
        handle: IrqHandle,
        cpu: CpuId,
        enabled: bool,
    ) -> Result<(), IrqError> {
        if self.ops.cpu_online(cpu) {
            self.apply_line_state(handle.irq, Some(cpu))?;
        } else if enabled {
            self.with_action(handle, |action| {
                action.insert_pending_enable(cpu);
            })?;
        } else {
            self.with_action(handle, |action| {
                action.remove_pending_enable(cpu);
            })?;
        }
        Ok(())
    }

    fn apply_scope_line_state(&self, irq: IrqId, scope: IrqScope) -> Result<(), IrqError> {
        match scope {
            IrqScope::Global => self.apply_line_state(irq, None),
            IrqScope::PerCpu { cpus } => {
                for cpu in cpus.iter() {
                    self.apply_line_state(irq, Some(cpu))?;
                }
                Ok(())
            }
        }
    }

    fn snapshot_and_disable_scope_line(
        &self,
        irq: IrqId,
        scope: IrqScope,
    ) -> Result<LineStateSnapshot, IrqError> {
        let mut snapshot = LineStateSnapshot::new(scope);
        match scope {
            IrqScope::Global => {
                snapshot.global = self.snapshot_and_disable_line(irq, None)?;
            }
            IrqScope::PerCpu { cpus } => {
                for cpu in cpus.iter() {
                    if !self.ops.cpu_online(cpu) {
                        continue;
                    }
                    match self.snapshot_and_disable_line(irq, Some(cpu)) {
                        Ok(was_enabled) => snapshot.percpu.push((cpu, was_enabled)),
                        Err(err) => {
                            let _ = self.restore_scope_line_snapshot(irq, scope, &snapshot);
                            return Err(err);
                        }
                    }
                }
            }
        }
        Ok(snapshot)
    }

    fn snapshot_and_disable_line(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        let was_enabled = self.controller_line_enabled(irq, cpu)?;
        self.set_controller_enabled(irq, cpu, false)?;
        self.set_line_applied_if_present(irq, cpu, false)?;
        Ok(was_enabled)
    }

    fn restore_scope_line_snapshot(
        &self,
        irq: IrqId,
        scope: IrqScope,
        snapshot: &LineStateSnapshot,
    ) -> Result<(), IrqError> {
        match scope {
            IrqScope::Global => {
                self.restore_line_snapshot(irq, None, snapshot.global)?;
            }
            IrqScope::PerCpu { cpus } => {
                for cpu in cpus.iter() {
                    if let Some((_, was_enabled)) = snapshot
                        .percpu
                        .iter()
                        .find(|(snapshot_cpu, _)| *snapshot_cpu == cpu)
                    {
                        self.restore_line_snapshot(irq, Some(cpu), *was_enabled)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn restore_line_snapshot(
        &self,
        irq: IrqId,
        cpu: Option<CpuId>,
        was_enabled: bool,
    ) -> Result<(), IrqError> {
        if was_enabled {
            self.set_controller_enabled(irq, cpu, true)?;
        }
        self.set_line_applied_if_present(irq, cpu, was_enabled)?;
        Ok(())
    }

    fn controller_line_enabled(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        match self.ops.is_enabled(irq, cpu) {
            Ok(enabled) => Ok(enabled),
            Err(IrqError::Unsupported) => {
                Ok(self.framework_line_enabled(irq, cpu).unwrap_or(false))
            }
            Err(err) => Err(err),
        }
    }

    fn apply_line_state(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<(), IrqError> {
        loop {
            if let Some(cpu) = cpu
                && !self.ops.cpu_online(cpu)
            {
                return Ok(());
            }

            let Some((desired, applied)) = self.line_state(irq, cpu) else {
                return Err(IrqError::NotFound);
            };
            if cpu.is_none()
                && desired
                && self.with_state(|state| {
                    let Some(&index) = state.descriptor_ids.get(&irq) else {
                        return false;
                    };
                    matches!(state.descriptors[index].global_affinity, IrqAffinity::Fixed(target)
                    if state.starting_cpus.contains(target))
                })
            {
                return Ok(());
            }
            if desired == applied {
                return Ok(());
            }

            self.set_controller_enabled(irq, cpu, desired)?;
            self.set_line_applied(irq, cpu, desired)?;
        }
    }

    fn set_controller_enabled(
        &self,
        irq: IrqId,
        cpu: Option<CpuId>,
        enabled: bool,
    ) -> Result<(), IrqError> {
        match cpu {
            None => self.ops.set_enabled(irq, None, enabled),
            Some(cpu) if cpu == self.ops.current_cpu() => {
                self.ops.set_enabled(irq, Some(cpu), enabled)
            }
            Some(cpu) => {
                if self.ops.in_irq_context() {
                    return Err(IrqError::InIrqContext);
                }
                let mut request = RemoteEnable {
                    registry: self as *const Self as *mut (),
                    irq,
                    cpu,
                    enabled,
                    result: Ok(()),
                };
                self.ops.run_on_cpu_sync(
                    cpu,
                    remote_enable_thunk::<O>,
                    (&mut request as *mut RemoteEnable).cast(),
                )?;
                request.result
            }
        }
    }

    fn begin_dispatch(&self, irq: IrqId) -> Option<*mut Action> {
        let irq_state = self.lock.lock(&self.ops);
        let result = {
            let state = unsafe { &mut *self.state.get() };
            state
                .descriptors
                .iter_mut()
                .find(|descriptor| descriptor.irq == irq)
                .and_then(|descriptor| {
                    if descriptor.head.is_null() {
                        None
                    } else {
                        descriptor.in_flight.fetch_add(1, Ordering::AcqRel);
                        Some(descriptor.head)
                    }
                })
        };
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn end_dispatch(&self, irq: IrqId) {
        let irq_state = self.lock.lock(&self.ops);
        let state = unsafe { &mut *self.state.get() };
        if let Some(descriptor) = state
            .descriptors
            .iter_mut()
            .find(|descriptor| descriptor.irq == irq)
        {
            descriptor.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
        self.lock.unlock(&self.ops, irq_state);
    }

    fn pending_enables_for_cpu(&self, cpu: CpuId) -> Vec<(IrqId, Option<CpuId>)> {
        let irq_state = self.lock.lock(&self.ops);
        let mut pending = Vec::new();
        for descriptor in &self.state_ref().descriptors {
            if descriptor.global_affinity == IrqAffinity::Fixed(cpu)
                && descriptor.line_desired(None)
                && !descriptor.line_applied(None)
            {
                pending.push((descriptor.irq, None));
            } else if descriptor.actions().any(|action| {
                let action = unsafe { &*action };
                !action.detached.load(Ordering::Acquire)
                    && action.pending_enable_contains(cpu)
                    && action_matches_cpu(action.scope, cpu)
            }) {
                pending.push((descriptor.irq, Some(cpu)));
            }
        }
        self.lock.unlock(&self.ops, irq_state);
        pending
    }

    fn clear_pending_enable_for_cpu(&self, irq: IrqId, cpu: CpuId) {
        let irq_state = self.lock.lock(&self.ops);
        if let Some(descriptor) = self.descriptor(irq) {
            for action in descriptor.actions() {
                let action = unsafe { &*action };
                if action_matches_cpu(action.scope, cpu) {
                    action.remove_pending_enable(cpu);
                }
            }
        }
        self.lock.unlock(&self.ops, irq_state);
    }

    fn line_state(&self, irq: IrqId, cpu: Option<CpuId>) -> Option<(bool, bool)> {
        let irq_state = self.lock.lock(&self.ops);
        let result = self
            .descriptor(irq)
            .map(|descriptor| (descriptor.line_desired(cpu), descriptor.line_applied(cpu)));
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn set_line_applied(
        &self,
        irq: IrqId,
        cpu: Option<CpuId>,
        enabled: bool,
    ) -> Result<(), IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            let state = unsafe { &mut *self.state.get() };
            let descriptor = state
                .descriptors
                .iter_mut()
                .find(|descriptor| descriptor.irq == irq)
                .ok_or(IrqError::NotFound)?;
            descriptor.set_line_applied(cpu, enabled);
            Ok(())
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn set_line_applied_if_present(
        &self,
        irq: IrqId,
        cpu: Option<CpuId>,
        enabled: bool,
    ) -> Result<(), IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = {
            let state = unsafe { &mut *self.state.get() };
            if let Some(descriptor) = state
                .descriptors
                .iter_mut()
                .find(|descriptor| descriptor.irq == irq)
            {
                descriptor.set_line_applied(cpu, enabled);
            }
            Ok(())
        };
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn framework_line_enabled(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        let irq_state = self.lock.lock(&self.ops);
        let result = (|| {
            let descriptor = self.descriptor(irq).ok_or(IrqError::NotFound)?;
            Ok(descriptor.line_applied(cpu))
        })();
        self.lock.unlock(&self.ops, irq_state);
        result
    }

    fn find_action(&self, handle: IrqHandle) -> Option<&Action> {
        self.descriptor(handle.irq)?
            .actions()
            .map(|action| unsafe { &*action })
            .find(|action| action.id == handle.id && !action.detached.load(Ordering::Acquire))
    }

    fn descriptor(&self, irq: IrqId) -> Option<&Descriptor> {
        self.state_ref()
            .descriptors
            .iter()
            .find(|descriptor| descriptor.irq == irq)
    }

    fn state_ref(&self) -> &RegistryState {
        unsafe { &*self.state.get() }
    }
}

struct LineStateSnapshot {
    global: bool,
    percpu: Vec<(CpuId, bool)>,
}

impl LineStateSnapshot {
    fn new(scope: IrqScope) -> Self {
        Self {
            global: false,
            percpu: match scope {
                IrqScope::Global => Vec::new(),
                IrqScope::PerCpu { cpus } => Vec::with_capacity(cpus.iter().count()),
            },
        }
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

struct RemoteEnable {
    registry: *mut (),
    irq: IrqId,
    cpu: CpuId,
    enabled: bool,
    result: Result<(), IrqError>,
}

unsafe fn remote_enable_thunk<O: IrqOps>(arg: *mut ()) {
    let request = unsafe { &mut *arg.cast::<RemoteEnable>() };
    let registry = unsafe { &*(request.registry as *const Registry<O>) };
    request.result = registry
        .ops
        .set_enabled(request.irq, Some(request.cpu), request.enabled);
}

fn status_cpu(scope: IrqScope, current: CpuId) -> Option<CpuId> {
    match scope {
        IrqScope::Global => None,
        IrqScope::PerCpu { .. } => Some(current),
    }
}
