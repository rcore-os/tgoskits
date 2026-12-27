use core::{
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    CpuId, CpuMask, IrqAffinity, IrqError, IrqId, IrqPlacement, IrqRequest, IrqScope, ShareMode,
    action::Action, threaded::PendingDispatch,
};

pub(crate) struct Descriptor {
    pub(crate) irq: IrqId,
    share_mode: ShareMode,
    pub(crate) global_affinity: IrqAffinity,
    pub(crate) hard_handler: bool,
    pub(crate) in_flight: AtomicUsize,
    line_desired: bool,
    line_applied: bool,
    percpu_line_desired: CpuMask,
    percpu_line_applied: CpuMask,
    pub(crate) head: *mut Action,
    pub(crate) pending: Option<PendingDispatch>,
    pub(crate) next_ready: Option<usize>,
}

impl Descriptor {
    pub(crate) fn new(irq: IrqId, request: &IrqRequest) -> Self {
        Self {
            irq,
            share_mode: request.share_mode,
            global_affinity: IrqAffinity::Any,
            hard_handler: request.hard_handler,
            in_flight: AtomicUsize::new(0),
            line_desired: false,
            line_applied: false,
            percpu_line_desired: CpuMask::empty(),
            percpu_line_applied: CpuMask::empty(),
            head: ptr::null_mut(),
            pending: None,
            next_ready: None,
        }
    }

    /// Preflight sharing without publishing metadata or touching the line.
    pub(crate) fn shared_target(
        &self,
        request: &IrqRequest,
    ) -> Result<Option<IrqAffinity>, IrqError> {
        let mut shared = false;
        for action in self.actions() {
            // SAFETY: the caller holds the metadata lock, pinning all links.
            let action = unsafe { &*action };
            if action.detached.load(Ordering::Acquire) {
                continue;
            }
            if !scope_compatible(action.scope, request.scope) {
                return Err(IrqError::InvalidIrq);
            }
            if self.share_mode != ShareMode::Shared
                || request.share_mode != ShareMode::Shared
                || self.hard_handler != request.hard_handler
            {
                return Err(IrqError::Busy);
            }
            if let (IrqPlacement::Fixed(owner), IrqPlacement::Fixed(cpu)) =
                (action.placement.get(), request.placement)
                && owner != cpu
            {
                return Err(IrqError::Busy);
            }
            shared = true;
        }
        Ok(shared.then_some(self.global_affinity))
    }

    pub(crate) fn start_line(&mut self, request: &IrqRequest, affinity: IrqAffinity) {
        self.share_mode = request.share_mode;
        self.global_affinity = affinity;
        self.hard_handler = request.hard_handler;
    }

    pub(crate) fn actions(&self) -> ActionIter {
        ActionIter { next: self.head }
    }

    pub(crate) fn line_desired(&self, cpu: Option<CpuId>) -> bool {
        match cpu {
            Some(cpu) => self.percpu_line_desired.contains(cpu),
            None => self.line_desired,
        }
    }

    pub(crate) fn line_applied(&self, cpu: Option<CpuId>) -> bool {
        match cpu {
            Some(cpu) => self.percpu_line_applied.contains(cpu),
            None => self.line_applied,
        }
    }

    fn set_line_desired(&mut self, cpu: Option<CpuId>, enabled: bool) {
        match cpu {
            Some(cpu) => {
                if enabled {
                    self.percpu_line_desired.insert(cpu);
                } else {
                    self.percpu_line_desired.remove(cpu);
                }
            }
            None => self.line_desired = enabled,
        }
    }

    pub(crate) fn set_line_applied(&mut self, cpu: Option<CpuId>, enabled: bool) {
        match cpu {
            Some(cpu) => {
                if enabled {
                    self.percpu_line_applied.insert(cpu);
                } else {
                    self.percpu_line_applied.remove(cpu);
                }
            }
            None => self.line_applied = enabled,
        }
    }

    fn recompute_line_desired(&mut self, cpu: Option<CpuId>) {
        let desired = self.actions().any(|action| {
            let action = unsafe { &*action };
            !action.detached.load(Ordering::Acquire)
                && action.enabled.load(Ordering::Acquire)
                && cpu.is_none_or(|cpu| action_matches_cpu(action.scope, cpu))
        });
        self.set_line_desired(cpu, desired);
    }
}

pub(crate) struct ActionIter {
    next: *mut Action,
}

impl Iterator for ActionIter {
    type Item = *mut Action;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next.is_null() {
            return None;
        }
        let current = self.next;
        self.next = unsafe { (*current).next };
        Some(current)
    }
}

pub(crate) fn action_matches_cpu(scope: IrqScope, cpu: CpuId) -> bool {
    match scope {
        IrqScope::Global => true,
        IrqScope::PerCpu { cpus } => cpus.contains(cpu),
    }
}

fn scope_compatible(existing: IrqScope, requested: IrqScope) -> bool {
    matches!(
        (existing, requested),
        (IrqScope::Global, IrqScope::Global) | (IrqScope::PerCpu { .. }, IrqScope::PerCpu { .. })
    )
}

pub(crate) fn recompute_scope_line_desired(descriptor: &mut Descriptor, scope: IrqScope) {
    match scope {
        IrqScope::Global => descriptor.recompute_line_desired(None),
        IrqScope::PerCpu { cpus } => {
            for cpu in cpus.iter() {
                descriptor.recompute_line_desired(Some(cpu));
            }
        }
    }
}
