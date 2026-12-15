//! Prepare translations in task context and retain both roots until retirement.

use std::sync::Arc;

use axaddrspace::{AddrSpace, LinearMapping};
use axvm_types::NestedPagingConfig;

use super::{Confirmation, Owner};
use crate::{
    AxVmError, AxVmResult, OperationId, VmStatus,
    arch::current::{ArchNestedPageTable, CurrentArch},
    architecture::ArchOps,
    guest_memory::{
        CommittedRam, DecodeMemory, GuestRange, MappingLease, MemoryRevision, MemoryUpdate,
        OwnedRamGrant, OwnedRamUpdate,
    },
    runtime::vcpus::VcpuCommand,
    vm::stage2::{AxStage2Remap, FrozenBars},
};

/// Installation may have reached only some owners when it fails. This value
/// remains attached to the run, preserving its root and all new backing leases.
pub(super) struct PreparedMemoryUpdate {
    space: AddrSpace<ArchNestedPageTable>,
    leases: Vec<MappingLease>,
    decode: Arc<DecodeMemory>,
    revision: MemoryRevision,
    root: NestedPagingConfig,
    owner: CommittedRam,
    // A partially installed root can outlive the update gate after failure.
    _bars: Vec<Arc<axdevice::IvshmemDirectPlan>>,
}

impl Owner {
    fn prepare_memory_update(
        &self,
        update: Option<&MemoryUpdate>,
        expected: MemoryRevision,
        bars: &FrozenBars,
    ) -> AxVmResult<PreparedMemoryUpdate> {
        let run = self
            .run
            .as_ref()
            .ok_or_else(|| AxVmError::invalid_state("update guest memory", "no active run"))?;
        if run.pending_memory.is_some() || run.memory_operation.is_some() {
            return Err(AxVmError::invalid_state(
                "update guest memory",
                "an installed translation transaction still needs cleanup",
            ));
        }
        // Replay guard: the request must describe the run's published revision.
        // A rejected request never reaches the translation table.
        if run.revision != expected {
            return Err(AxVmError::StaleRevision {
                expected,
                current: run.revision,
            });
        }
        let revision = MemoryRevision {
            run: run.id,
            sequence: run.revision.sequence.checked_add(1).ok_or_else(|| {
                AxVmError::resource_unavailable("memory revision", "revision generation exhausted")
            })?,
        };
        let Some(committed) = run.committed.as_ref() else {
            return Err(AxVmError::unsupported(
                "update guest memory",
                "this run's RAM is not fully owned by its lease ledger",
            ));
        };
        if committed.revision() != run.revision {
            return Err(AxVmError::StaleRevision {
                expected: committed.revision(),
                current: run.revision,
            });
        }
        let owner = match update {
            Some(update) => committed.commit(update, revision)?,
            None => CommittedRam::from_leases(revision, &committed.leases())?,
        };
        let resources = &self.vm.resources;
        let mut devices = Vec::new();
        if let Some(layout) = &resources.address_layout {
            devices.extend(layout.mappings().iter().map(|mapping| LinearMapping {
                guest: mapping.gpa,
                host: mapping.hpa,
                size: mapping.size,
                flags: mapping.flags,
            }));
        }
        // The live table is evidence only. Build both the expected and the
        // replacement views exclusively from retained owners.
        let mut expected = devices.clone();
        for plan in bars.plans.values() {
            expected.extend(plan.mappings().iter().map(AxStage2Remap::translation));
        }
        for plan in bars.candidate.values() {
            devices.extend(plan.mappings().iter().map(AxStage2Remap::translation));
        }
        expected.extend(committed.grants().iter().map(ram_translation));
        expected.sort_unstable_by_key(|entry| entry.guest);
        let live = resources
            .address_space
            .lock_irqsave()
            .linear_mappings()
            .map_err(|error| AxVmError::from_addrspace("snapshot guest translations", error))?;
        if live != expected {
            return Err(AxVmError::invalid_state(
                "update guest memory",
                "guest translations disagree with the retained RAM and device mappings",
            ));
        }
        let old = self.vm.resources.nested_paging;
        let table = ArchNestedPageTable::new(old.levels)?;
        let address_space = self.vm.resources.address_space.lock_irqsave();
        let mut space = AddrSpace::new_empty(table, address_space.base(), address_space.size())
            .map_err(|error| AxVmError::from_addrspace("prepare translation root", error))?;
        drop(address_space);
        for mapping in devices
            .into_iter()
            .chain(owner.grants().iter().map(ram_translation))
        {
            space
                .map_linear(mapping.guest, mapping.host, mapping.size, mapping.flags)
                .map_err(|error| AxVmError::from_addrspace("prepare guest mapping", error))?;
        }
        let root = NestedPagingConfig {
            root_paddr: space.page_table_root(),
            ..old
        };
        let leases = owner.leases();
        Ok(PreparedMemoryUpdate {
            space,
            decode: Arc::new(DecodeMemory::new(leases.clone())),
            leases,
            revision,
            root,
            owner,
            _bars: bars.candidate.values().cloned().collect(),
        })
    }

