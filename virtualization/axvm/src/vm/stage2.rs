//! VM-side stage-2 direct-mapping service.
//!
//! [`AxStage2Remap`] implements the device-facing [`Stage2Remap`] port for
//! one VM: it tracks which graph node owns which committed mapping, turns
//! mapping requests into nested-page-table updates through the VM's shared
//! address-space handle, and answers fault-path diagnosis queries.
//!
//! Updates serialize on the registry before taking the address-space lock.
//! No device callback runs under either lock. Fault diagnosis sees only the
//! final registry, and never the intermediate entries of a relocation.

use std::{collections::BTreeMap, mem::ManuallyDrop, string::ToString, sync::Arc};

use ax_std::os::arceos::sync::RawSpinLock;
use axaddrspace::{AddrSpace, LinearMapping};
use axdevice::{DeviceNodeId, DirectMapping, DirectMappingFault, IvshmemDirectPlan, Stage2Remap};
use axdevice_base::DeviceError;
use axvm_types::{GuestPhysAddr, HostPhysAddr, MappingFlags};

use crate::{AxVmError, AxVmResult};

type GuestSpace = AddrSpace<crate::arch::current::ArchNestedPageTable>;

/// Plans own the backing, including while an endpoint is being stopped.
#[derive(Default)]
struct Registry {
    frozen: bool,
    // A PTE removal does not retire cached translations. Retain one pin per
    // endpoint across every relocation, even if an update rolls back. Losing
    // the VM without a successful retirement must not release those pages.
    pins: BTreeMap<DeviceNodeId, ManuallyDrop<Arc<IvshmemDirectPlan>>>,
    plans: BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    /// A failed rollback leaves translation state uncertain. Keep the new
    /// backing too and reject further edits until the entire root is cleared.
    quarantined: Option<Arc<IvshmemDirectPlan>>,
}

/// Prevent BAR relocation while a replacement root is being prepared and
/// installed. No spin lock is held while waiting for vCPU acknowledgements.
pub(crate) struct FrozenBars {
    service: Arc<AxStage2Remap>,
    pub(crate) plans: BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    pub(crate) candidate: BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    pending: Option<axdevice::PausedPciWrite>,
}

impl FrozenBars {
    /// Stage an endpoint change without touching the live table or route.
    pub(crate) fn stage(&mut self, pending: axdevice::PausedPciWrite) -> AxVmResult<bool> {
        let (owner, plan) = pending.mapping();
        let changed = match (self.plans.get(owner), plan) {
            (Some(previous), Some(next)) => previous.mappings() != next.mappings(),
            (None, None) => false,
            _ => true,
        };
        if let Some(plan) = plan {
            let registry = self.service.committed.lock_irqsave();
            if registry
                .pins
                .get(owner)
                .is_some_and(|pin| !pin.shares_storage(plan))
            {
                return Err(AxVmError::invalid_state(
                    "stage shared BAR",
                    "backing changed during this run",
                ));
            }
            drop(registry);
            self.candidate.insert(owner.clone(), plan.clone());
        } else {
            self.candidate.remove(owner);
        }
        self.pending = Some(pending);
        Ok(changed)
    }

    /// Called after every vCPU accepted the root and old translations retired.
    pub(crate) fn publish(&mut self) -> AxVmResult {
        if let Some(write) = self.pending.take() {
            write
                .commit()
                .map_err(|error| AxVmError::device("publish shared BAR", error))?;
            let mut registry = self.service.committed.lock_irqsave();
            for (id, plan) in &self.candidate {
                registry
                    .pins
                    .entry(id.clone())
                    .or_insert_with(|| ManuallyDrop::new(plan.clone()));
            }
            core::mem::swap(&mut registry.plans, &mut self.candidate);
        }
        Ok(())
    }
}

impl Drop for FrozenBars {
    fn drop(&mut self) {
        self.service.committed.lock_irqsave().frozen = false;
    }
}

/// Stage-2 update service for one VM.
pub struct AxStage2Remap {
    address_space: Arc<RawSpinLock<GuestSpace>>,
    committed: RawSpinLock<Registry>,
}

