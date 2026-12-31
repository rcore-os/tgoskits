//! One line, its published action list and the state protected by the registry lock.

use alloc::boxed::Box;
use core::{ptr, sync::atomic::Ordering};

use crate::{
    CpuId, CpuMask, IrqAffinity, IrqError, IrqHandle, IrqId, IrqPlacement, IrqRequest, IrqScope,
    ShareMode, action::Action, registry::Change, threaded::PendingDispatch,
};

pub(crate) struct Descriptor {
    pub(crate) irq: IrqId,
    pub(crate) change: Change,
    share_mode: ShareMode,
    pub(crate) global_affinity: IrqAffinity,
    pub(crate) hard_handler: bool,
    pub(crate) in_flight: usize,
    pub(crate) desired: LineStateSnapshot,
    pub(crate) applied: LineStateSnapshot,
    pub(crate) head: *mut Action,
    pub(crate) pending: Option<PendingDispatch>,
    pub(crate) next_ready: Option<IrqId>,
}

impl Descriptor {
    pub(crate) fn new(irq: IrqId) -> Self {
        Self {
            irq,
            change: Change::Idle,
            share_mode: ShareMode::Exclusive,
            global_affinity: IrqAffinity::Any,
            hard_handler: false,
            in_flight: 0,
            desired: LineStateSnapshot::default(),
            applied: LineStateSnapshot::default(),
            head: ptr::null_mut(),
            pending: None,
            next_ready: None,
        }
    }

    pub(crate) fn shared_target(
        &self,
        request: &IrqRequest,
    ) -> Result<Option<IrqAffinity>, IrqError> {
        self.change.check_idle()?;
        let Some(first) = self.actions().next() else {
            return Ok(None);
        };
        // Every live action has the same scope class and dispatch mode.
        if matches!(first.scope, IrqScope::Global) != matches!(request.scope, IrqScope::Global) {
            return Err(IrqError::InvalidIrq);
        }
        if self.share_mode != ShareMode::Shared
            || request.share_mode != ShareMode::Shared
            || self.hard_handler != request.hard_handler
        {
            return Err(IrqError::Busy);
        }
        Ok(Some(self.global_affinity))
    }

    /// Replace only this action's constraint. All other fixed owners must
    /// agree. Another preferred owner also rules out a return to Any.
    pub(crate) fn migration_policy(
        &self,
        handle: IrqHandle,
        requested: IrqPlacement,
    ) -> Result<IrqPlacement, IrqError> {
        self.change.check_idle()?;
        if self.action(handle)?.scope != IrqScope::Global {
            return Err(IrqError::InvalidIrq);
        }
        let mut policy = requested;
        for action in self.actions().filter(|action| action.id != handle.id) {
            match action.placement.get() {
                IrqPlacement::Fixed(owner) => {
                    if matches!(policy, IrqPlacement::Fixed(cpu) if cpu != owner) {
                        return Err(IrqError::Busy);
                    }
                    policy = IrqPlacement::Fixed(owner);
                }
                IrqPlacement::Prefer(cpu) if policy == IrqPlacement::Default => {
                    policy = IrqPlacement::Prefer(cpu);
                }
                _ => {}
            }
        }
        Ok(policy)
    }

    pub(crate) fn action(&self, handle: IrqHandle) -> Result<&Action, IrqError> {
        self.actions()
            .find(|action| action.id == handle.id)
            .ok_or(IrqError::NotFound)
    }

    pub(crate) fn actions(&self) -> impl Iterator<Item = &Action> {
        let mut next = self.head;
        core::iter::from_fn(move || {
            // SAFETY: callers hold the metadata lock. The descriptor owns
            // every linked box and no unlink can occur during this walk.
            while let Some(action) = unsafe { next.as_ref() } {
                next = action.next;
                if !action.detached.load(Ordering::Acquire) {
                    return Some(action);
                }
            }
            None
        })
    }

    pub(crate) fn install(
        &mut self,
        mut action: Box<Action>,
        request: &IrqRequest,
        target: IrqAffinity,
    ) {
        self.share_mode = request.share_mode;
        self.hard_handler = request.hard_handler;
        self.global_affinity = target;
        action.next = self.head;
        self.head = Box::into_raw(action);
        self.recompute_desired(request.scope);
    }

    pub(crate) fn detach(&mut self, handle: IrqHandle) {
        let action = self.action(handle).expect("reserved action");
        let scope = action.scope;
        action.detached.store(true, Ordering::Release);
        action.enabled.store(false, Ordering::Release);
        self.recompute_desired(scope);
    }

    /// Returns ownership to the caller for destruction outside the lock.
    pub(crate) fn try_remove(&mut self, handle: IrqHandle) -> Option<Box<Action>> {
        if self.in_flight != 0 {
            return None;
        }
        let mut link = &mut self.head;
        // SAFETY: the metadata lock excludes publication and new dispatch,
        // and zero in-flight users excludes all outstanding list walkers.
        while let Some(action) = unsafe { link.as_mut() } {
            if action.id == handle.id {
                let removed = *link;
                *link = action.next;
                // SAFETY: install transferred this box into the list, and
                // the preceding unlink transfers sole ownership back.
                return Some(unsafe { Box::from_raw(removed) });
            }
            link = &mut action.next;
        }
        unreachable!("detached action must remain linked until drained")
    }

    pub(crate) fn recompute_desired(&mut self, scope: IrqScope) {
        for cpu in scope.lines() {
            let enabled = self.actions().any(|action| {
                action.enabled.load(Ordering::Acquire)
                    && cpu.is_none_or(|cpu| action_matches_cpu(action.scope, cpu))
            });
            self.desired.set(cpu, enabled);
        }
    }

    pub(crate) fn admits_dispatch(&self, cpu: CpuId) -> bool {
        !self.head.is_null()
            && self.change.admits_dispatch(cpu)
            && !matches!(self.global_affinity, IrqAffinity::Fixed(target) if cpu != target)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: dropping the registry excludes all borrows and dispatch
        // guards. Recover each remaining box exactly once, outside any lock.
        while !self.head.is_null() {
            let action = unsafe { Box::from_raw(self.head) };
            self.head = action.next;
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LineStateSnapshot {
    global: bool,
    percpu: CpuMask,
}

impl LineStateSnapshot {
    pub(crate) fn get(self, cpu: Option<CpuId>) -> bool {
        cpu.map_or(self.global, |cpu| self.percpu.contains(cpu))
    }

    pub(crate) fn set(&mut self, cpu: Option<CpuId>, enabled: bool) {
        match cpu {
            None => self.global = enabled,
            Some(cpu) if enabled => self.percpu.insert(cpu),
            Some(cpu) => self.percpu.remove(cpu),
        }
    }

    pub(crate) fn lines(self) -> impl Iterator<Item = Option<CpuId>> {
        self.global
            .then_some(None)
            .into_iter()
            .chain(self.percpu.iter().map(Some))
    }
}

pub(crate) fn action_matches_cpu(scope: IrqScope, cpu: CpuId) -> bool {
    match scope {
        IrqScope::Global => true,
        IrqScope::PerCpu { cpus } => cpus.contains(cpu),
    }
}