    /// Replay one sealed change against its exact run revision.
    pub(super) fn update_owned_ram(
        &mut self,
        operation: OperationId,
        update: OwnedRamUpdate,
    ) -> AxVmResult<MemoryRevision> {
        self.require_free_aperture(update.range())?;
        let expected = update.expected();
        self.apply_memory_update(operation, update.into_memory_update(), expected)
    }

    /// Rejects an owner aperture that overlaps the final prepared VM's resources.
    fn require_free_aperture(&self, range: GuestRange) -> AxVmResult<()> {
        let graph = self.vm.resources.planned_devices().graph();
        for node in graph.nodes() {
            for (_, base, size) in graph.resources_for(node.id())?.mmio_ranges() {
                if overlaps(base as usize, size as usize, range) {
                    return Err(AxVmError::resource_conflict(
                        "guest aperture",
                        "the requested guest range overlaps a planned device window",
                    ));
                }
            }
        }
        if let Some(layout) = self.vm.resources.address_layout.as_ref()
            && (layout
                .mappings()
                .iter()
                .any(|mapping| overlaps(mapping.gpa.as_usize(), mapping.size, range))
                || layout
                    .owned_regions()
                    .any(|region| overlaps(region.gpa.as_usize(), region.size, range)))
        {
            return Err(AxVmError::resource_conflict(
                "guest aperture",
                "the requested guest range overlaps a planned guest mapping",
            ));
        }
        Ok(())
    }

    /// The issuing vCPU is waiting for a reply but still processes park and
    /// root commands. No device lock crosses a control-owner rendezvous.
    pub(super) fn publish_pci_write(
        &mut self,
        operation: OperationId,
        write: axdevice::PciOwnedConfigWrite,
    ) -> AxVmResult {
        let running = self.state == VmStatus::Running;
        if running {
            self.pause(operation)?;
        } else if self.state != VmStatus::Paused {
            return Err(self.transition_error(VmStatus::Paused, "publish PCI configuration"));
        }
        let result = (|| {
            let run = self.run.as_ref().expect("paused PCI owner");
            let pending = run
                .services
                .devices()
                .prepare_pci_write(write)
                .map_err(|error| AxVmError::device("prepare PCI configuration", error))?;
            let mut bars = self.vm.resources.stage2_remap.freeze()?;
            if !bars.stage(pending)? {
                // A BAR write with decoding disabled changes only the recorded
                // address. The live root and RAM revision remain valid.
                return bars.publish();
            }
            let prepared = self.prepare_memory_update(None, run.revision, &bars)?;
            self.install_memory_update(operation, prepared, bars)?;
            Ok(())
        })();
        if running
            && self.state == VmStatus::Paused
            && self.run.as_ref().is_some_and(|run| run.failure.is_none())
        {
            self.resume(operation)?;
        }
        self.publish();
        result
    }

