//! All control operations on a descriptor hold the same short-lived
//! reservation. The lock itself is never held across a controller call,
//! allocation, callback, destructor or wait.

use alloc::boxed::Box;
use core::sync::atomic::Ordering;

use super::{Registry, placement::Placement};
use crate::{
    AutoEnable, CpuId, CpuMask, DeferredActivation, IrqAffinity, IrqError, IrqFault, IrqHandle,
    IrqId, IrqOps, IrqPlacement, IrqRequest, IrqScope,
    action::Action,
    descriptor::{Descriptor, LineStateSnapshot},
};

mod drain;
mod lines;
mod recovery;
use recovery::{Rollback, UndoAction};

/// A control reservation pins CPUs independently of dispatch admission.
/// Recovery keeps both values across a timeout, including the interval
/// between controller acknowledgement and entry into the registry.
#[derive(Clone, Copy)]
pub(crate) struct Reservation {
    targets: CpuMask,
    admitted: CpuMask,
}

pub(crate) enum Change {
    Idle,
    Updating(Reservation),
    Faulted(Box<FaultedLine>),
}

pub(crate) struct FaultedLine {
    fault: IrqFault,
    rollback: Rollback,
    scope: IrqScope,
    reservation: Reservation,
}

pub(super) struct Transaction<'a, O: IrqOps> {
    registry: &'a Registry<O>,
    irq: IrqId,
    scope: IrqScope,
    target: IrqAffinity,
    policy: Option<(IrqHandle, IrqPlacement)>,
    applied: LineStateSnapshot,
    undo: Rollback,
    mask_error: Option<IrqError>,
}

impl<O: IrqOps> Registry<O> {
    pub(super) fn reserve_registration(
        &self,
        handle: IrqHandle,
        request: &IrqRequest,
        plan: &Placement,
    ) -> Result<Transaction<'_, O>, IrqError> {
        loop {
            let mut spare = self.prepare_capacity(handle.irq)?;
            let reserved = self.with_state(|state| {
                if state.shared_target(handle.irq, request)? != plan.shared {
                    return Err(IrqError::Busy);
                }
                let target = if request.scope == IrqScope::Global {
                    self.resolve_placement(state, plan)?
                } else {
                    IrqAffinity::Any
                };
                let fresh = state.get(handle.irq).is_none();
                Ok::<_, IrqError>(state.insert_descriptor(handle.irq, &mut spare).map(|desc| {
                    let mut tx = Transaction::begin(self, desc, request.scope, target);
                    tx.undo.fresh = fresh;
                    tx
                }))
            })?;
            if let Some(tx) = reserved {
                return Ok(tx);
            }
            // A different IRQ consumed the final slot. Retry growth outside
            // the lock. Each missed reservation requires a larger table.
        }
    }

    pub(super) fn reserve_migration(
        &self,
        handle: IrqHandle,
        policy: IrqPlacement,
        plan: &Placement,
    ) -> Result<Transaction<'_, O>, IrqError> {
        self.with_state(|state| {
            let desc = state.descriptor(handle.irq)?;
            if desc.migration_policy(handle, policy)? != plan.policy {
                return Err(IrqError::Busy);
            }
            let target = self.resolve_placement(state, plan)?;
            let desc = state.get_mut(handle.irq).expect("validated descriptor");
            let mut tx = Transaction::begin(self, desc, IrqScope::Global, target);
            tx.policy = Some((handle, policy));
            if desc.desired.get(None)
                && !desc.applied.get(None)
                && let IrqAffinity::Fixed(cpu) = desc.global_affinity
            {
                tx.undo.deferred = Some(cpu);
            }
            Ok(tx)
        })
    }

    pub(super) fn reserve_action(&self, handle: IrqHandle) -> Result<Transaction<'_, O>, IrqError> {
        self.check_context()?;
        self.with_state(|state| {
            let desc = state.get_mut(handle.irq).ok_or(IrqError::NotFound)?;
            desc.change.check_idle()?;
            let scope = desc.action(handle)?.scope;
            Ok(Transaction::begin(self, desc, scope, desc.global_affinity))
        })
    }
}

