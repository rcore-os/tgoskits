//! Read capabilities without the metadata lock. Resolve again under the
//! admission lock using live sharing constraints and the current offline set.

use super::{Registry, RegistryState};
use crate::{
    AutoEnable, CpuId, CpuMask, IrqAffinity, IrqError, IrqHandle, IrqId, IrqOps, IrqPlacement,
    IrqRequest, IrqScope,
};

pub(super) struct Placement {
    pub(super) shared: Option<IrqAffinity>,
    pub(super) policy: IrqPlacement,
    targets: Option<Targets>,
    allow_deferred: bool,
}

impl Placement {
    pub(super) fn reachable(&self) -> Result<CpuMask, IrqError> {
        self.targets
            .as_ref()
            .map(|targets| targets.reachable)
            .ok_or(IrqError::Unsupported)
    }
}

struct Targets {
    reachable: CpuMask,
    allowed: CpuMask,
    online: CpuMask,
}

impl<O: IrqOps> Registry<O> {
    pub(super) fn plan_request(
        &self,
        irq: IrqId,
        request: &IrqRequest,
    ) -> Result<Placement, IrqError> {
        let (shared, constrained) = self.with_state(|state| {
            Ok::<_, IrqError>((
                state.shared_target(irq, request)?,
                !state.unavailable_global_targets.is_empty(),
            ))
        })?;
        let policy = request.placement;
        let targets = if request.scope == IrqScope::Global && shared.is_none() {
            self.read_targets(irq, policy, constrained)?
        } else {
            None
        };
        Ok(Placement {
            shared,
            policy,
            targets,
            allow_deferred: request.auto_enable == AutoEnable::No,
        })
    }

    pub(super) fn plan_migration(
        &self,
        handle: IrqHandle,
        requested: IrqPlacement,
    ) -> Result<Placement, IrqError> {
        let (policy, constrained) = self.with_state(|state| {
            let desc = state.descriptor(handle.irq)?;
            Ok::<_, IrqError>((
                desc.migration_policy(handle, requested)?,
                !state.unavailable_global_targets.is_empty(),
            ))
        })?;
        let targets = self.read_targets(handle.irq, policy, constrained)?;
        Ok(Placement {
            shared: None,
            policy,
            targets,
            allow_deferred: false,
        })
    }

    pub(super) fn plan_lease(&self, irq: IrqId, cpu: CpuId) -> Result<Placement, IrqError> {
        let policy = IrqPlacement::Fixed(cpu);
        Ok(Placement {
            shared: None,
            policy,
            targets: self.read_targets(irq, policy, true)?,
            allow_deferred: false,
        })
    }

    fn read_targets(
        &self,
        irq: IrqId,
        policy: IrqPlacement,
        constrained: bool,
    ) -> Result<Option<Targets>, IrqError> {
        if policy == IrqPlacement::Default && self.housekeeping.is_none() && !constrained {
            return Ok(None);
        }
        if let IrqPlacement::Fixed(cpu) = policy
            && (cpu.0 >= CpuMask::CAPACITY
                || self.housekeeping.is_some_and(|hk| !hk.cpus.contains(cpu)))
        {
            return Err(IrqError::InvalidCpu);
        }
        let reachable = self.ops.reachable_cpus(irq)?;
        let allowed = self
            .housekeeping
            .map_or(reachable, |hk| reachable.intersection(hk.cpus));
        let online =
            CpuMask::try_from_cpus(allowed.iter().filter(|&cpu| self.ops.cpu_online(cpu)))?;
        Ok(Some(Targets {
            reachable,
            allowed,
            online,
        }))
    }

    pub(super) fn resolve_placement(
        &self,
        state: &RegistryState,
        plan: &Placement,
    ) -> Result<IrqAffinity, IrqError> {
        let policy = plan.policy;
        if let Some(current) = plan.shared {
            return match (current, policy) {
                (_, IrqPlacement::Default) | (IrqAffinity::Fixed(_), IrqPlacement::Prefer(_)) => {
                    Ok(current)
                }
                (IrqAffinity::Fixed(owner), IrqPlacement::Fixed(cpu)) if owner == cpu => {
                    if state.starting_cpus.contains(cpu)
                        || state.unavailable_global_targets.contains(cpu)
                    {
                        return Err(IrqError::CpuOffline);
                    }
                    Ok(current)
                }
                _ => Err(IrqError::Busy),
            };
        }
        let Some(targets) = &plan.targets else {
            // Admission may have closed after we prepared an unrestricted
            // default. Do not re-enter the controller while holding the lock.
            if !state.unavailable_global_targets.is_empty() {
                return Err(IrqError::CpuOffline);
            }
            return Ok(IrqAffinity::Any);
        };
        if targets.allowed.is_empty() {
            return Err(IrqError::InvalidCpu);
        }
        let online = targets.online.without(state.unavailable_global_targets);
        if let IrqPlacement::Fixed(cpu) = policy {
            if !targets.allowed.contains(cpu) {
                return Err(IrqError::InvalidCpu);
            }
            return online
                .contains(cpu)
                .then_some(IrqAffinity::Fixed(cpu))
                .ok_or(IrqError::CpuOffline);
        }

        let preferred = match policy {
            IrqPlacement::Prefer(cpu) => Some(cpu),
            _ => None,
        };
        let default = self.housekeeping.map(|hk| hk.default_cpu);
        let choose = |available: CpuMask| {
            preferred
                .filter(|&cpu| available.contains(cpu))
                .or_else(|| default.filter(|&cpu| available.contains(cpu)))
                .or_else(|| available.iter().next())
        };
        if let Some(cpu) = choose(online) {
            return Ok(IrqAffinity::Fixed(cpu));
        }
        // Only a pre-registered, masked preferred source can wait for a
        // planned secondary. Never reinterpret hot-unplug as startup.
        if plan.allow_deferred && preferred.is_some() {
            let starting = targets
                .allowed
                .intersection(state.starting_cpus)
                .without(state.unavailable_global_targets);
            if let Some(cpu) = choose(starting) {
                return Ok(IrqAffinity::Fixed(cpu));
            }
        }
        Err(IrqError::CpuOffline)
    }
}

impl RegistryState {
    pub(super) fn shared_target(
        &self,
        irq: IrqId,
        request: &IrqRequest,
    ) -> Result<Option<IrqAffinity>, IrqError> {
        match self.get(irq) {
            Some(desc) => desc.shared_target(request),
            None => Ok(None),
        }
    }
}