    fn apply_memory_update(
        &mut self,
        operation: OperationId,
        update: MemoryUpdate,
        expected: MemoryRevision,
    ) -> AxVmResult<MemoryRevision> {
        // Adding a nonoverlapping lease preserves every existing translation
        // and backing owner. Physical DMA can keep using those addresses while
        // the CPU owners install the new root. Revocation still needs a driver
        // or IOMMU quiescence capability; CPU stop is not evidence of DMA stop.
        if matches!(&update, MemoryUpdate::Unmap(_))
            && !self.vm.config().pass_through_devices().is_empty()
        {
            return Err(AxVmError::unsupported(
                "update guest memory",
                "assigned host devices do not provide DMA quiescence",
            ));
        }
        let bars = self.vm.resources.stage2_remap.freeze()?;
        let prepared = self.prepare_memory_update(Some(&update), expected, &bars)?;
        self.run
            .as_mut()
            .expect("prepared memory transaction")
            .memory_operation = Some(operation);
        let result = self.install_memory_update(operation, prepared, bars);
        if let Some(run) = &mut self.run {
            run.memory_operation = None;
        }
        // Confirmation events can publish Paused while installing a root.
        // Refresh the observation after restoring execution, before replying.
        self.publish();
        result
    }

    fn install_memory_update(
        &mut self,
        operation: OperationId,
        prepared: PreparedMemoryUpdate,
        mut bars: FrozenBars,
    ) -> AxVmResult<MemoryRevision> {
        let was_ready = self.state == VmStatus::Ready;
        let was_running = self.state == VmStatus::Running;
        let stopping = self.state == VmStatus::Stopping;
        if !stopping
            && !matches!(
                self.state,
                VmStatus::Running | VmStatus::Paused | VmStatus::Ready
            )
        {
            return Err(self.transition_error(VmStatus::Paused, "update memory"));
        }
        if was_running {
            self.pause(operation)?;
        } else if was_ready {
            let run = self.run.as_ref().expect("quiesce prepared devices");
            let quiet = run.ports.suspend().and_then(|()| {
                run.services
                    .devices()
                    .suspend_lifecycle_devices()
                    .map_err(|error| AxVmError::device("suspend prepared memory producers", error))
            });
            if let Err(error) = quiet {
                let rollback = run
                    .services
                    .devices()
                    .resume_lifecycle_devices()
                    .map_err(|failure| AxVmError::device("undo prepared device suspend", failure))
                    .and_then(|()| run.ports.resume());
                if let Err(rollback) = rollback {
                    let failure =
                        AxVmError::lifecycle_rollback("quiesce prepared memory", error, rollback);
                    self.record_failure(failure.clone());
                    return Err(failure);
                }
                return Err(error);
            }
        }
        let run = self.run.as_ref().expect("memory transaction run");
        run.admission
            .store(false, std::sync::atomic::Ordering::Release);
        run.services.memory().close();
        self.pump_until(|owner| {
            owner
                .run
                .as_ref()
                .expect("memory access owner")
                .services
                .memory()
                .quiescent()
        })?;
        self.run.as_mut().expect("installing memory").pending_memory = Some(prepared);
        let result: AxVmResult<MemoryRevision> = (|| {
            let run = self.run.as_mut().expect("installing memory");
            let prepared = run.pending_memory.as_ref().expect("retained prepared root");
            let mut instances = Vec::new();
            for participant in run
                .participants
                .values_mut()
                .filter(|participant| !participant.returned)
            {
                instances.push(participant.instance);
                participant
                    .root_installed
                    .request(participant.instance, operation);
                participant.port.send(VcpuCommand::InstallRoot {
                    operation,
                    root: prepared.root,
                    revision: prepared.revision,
                    decode: prepared.decode.clone(),
                })?;
            }
            self.wait_confirm(operation, &instances, Confirmation::RootInstalled)?;
            self.invalidate_root(self.vm.resources.nested_paging)?;
            bars.publish()?;
            let run = self.run.as_mut().expect("publishing memory");
            let prepared = run
                .pending_memory
                .as_ref()
                .expect("translation installation confirmed");
            run.services
                .memory()
                .publish(prepared.revision, prepared.leases.clone())?;
            let prepared = run
                .pending_memory
                .take()
                .expect("published translation revision");
            let old_space = {
                let mut address_space = self.vm.resources.address_space.lock_irqsave();
                std::mem::replace(&mut *address_space, prepared.space)
            };
            self.vm.resources.nested_paging = prepared.root;
            run.revision = prepared.revision;
            let old_owner = run.committed.replace(prepared.owner);
            let old_decode = std::mem::replace(&mut run.decode, prepared.decode);
            // All owners use the new root and every enabled host CPU retired its
            // old translations. The old decode views retired with owner acks.
            drop((old_space, old_owner, old_decode));
            if !stopping {
                run.services.memory().reopen(run.revision)?;
            }
            Ok(run.revision)
        })();
        drop(bars);
        match result {
            Ok(revision) => {
                if was_running {
                    if let Err(error) = self.resume(operation) {
                        self.record_failure(error.clone());
                        return Err(error);
                    }
                } else if was_ready {
                    let run = self.run.as_ref().expect("resume prepared devices");
                    let resumed = run
                        .services
                        .devices()
                        .resume_lifecycle_devices()
                        .map_err(|error| {
                            AxVmError::device("resume prepared memory producers", error)
                        })
                        .and_then(|()| run.ports.resume());
                    if let Err(error) = resumed {
                        self.record_failure(error.clone());
                        return Err(error);
                    }
                }
                Ok(revision)
            }
            Err(error) => {
                self.record_failure(error.clone());
                // Both roots remain owned if any installation or retirement
                // failed. stop/destroy retries retirement after owner exits.
                Err(error)
            }
        }
    }

