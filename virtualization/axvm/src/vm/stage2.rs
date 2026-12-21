//! VM-side stage-2 direct-mapping service.
//!
//! [`AxStage2Remap`] is the control-owner materialization helper for one VM.
//! Devices submit target views through [`Stage2Remap`]; this module builds
//! candidate roots and answers fault-path diagnosis queries.
//!
//! Updates serialize on the registry before taking the address-space lock.
//! No device callback runs under either lock. Fault diagnosis sees only the
//! final registry, and never the intermediate entries of a relocation.

use std::{collections::BTreeMap, mem::ManuallyDrop, sync::Arc};

use ax_std::os::arceos::sync::RawSpinLock;
use axaddrspace::{AddrSpace, LinearMapping};
use axdevice::{DeviceNodeId, DirectMapping, DirectMappingFault, IvshmemDirectPlan, Stage2Remap};
use axdevice_base::DeviceError;
use axvm_types::{GuestPhysAddr, HostPhysAddr, MappingFlags};

use crate::{AxVmError, AxVmResult, guest_memory::CommittedMappings};

type GuestSpace = AddrSpace<crate::arch::current::ArchNestedPageTable>;

/// Plans own the backing, including while an endpoint is being stopped.
#[derive(Default)]
struct Registry {
    frozen: bool,
    // A PTE removal does not retire cached translations. Retain one pin per
    // endpoint across every relocation, even if an update rolls back. Losing
    // the VM without a successful retirement must not release those pages.
    pins: BTreeMap<DeviceNodeId, ManuallyDrop<Arc<IvshmemDirectPlan>>>,
    /// Materialized diagnosis view. The control owner's committed snapshot is
    /// the authority for the next root; this cache is never used to authorize
    /// a mapping update.
    views: BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    /// A failed rollback leaves translation state uncertain. Keep the new
    /// backing too and reject further edits until the entire root is cleared.
    quarantined: Option<Arc<IvshmemDirectPlan>>,
}

/// Prevent BAR relocation while a replacement root is being prepared and
/// installed. No spin lock is held while waiting for vCPU acknowledgements.
pub(crate) struct Stage2Transaction {
    service: Arc<AxStage2Remap>,
    pub(crate) base: BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    pub(crate) candidate: BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    pending: Option<axdevice::PausedPciWrite>,
}

impl Stage2Transaction {
    /// Stage an endpoint change without touching the live table or route.
    pub(crate) fn stage(&mut self, pending: axdevice::PausedPciWrite) -> AxVmResult<bool> {
        let (owner, plan) = pending.mapping();
        let changed = match (self.base.get(owner), plan) {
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
        }
        Ok(())
    }
}

impl Drop for Stage2Transaction {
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

    pub(crate) fn freeze(
        self: &Arc<Self>,
        base: &BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>,
    ) -> AxVmResult<Stage2Transaction> {
        let mut registry = self.committed.lock_irqsave();
        if registry.frozen || registry.quarantined.is_some() {
            return Err(AxVmError::invalid_state(
                "prepare translation root",
                "BAR registry unavailable",
            ));
        }
        registry.frozen = true;
        Ok(Stage2Transaction {
            service: self.clone(),
            candidate: base.clone(),
            pending: None,
            base: base.clone(),
        })
    }

    /// Complete device stop after every vCPU returned and all roots were
    /// invalidated, or after a preparation that never started a vCPU.
    pub(crate) fn retire_stopped_bars(&self) -> AxVmResult {
        let pins = {
            let mut registry = self.committed.lock_irqsave();
            if registry.frozen || !registry.views.is_empty() || registry.quarantined.is_some() {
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

    /// Refreshes the diagnosis materialization from the control owner's
    /// committed snapshot. This cache is never an authorization source.
    pub(crate) fn publish_committed(&self, committed: &CommittedMappings) {
        self.committed.lock_irqsave().views = committed.bars().clone();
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
}

impl Stage2Remap for AxStage2Remap {
    fn submit_target(
        &self,
        _owner: &DeviceNodeId,
        _plan: Option<&Arc<IvshmemDirectPlan>>,
    ) -> Result<(), DeviceError> {
        // The control owner receives the authenticated `PausedPciWrite` and
        // materializes its target in `Stage2Transaction`. Device callbacks
        // must not mutate the live root here.
        Ok(())
    }

    fn diagnose(&self, gpa: u64) -> Option<DirectMappingFault> {
        let committed = self.committed.lock_irqsave();
        for (owner, mappings) in committed.views.iter() {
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