impl<'a, O: IrqOps> Transaction<'a, O> {
    pub(super) fn begin(
        registry: &'a Registry<O>,
        desc: &mut Descriptor,
        scope: IrqScope,
        target: IrqAffinity,
    ) -> Self {
        let mut targets = CpuMask::empty();
        if scope == IrqScope::Global {
            add_target(&mut targets, target);
            if desc.head.is_null() {
                // Firmware or an earlier lease may have left an active route.
                // Narrow this guard once all prior receivers are known.
                add_target(&mut targets, IrqAffinity::Any);
            } else {
                add_target(&mut targets, desc.global_affinity);
            }
        }
        desc.change = Change::Updating(Reservation {
            targets,
            admitted: CpuMask::all(),
        });
        Self {
            registry,
            irq: desc.irq,
            scope,
            target,
            policy: None,
            applied: desc.applied,
            undo: Rollback::new(desc),
            mask_error: None,
        }
    }

    pub(super) fn apply_registration(
        &mut self,
        action: Box<Action>,
        request: &IrqRequest,
        plan: &Placement,
    ) -> Result<(), IrqError> {
        match request.scope {
            IrqScope::Global if plan.shared.is_none() => self.prepare_global(plan)?,
            IrqScope::Global => {}
            IrqScope::PerCpu { cpus } => self.snapshot_local(cpus, plan.shared.is_none())?,
        }

        let previous = self.install_action(action, request, plan)?;
        if request.scope == IrqScope::Global {
            return self.apply_desired();
        }
        if request.auto_enable == AutoEnable::No {
            // Only the first registration temporarily masked prearmed lines.
            for line in self.undo.touched.lines() {
                if self.undo.before.get(line) {
                    self.write_line(line, true)?;
                }
            }
            return Ok(());
        }
        // Leave pre-existing demand (including pending CPU starts) alone.
        self.apply_lines(request.scope.lines().filter(|&line| !previous.get(line)))
    }

    fn prepare_global(&mut self, plan: &Placement) -> Result<(), IrqError> {
        let reset = self.undo.target != IrqAffinity::Any;
        self.snapshot_global()?;
        self.undo.reachable = plan.reachable().ok();
        self.quiesce()?;
        if reset || self.target != IrqAffinity::Any {
            self.configure_target()?;
        } else {
            self.target = self.undo.target;
        }
        Ok(())
    }

    fn install_action(
        &mut self,
        action: Box<Action>,
        request: &IrqRequest,
        plan: &Placement,
    ) -> Result<LineStateSnapshot, IrqError> {
        let handle = IrqHandle {
            irq: self.irq,
            id: action.id,
        };
        // The queue counts messages against a single retained head. A
        // message can arrive after reservation, up to this publication.
        // Keep the rejected callback outside the lock for destruction.
        let mut action = Some(action);
        let previous = self.with_descriptor(|desc| {
            if plan.shared.is_some()
                && desc
                    .pending
                    .is_some_and(|p| p.activation == DeferredActivation::Message)
            {
                return Err(IrqError::Busy);
            }
            let previous = desc.desired;
            desc.install(
                action.take().expect("unpublished action"),
                request,
                self.target,
            );
            desc.change.updating().admitted = CpuMask::all();
            Ok(previous)
        })?;
        self.undo.action = UndoAction::Remove(handle);
        Ok(previous)
    }

    pub(super) fn apply_migration(&mut self, plan: &Placement) -> Result<(), IrqError> {
        if self.target == self.undo.target {
            return Ok(());
        }
        self.snapshot_global()?;
        self.undo.reachable = plan.reachable().ok();
        self.quiesce()?;
        self.configure_target()?;
        self.publish_target(self.target);
        self.apply_desired()
    }

    fn configure_target(&mut self) -> Result<(), IrqError> {
        if self.target == self.undo.target {
            return Ok(());
        }
        // Even an error can mean a partially completed controller write.
        self.undo.restore_target = true;
        self.undo.must_mask.set(None, true);
        self.registry.ops.set_affinity(self.irq, self.target)?;
        let actual = self.registry.ops.global_state(self.irq)?;
        self.undo.must_mask.set(None, actual.enabled);
        if actual.enabled || (self.target != IrqAffinity::Any && actual.affinity != self.target) {
            return Err(IrqError::Controller);
        }
        if let IrqAffinity::Fixed(cpu) = actual.affinity
            && cpu.0 >= CpuMask::CAPACITY
        {
            return Err(IrqError::InvalidCpu);
        }
        self.target = actual.affinity;
        Ok(())
    }

