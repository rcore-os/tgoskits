//! Page-table materialization, BAR backing pins, and fault diagnostics.
//!
//! Only the control owner installs or retires roots. The diagnostic view is
//! derived from its committed revision and never participates in a commit.

use std::{collections::BTreeMap, mem::ManuallyDrop, sync::Arc};

use ax_std::os::arceos::sync::RawSpinLock;
use axaddrspace::{AddrSpace, MappingOwner, Stage2Root};
use axdevice::{DeviceNodeId, DirectMappingFault, IvshmemDirectPlan, PausedPciWrite, Stage2Remap};

use crate::{
    AxVmError, AxVmResult,
    guest_memory::{CommittedMappings, MemoryRevision},
};

type GuestSpace = AddrSpace<crate::arch::current::ArchNestedPageTable>;

#[derive(Default)]
struct Materialized {
    // Keep one backing pin per endpoint for the run, even after BAR decoding
    // is disabled. Only explicit root retirement may release these pins.
    pins: BTreeMap<DeviceNodeId, ManuallyDrop<Arc<IvshmemDirectPlan>>>,
    views: Vec<(DeviceNodeId, axdevice::DirectMapping)>,
}

/// One owner transaction, based on the exact published run revision.
pub(crate) struct Stage2Transaction {
    pub(crate) base: MemoryRevision,
    pub(crate) pci: Option<PausedPciWrite>,
}

impl Stage2Transaction {
    pub(crate) fn new(base: &CommittedMappings) -> Self {
        Self {
            base: base.revision(),
            pci: None,
        }
    }

    pub(crate) fn stage(
        &mut self,
        materializer: &AxStage2Remap,
        committed: &CommittedMappings,
        pending: PausedPciWrite,
    ) -> AxVmResult<bool> {
        let (owner, plan) = pending.mapping();
        if let Some(plan) = plan
            && materializer
                .materialized
                .lock_irqsave()
                .pins
                .get(owner)
                .is_some_and(|pin| !pin.shares_storage(plan))
        {
            return Err(AxVmError::invalid_state(
                "stage shared BAR",
                "backing changed during this run",
            ));
        }
        let changed = committed.bars().get(owner).map(|plan| plan.mappings())
            != plan.map(|plan| plan.mappings());
        self.pci = Some(pending);
        Ok(changed)
    }

    /// Confirm endpoint configuration only after the owner accepts its mapping.
    pub(crate) fn confirm_pci(self) -> AxVmResult {
        if let Some(write) = self.pci {
            write
                .commit()
                .map_err(|error| AxVmError::device("publish shared BAR", error))?;
        }
        Ok(())
    }
}

/// Stage-2 update service for one VM.
pub struct AxStage2Remap {
    address_space: Arc<RawSpinLock<GuestSpace>>,
    materialized: RawSpinLock<Materialized>,
}

impl AxStage2Remap {
    /// Creates the service over one VM's shared address-space handle.
    pub(crate) fn new(address_space: Arc<RawSpinLock<GuestSpace>>) -> Self {
        Self {
            address_space,
            materialized: RawSpinLock::new(Materialized::default()),
        }
    }

    /// Clear an inactive root before releasing any backing pins. The owner
    /// must first join vCPUs and retire every CPU's cached translations.
    pub(crate) fn retire_stopped_root(&self) {
        let retired = {
            let mut materialized = self.materialized.lock_irqsave();
            self.address_space.lock_irqsave().clear();
            core::mem::take(&mut *materialized)
        };
        for pin in retired.pins.into_values() {
            drop(ManuallyDrop::into_inner(pin));
        }
    }

    /// Refresh fault diagnostics and retain backing for the committed BARs.
    pub(crate) fn publish_committed(&self, committed: &CommittedMappings) {
        let views = committed
            .bars()
            .iter()
            .flat_map(|(id, plan)| {
                plan.mappings()
                    .iter()
                    .copied()
                    .map(|mapping| (id.clone(), mapping))
            })
            .collect();
        let mut materialized = self.materialized.lock_irqsave();
        for (id, plan) in committed.bars() {
            materialized
                .pins
                .entry(id.clone())
                .or_insert_with(|| ManuallyDrop::new(plan.clone()));
        }
        materialized.views = views;
    }

    /// Build an unpublished root without holding the live translation lock
    /// during page allocation. Failed construction leaves the old root intact.
    pub(crate) fn prepare_root(
        &self,
        levels: usize,
        mappings: CommittedMappings,
    ) -> AxVmResult<Stage2Root<crate::arch::current::ArchNestedPageTable, CommittedMappings>> {
        let (base, size) = {
            let space = self.address_space.lock_irqsave();
            (space.base(), space.size())
        };
        let table = crate::arch::current::ArchNestedPageTable::new(levels)?;
        Stage2Root::prepare(table, base, size, mappings)
            .map_err(|error| AxVmError::from_addrspace("prepare translation root", error))
    }

    /// The boot root is inactive and already referenced by the prepared vCPU
    /// backends. Preparation failure is cleaned up by the owner without
    /// exposing this root to a guest.
    pub(crate) fn install_boot_mappings(&self, committed: &CommittedMappings) -> AxVmResult {
        Stage2Root::populate_inactive(&mut self.address_space.lock_irqsave(), committed)
            .map_err(|error| AxVmError::from_addrspace("prepare guest mapping", error))
    }
}

// SAFETY: the control owner constructs snapshots only from validated RAM
// leases, retained BAR owners and the VM's reserved host/device windows.
// It stops entry and DMA before switching roots and retains both snapshots
// during partial installation and failed invalidation.
unsafe impl MappingOwner for CommittedMappings {
    fn mappings(&self) -> impl Iterator<Item = axaddrspace::LinearMapping> {
        self.translations()
    }
}

impl Stage2Remap for AxStage2Remap {
    fn diagnose(&self, gpa: u64) -> Option<DirectMappingFault> {
        let materialized = self.materialized.lock_irqsave();
        materialized.views.iter().find_map(|(owner, mapping)| {
            let start = mapping.gpa_base();
            (gpa >= start && gpa - start < mapping.size()).then(|| {
                DirectMappingFault::new(owner.clone(), mapping.label(), mapping.writable())
            })
        })
    }
}