impl AxStage2Remap {
    /// Creates the service over one VM's shared address-space handle.
    pub(crate) fn new(address_space: Arc<RawSpinLock<GuestSpace>>) -> Self {
        Self {
            address_space,
            committed: RawSpinLock::new(Registry::default()),
        }
    }

    pub(crate) fn freeze(self: &Arc<Self>) -> AxVmResult<FrozenBars> {
        let mut registry = self.committed.lock_irqsave();
        if registry.frozen || registry.quarantined.is_some() {
            return Err(AxVmError::invalid_state(
                "prepare translation root",
                "BAR registry unavailable",
            ));
        }
        let plans = registry.plans.clone();
        registry.frozen = true;
        Ok(FrozenBars {
            service: self.clone(),
            candidate: plans.clone(),
            pending: None,
            plans,
        })
    }

    /// Complete device stop after every vCPU returned and all roots were
    /// invalidated, or after a preparation that never started a vCPU.
    pub(crate) fn retire_stopped_bars(&self) -> AxVmResult {
        let pins = {
            let mut registry = self.committed.lock_irqsave();
            if registry.frozen || !registry.plans.is_empty() || registry.quarantined.is_some() {
                return Err(AxVmError::invalid_state(
                    "retire shared BARs",
                    "stage-2 mappings remain",
                ));
            }
            core::mem::take(&mut registry.pins)
        };
        for pin in pins.into_values() {
            drop(ManuallyDrop::into_inner(pin));
        }
        Ok(())
    }

    /// Build an unpublished root without holding the live translation lock
    /// during page allocation. Failed construction leaves the old root intact.
    pub(crate) fn prepare_root(
        &self,
        levels: usize,
        mappings: impl IntoIterator<Item = LinearMapping>,
    ) -> AxVmResult<GuestSpace> {
        let (base, size) = {
            let space = self.address_space.lock_irqsave();
            (space.base(), space.size())
        };
        let table = crate::arch::current::ArchNestedPageTable::new(levels)?;
        let mut space = GuestSpace::new_empty(table, base, size)
            .map_err(|error| AxVmError::from_addrspace("prepare translation root", error))?;
        for mapping in mappings {
            space
                .map_linear(mapping.guest, mapping.host, mapping.size, mapping.flags)
                .map_err(|error| AxVmError::from_addrspace("prepare guest mapping", error))?;
        }
        Ok(space)
    }

    /// Only the control owner can reset a stopped root. Stop must not depend
    /// on allocating a replacement, even under memory pressure.
    pub(crate) fn clear_stopped(&self) -> AxVmResult {
        self.reset_stopped(None)
    }

    pub(super) fn install_boot_root(&self, root: GuestSpace) -> AxVmResult {
        self.reset_stopped(Some(root))
    }

    fn reset_stopped(&self, replacement: Option<GuestSpace>) -> AxVmResult {
        let retired_space;
        let retired_registry;
        {
            let mut registry = self.committed.lock_irqsave();
            if registry.frozen || !registry.pins.is_empty() {
                return Err(AxVmError::invalid_state(
                    "reset translation root",
                    "BAR registry is frozen or still pinned",
                ));
            }
            let mut space = self.address_space.lock_irqsave();
            if let Some(root) = replacement {
                retired_space = Some(std::mem::replace(&mut *space, root));
            } else {
                space.clear();
                retired_space = None;
            }
            retired_registry = std::mem::take(&mut *registry);
        }
        drop((retired_space, retired_registry));
        Ok(())
    }

    fn stage2_flags(writable: bool, uncached: bool) -> MappingFlags {
        // Stage-2 has no privilege distinction; guests reach these mappings
        // from their own stage-1 translations. A device range whose producer
        // and consumer only agree through explicit memory ordering must stay
        // non-cacheable, so the guest never has to run cache maintenance on
        // shared-memory transport bytes.
        let mut flags = MappingFlags::READ | MappingFlags::USER;
        if writable {
            flags |= MappingFlags::WRITE;
        }
        if uncached {
            flags |= MappingFlags::UNCACHED;
        }
        flags
    }

    pub(crate) fn translation(mapping: &DirectMapping) -> LinearMapping {
        LinearMapping {
            guest: GuestPhysAddr::from(mapping.gpa_base() as usize),
            host: HostPhysAddr::from(mapping.hpa_base() as usize),
            size: mapping.size() as usize,
            flags: Self::stage2_flags(mapping.writable(), mapping.uncached()),
        }
    }