    fn publish_target(&self, target: IrqAffinity) {
        self.with_descriptor(|desc| {
            desc.global_affinity = target;
            desc.change.updating().admitted = CpuMask::all();
        });
    }

    pub(super) fn apply_enabled(
        &mut self,
        handle: IrqHandle,
        enabled: bool,
    ) -> Result<(), IrqError> {
        let previous = self.with_descriptor(|desc| desc.set_action_enabled(handle, enabled));
        self.undo.action = UndoAction::Enable(handle, previous);
        self.apply_desired()
    }

    pub(super) fn apply_free(&mut self, handle: IrqHandle) -> Result<(), IrqError> {
        if self.scope == IrqScope::Global
            && self.with_descriptor(|desc| desc.actions().nth(1).is_none())
        {
            // Keep the last owner callable until all pre-mask claims have
            // entered. A previous disable alone does not prove this.
            self.quiesce()?;
        } else {
            self.apply_enabled(handle, false)?;
        }
        self.detach_and_drain(handle);
        Ok(())
    }

    fn detach_and_drain(&self, handle: IrqHandle) {
        self.with_descriptor(|desc| desc.detach(handle));
        loop {
            if let Some(action) = self.with_descriptor(|desc| desc.try_remove(handle)) {
                drop(action);
                return;
            }
            self.registry.ops.wait_for_dispatch();
        }
    }

    fn wait_for_dispatch(&self) {
        while self.with_descriptor(|desc| desc.in_flight) != 0 {
            self.registry.ops.wait_for_dispatch();
        }
    }

    pub(super) fn with_descriptor<T>(&self, f: impl FnOnce(&mut Descriptor) -> T) -> T {
        self.registry
            .with_state(|state| f(state.get_mut(self.irq).expect("reserved descriptor")))
    }

    pub(super) fn finish(self, result: Result<(), IrqError>) -> Result<(), IrqError> {
        if let Err(cause) = result {
            return Err(self.abort(cause));
        }
        self.with_descriptor(|desc| {
            if let Some((handle, policy)) = self.policy {
                desc.action(handle)
                    .expect("reserved action")
                    .placement
                    .set(policy);
            }
            desc.applied = self.applied;
            desc.change = Change::Idle;
        });
        Ok(())
    }
}

impl Descriptor {
    pub(super) fn needs_cpu(&self, cpu: CpuId) -> bool {
        if let Some(reservation) = self.change.reservation() {
            return reservation.targets.contains(cpu);
        }
        if !self
            .actions()
            .next()
            .is_some_and(|action| action.scope == IrqScope::Global)
        {
            return false;
        }
        match self.global_affinity {
            IrqAffinity::Any => true,
            IrqAffinity::Fixed(owner) => owner == cpu,
        }
    }

    fn set_action_enabled(&mut self, handle: IrqHandle, enabled: bool) -> bool {
        let action = self.action(handle).expect("reserved action");
        let previous = action.enabled.swap(enabled, Ordering::AcqRel);
        self.recompute_desired(action.scope);
        previous
    }
}

impl Change {
    pub(crate) fn check_idle(&self) -> Result<(), IrqError> {
        self.check_healthy()?;
        if matches!(self, Self::Updating(_)) {
            return Err(IrqError::Busy);
        }
        Ok(())
    }

    pub(super) fn check_healthy(&self) -> Result<(), IrqError> {
        if matches!(self, Self::Faulted(_)) {
            return Err(IrqError::Quarantined);
        }
        Ok(())
    }

    pub(super) fn fault(&self) -> Option<IrqFault> {
        match self {
            Self::Faulted(line) => Some(line.fault),
            _ => None,
        }
    }

    pub(crate) fn admits_dispatch(&self, cpu: CpuId) -> bool {
        self.reservation().is_none_or(|r| r.admitted.contains(cpu))
    }

    fn reservation(&self) -> Option<&Reservation> {
        match self {
            Self::Idle => None,
            Self::Updating(active) => Some(active),
            Self::Faulted(saved) => Some(&saved.reservation),
        }
    }

    fn updating(&mut self) -> &mut Reservation {
        let Self::Updating(active) = self else {
            unreachable!("change requires a reservation");
        };
        active
    }
}

fn add_target(mask: &mut CpuMask, target: IrqAffinity) {
    match target {
        IrqAffinity::Any => *mask = CpuMask::all(),
        IrqAffinity::Fixed(cpu) => mask.insert(cpu),
    }
}
