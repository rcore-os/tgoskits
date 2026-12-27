//! The controller supplies addressability, the registry owns admission and
//! sharing. No device access is allowed while resolving the final target.

use super::{Registry, RegistryState};
use crate::{
    AutoEnable, CpuMask, IrqAffinity, IrqError, IrqId, IrqOps, IrqPlacement, IrqRequest, IrqScope,
};

#[derive(Clone, Copy)]
pub(super) struct Placement {
    pub(super) affinity: IrqAffinity,
    pub(super) shared: Option<IrqAffinity>,
    pub(super) configure: bool,
}

/// A read-only snapshot, prepared without holding the metadata lock.
pub(super) struct Targets {
    allowed: CpuMask,
    online: CpuMask,
}

impl<O: IrqOps> Registry<O> {
    pub(super) fn plan_request(
        &self,
        irq: IrqId,
        request: &IrqRequest,
    ) -> Result<Placement, IrqError> {
        let shared = self.with_state(|state| state.shared_target(irq, request))?;
        let targets = if request.scope == IrqScope::Global && shared.is_none() {
            self.read_targets(irq, request.placement)?
        } else {
            None
        };
        self.with_state(|state| {
            let affinity = if request.scope == IrqScope::Global {
                self.resolve_placement(
                    state,
                    request.placement,
                    shared,
                    targets.as_ref(),
                    request.auto_enable == AutoEnable::No,
                )?
            } else {
                IrqAffinity::Any
            };
            // A disabled source retains its previous destination. A new
            // default owner must not inherit a stale fixed target.
            let configure = request.scope == IrqScope::Global
                && (affinity != IrqAffinity::Any
                    || state.descriptor_ids.get(&irq).is_some_and(|&index| {
                        state.descriptors[index].global_affinity != IrqAffinity::Any
                    }));
            Ok(Placement {
                affinity,
                shared,
                configure,
            })
        })
    }

    pub(super) fn read_targets(
        &self,
        irq: IrqId,
        policy: IrqPlacement,
    ) -> Result<Option<Targets>, IrqError> {
        if policy == IrqPlacement::Default && self.housekeeping.is_none() {
            return Ok(None);
        }
        if let IrqPlacement::Fixed(cpu) = policy
            && (cpu.0 >= CpuMask::CAPACITY
                || self.housekeeping.is_some_and(|hk| !hk.cpus.contains(cpu)))
        {
            return Err(IrqError::InvalidCpu);
        }
        let reachable = self.ops.reachable_cpus(irq)?;
        let allowed = CpuMask::try_from_cpus(
            reachable
                .iter()
                .filter(|&cpu| self.housekeeping.is_none_or(|hk| hk.cpus.contains(cpu))),
        )?;
        let online =
            CpuMask::try_from_cpus(allowed.iter().filter(|&cpu| self.ops.cpu_online(cpu)))?;
        Ok(Some(Targets { allowed, online }))
    }

    pub(super) fn resolve_placement(
        &self,
        state: &RegistryState,
        policy: IrqPlacement,
        shared: Option<IrqAffinity>,
        targets: Option<&Targets>,
        allow_deferred: bool,
    ) -> Result<IrqAffinity, IrqError> {
        if let Some(current) = shared {
            return match (current, policy) {
                (_, IrqPlacement::Default) => Ok(current),
                (IrqAffinity::Fixed(_), IrqPlacement::Prefer(_)) => Ok(current),
                (IrqAffinity::Fixed(owner), IrqPlacement::Fixed(cpu)) if owner == cpu => {
                    if state.starting_cpus.contains(cpu) {
                        return Err(IrqError::CpuOffline);
                    }
                    Ok(current)
                }
                _ => Err(IrqError::Busy),
            };
        }
        let Some(targets) = targets else {
            // Unconstrained Default is the only request that needs no
            // single-target capability from the platform.
            return Ok(IrqAffinity::Any);
        };
        if targets.allowed.is_empty() {
            return Err(IrqError::InvalidCpu);
        }
        let eligible = |cpu| !state.unavailable_global_targets.contains(cpu);
        if let IrqPlacement::Fixed(cpu) = policy {
            if !targets.allowed.contains(cpu) {
                return Err(IrqError::InvalidCpu);
            }
            if !eligible(cpu) || !targets.online.contains(cpu) {
                return Err(IrqError::CpuOffline);
            }
            return Ok(IrqAffinity::Fixed(cpu));
        }

        let preferred = match policy {
            IrqPlacement::Prefer(cpu) => Some(cpu),
            _ => None,
        };
        let default = self.housekeeping.map(|hk| hk.default_cpu);
        let choose = |available: CpuMask| {
            preferred
                .into_iter()
                .chain(default)
                .chain(available.iter())
                .find(|&cpu| available.contains(cpu) && eligible(cpu))
        };
        if let Some(cpu) = choose(targets.online) {
            return Ok(IrqAffinity::Fixed(cpu));
        }
        // A pre-registered console may need a secondary's controller. Only
        // CPUs in the explicit boot plan may defer activation. Hot-unplugged
        // CPUs and strict requests never take this path.
        if allow_deferred && preferred.is_some() {
            let starting = CpuMask::try_from_cpus(
                targets
                    .allowed
                    .iter()
                    .filter(|&cpu| state.starting_cpus.contains(cpu)),
            )?;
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
        match self.descriptor_ids.get(&irq) {
            Some(&index) => self.descriptors[index].shared_target(request),
            None => Ok(None),
        }
    }
}