    pub(super) fn invalidate_root(&self, old_root: NestedPagingConfig) -> AxVmResult {
        let Some(run) = &self.run else {
            return Ok(());
        };
        struct Rendezvous<'a> {
            entry: &'a <CurrentArch as ArchOps>::Entry,
            root: NestedPagingConfig,
            result: AxVmResult,
        }
        unsafe fn retire(argument: *mut ()) {
            // SAFETY: run_on_cpu_sync retains the stack-owned rendezvous until
            // this callback returns. It invokes each callback synchronously and
            // sequentially, so the result slot is exclusively writable here.
            let rendezvous = unsafe { &mut *argument.cast::<Rendezvous<'_>>() };
            let irq = ax_std::os::arceos::guard::IrqSaveGuard::new();
            rendezvous.result =
                CurrentArch::invalidate_translations(rendezvous.entry, rendezvous.root);
            drop(irq);
        }
        let mask = crate::percpu::enabled_cpu_mask();
        for cpu in 0..usize::BITS as usize {
            if mask & (1usize << cpu) == 0 {
                continue;
            }
            let mut rendezvous = Rendezvous {
                entry: &run.architecture,
                root: old_root,
                result: Ok(()),
            };
            crate::host::task::run_on_cpu_sync(
                cpu,
                retire,
                (&mut rendezvous as *mut Rendezvous<'_>).cast(),
            )
            .map_err(|error| AxVmError::host("retire guest translations on CPU", error))?;
            rendezvous.result?;
        }
        Ok(())
    }

    pub(super) fn retire_failed_memory_update(&mut self) -> AxVmResult {
        let root = self
            .run
            .as_ref()
            .and_then(|run| run.pending_memory.as_ref())
            .map(|pending| pending.root);
        if let Some(root) = root {
            self.invalidate_root(root)?;
            // Every vCPU has exited; no backend can still consume this root.
            let pending = self
                .run
                .as_mut()
                .expect("retiring pending memory")
                .pending_memory
                .take();
            drop(pending);
        }
        Ok(())
    }
}

fn ram_translation(grant: &OwnedRamGrant) -> LinearMapping {
    LinearMapping {
        guest: grant.range().start,
        host: grant.host(),
        size: grant.range().length,
        flags: grant.flags(),
    }
}

fn overlaps(start: usize, length: usize, range: GuestRange) -> bool {
    start < range.start.as_usize() + range.length && range.start.as_usize() < start + length
}