    // IvshmemMemoryLayout packs state, common and output sections in order.
    // Only the mapped prefix is ours. The reserved BAR tail is not.
    fn remove(space: &mut GuestSpace, sections: &[DirectMapping]) -> AxVmResult {
        let Some((first, rest)) = sections.split_first() else {
            return Ok(());
        };
        let mut end = first.gpa_base() + first.size();
        for mapping in rest {
            if mapping.gpa_base() != end {
                return Err(AxVmError::invalid_state(
                    "remove shared BAR",
                    "non-contiguous sections",
                ));
            }
            end += mapping.size();
        }
        space
            .unmap(
                GuestPhysAddr::from(first.gpa_base() as usize),
                (end - first.gpa_base()) as usize,
            )
            .map_err(|error| AxVmError::from_addrspace("remove shared BAR", error))
    }
}

impl Stage2Remap for AxStage2Remap {
    fn replace_ivshmem(
        &self,
        owner: &DeviceNodeId,
        plan: Option<Arc<IvshmemDirectPlan>>,
    ) -> Result<(), DeviceError> {
        let mut registry = self.committed.lock_irqsave();
        if registry.frozen {
            return Err(DeviceError::ResourceBusy {
                resource: "translation root".into(),
                operation: "replace shared BAR",
            });
        }
        if registry.quarantined.is_some() {
            return Err(DeviceError::InvalidState {
                operation: "replace shared BAR",
                detail: "stage-2 rollback requires a root reset".into(),
            });
        }
        let old = registry.plans.get(owner).cloned();
        let sections = plan.as_ref().map_or(&[][..], |p| p.mappings());
        if old.as_ref().map_or(&[][..], |p| p.mappings()) == sections {
            return Ok(());
        }
        for (other, current) in &registry.plans {
            if other != owner
                && current.mappings().iter().any(|a| {
                    sections.iter().any(|b| {
                        a.gpa_base() < b.gpa_base() + b.size()
                            && b.gpa_base() < a.gpa_base() + a.size()
                    })
                })
            {
                return Err(DeviceError::ResourceBusy {
                    resource: format!("shared BAR owned by {other}"),
                    operation: "replace shared BAR",
                });
            }
        }
        if let Some(next) = &plan {
            if let Some(pin) = registry.pins.get(owner) {
                if !pin.shares_storage(next) {
                    return Err(DeviceError::InvalidState {
                        operation: "replace shared BAR",
                        detail: "backing changed before translation retirement".into(),
                    });
                }
            } else {
                registry
                    .pins
                    .insert(owner.clone(), ManuallyDrop::new(next.clone()));
            }
        }
        let mut space = self.address_space.lock_irqsave();
        let mut installed = 0;
        let result = (|| {
            for section in sections {
                let entry = Self::translation(section);
                space
                    .map_linear(entry.guest, entry.host, entry.size, entry.flags)
                    .map_err(|error| AxVmError::from_addrspace("install shared BAR", error))?;
                installed += 1;
            }
            if let Some(previous) = old {
                Self::remove(&mut space, previous.mappings())?;
            }
            Ok::<_, AxVmError>(())
        })();
        if let Err(error) = result {
            if Self::remove(&mut space, &sections[..installed]).is_err() {
                registry.quarantined = plan;
            }
            return Err(DeviceError::Backend {
                operation: "replace shared BAR",
                detail: error.to_string(),
            });
        }
        let retired = match plan {
            Some(plan) => registry.plans.insert(owner.clone(), plan),
            None => registry.plans.remove(owner),
        };
        drop(space);
        drop(registry);
        drop(retired);
        Ok(())
    }

    fn diagnose(&self, gpa: u64) -> Option<DirectMappingFault> {
        let committed = self.committed.lock_irqsave();
        for (owner, mappings) in committed.plans.iter() {
            for mapping in mappings.mappings() {
                let start = mapping.gpa_base();
                if gpa >= start && gpa < start + mapping.size() {
                    return Some(DirectMappingFault::new(
                        owner.clone(),
                        mapping.label(),
                        mapping.writable(),
                    ));
                }
            }
        }
        None
    }
}
