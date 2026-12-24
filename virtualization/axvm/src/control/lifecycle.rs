//! Lifecycle responsibilities of the unique lifecycle owner.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{Confirmation, Owner, RunState};
use crate::{
    AxVmError, AxVmResult, OperationId, RunId, RunRetirement, VmStatus,
    arch::current::{self, CurrentArch},
    architecture::ArchOps,
    guest_memory::{CommittedMappings, DecodeMemory, GuestMemoryPort, MemoryRevision},
    identity::next_generation,
    runtime::vcpus::{VcpuCommand, VcpuEvent},
    services::{DevicePorts, RunServices, RunSignalWorker, RunSignals},
};

#[cfg(all(feature = "fault-injection", target_arch = "aarch64"))]
mod tests;

impl Owner {
    pub(super) fn prepare_run(
        &mut self,
        id: RunId,
        signals: Arc<RunSignals>,
        ports: Arc<DevicePorts>,
    ) -> AxVmResult {
        self.preparing_ports = Some(ports.clone());
        // Hard-IRQ/controller producers publish only into this run's fixed
        // ingress; the signal worker forwards the events to this owner task.
        signals.bind_control(Arc::downgrade(&self.shared));
        self.vm.replace_access_ports(ports.access_ports());
        self.vm.clear_boot_payload();
        let memory = self
            .vm
            .prepare_memory_layout(&self.boot.config().kernel, self.boot.initial_ramdisk_len())?;
        let revision = MemoryRevision {
            run: id,
            sequence: 1,
        };
        let committed = CommittedMappings::from_leases(revision, &self.vm.resources.boot_leases)?;
        self.boot
            .clone()
            .load_images(&memory, &mut self.vm, &*self.images)?;
        self.vm.prepare()?;
        // Image and device preparation may cache data beyond the loaded images,
        // including BSS and early stacks. Retire those aliases before the next
        // guest writes with caches off. The old run and all RAM access ports
        // are retired; reserved/shared RAM is outside this ownership boundary.
        for lease in &self.vm.resources.boot_leases {
            // Exclusive pages are cleaned by the direct-map transaction.
            if !lease.exclusive() {
                let region = lease.region();
                current::make_guest_memory_visible(region.hva, region.size());
            }
        }
        let devices = self.vm.get_devices()?;
        let resources = &mut self.vm.resources;
        let layout = resources.address_layout.as_ref().ok_or_else(|| {
            AxVmError::invalid_state("prepare stage-2 mappings", "address layout is missing")
        })?;
        let platform_mapping = resources.platform_mapping.take();
        let committed = committed.with_device_windows(
            devices.direct_mappings(),
            layout.mappings(),
            Some(resources.planned_devices().graph()),
            !resources.defer_host_windows,
            platform_mapping,
        );
        if committed.has_exclusive_ram()
            && (devices.requires_guest_ram()
                || self
                    .vm
                    .config()
                    .gic_profile()
                    .is_some_and(|gic| !gic.its.is_empty()))
        {
            return Err(AxVmError::unsupported(
                "prepare exclusive guest RAM",
                "software DMA or a virtual ITS requires access to arbitrary guest RAM",
            ));
        }
        self.vm
            .resources
            .stage2_remap
            .install_boot_mappings(&committed)?;
        #[cfg(all(feature = "fault-injection", target_arch = "aarch64"))]
        tests::after_boot_mappings(self)?;
        let weak = Arc::downgrade(&self.shared);
        let memory = GuestMemoryPort::new(&committed, move || {
            if let Some(shared) = weak.upgrade() {
                shared.post_event(VcpuEvent::MemoryIdle { run: id });
            }
        });
        crate::arch::current::prepare_task_services(&self.vm.resources, memory.clone())?;
        let architecture = Arc::new(CurrentArch::prepare_entry(
            &self.vm.resources,
            signals.clone(),
        )?);
        let topology = self.vm.get_vcpu_guest_mpidrs();
        let count = self.vm.config().phys_cpu_ls.cpu_num();
        let services = Arc::new(RunServices::new(id, devices, memory, signals.clone()));
        let decode = Arc::new(DecodeMemory::new(committed.host_leases()));
        // SAFETY: the sole lifecycle owner finished all image copies. The new
        // root is inactive, no vCPU has started, and every host port excludes
        // exclusive allocations. Each boot request has a distinct owner.
        unsafe { committed.withdraw_boot_ram()? };
        self.vm.resources.stage2_remap.publish_committed(&committed);
        self.run = Some(RunState {
            id,
            signals,
            worker: None,
            ports,
            services,
            architecture,
            admission: Arc::new(AtomicBool::new(false)),
            committed,
            decode,
            participants: BTreeMap::new(),
            exclusive_cpus: (0..count).map(|_| None).collect(),
            cancelled_startups: Vec::new(),
            startup_replies: BTreeMap::new(),
            activations: vec![0; count],
            joined_activations: vec![0; count],
            topology,
            failure: None,
            retained_halt_started: false,
            host_dma_suspended: false,
            stopped_host_dma: Vec::new(),
            pending_memory: None,
            memory_operation: None,
            retired_entries: 0,
            retired_parks: 0,
        });
        self.preparing_ports = None;
        Ok(())
    }

    pub(super) fn start(&mut self, operation: OperationId) -> AxVmResult<RunId> {
        // A guest shutdown may retain a stopped run whose physical devices
        // still own its backing. It must not start another activation.
        if let Some(RunRetirement::Retained { blocker }) = self.run_retirement {
            return Err(blocker.into_error("start VM with retained host assignment"));
        }
        if self.run.is_none() {
            let generation = next_generation(&mut self.run_generation, "VM run")?;
            let id = RunId::new(self.shared.key(), generation);
            let signals = RunSignals::new(id, self.vm.config().phys_cpu_ls.cpu_num())?;
            let ports = DevicePorts::new(
                signals.clone(),
                Arc::downgrade(&self.shared),
                self.cpu_freq_backend.clone(),
            );
            // Publish a non-stopped snapshot before provisioning replacement
            // backends; lifecycle observers must not close their new generation
            // using the previous run's Stopped state.
            self.run_retirement = None;
            self.state = VmStatus::Ready;
            self.publish();
            if let Err(error) = self.prepare_run(id, signals, ports) {
                self.record_failure(error.clone());
                return Err(error);
            }
        }
        let run = self.run.as_mut().expect("prepared run");
        let id = run.id;
        let exclusive: Vec<_> = self
            .vm
            .resources
            .vcpu_placements
            .iter()
            .filter_map(|p| p.placement.exclusive_cpu().map(|cpu| (p.id, cpu)))
            .collect();
        let cpus: Vec<_> = exclusive.iter().map(|&(_, cpu)| cpu).collect();
        let leases = crate::host::task::reserve_exclusive_cpus(&cpus)?;
        for ((id, _), lease) in exclusive.into_iter().zip(leases) {
            assert!(run.exclusive_cpus[id].replace(lease).is_none());
        }
        match RunSignalWorker::start(run.signals.clone()) {
            Ok(worker) => run.worker = Some(worker),
            Err(error) => {
                return Err(self.rollback_start(operation, "start VM signal worker", error));
            }
        }
        if let Err(error) = CurrentArch::enter_runtime(&mut self.vm, &run.signals) {
            return Err(self.rollback_start(operation, "start IRQ runtime", error));
        }
        self.last_run = Some(id);
        self.last_stop_reason = None;
        self.shared.publish_run_services(Some(run.services.clone()));
        let count = self.vm.config().phys_cpu_ls.cpu_num();
        let mut instances = Vec::new();
        let result = (|| {
            for cpu in current::boot_vcpu_ids(count) {
                instances.push(self.spawn_vcpu(cpu, operation, None)?);
            }
            self.wait_confirm(operation, &instances, Confirmation::Started)?;
            #[cfg(all(feature = "fault-injection", target_arch = "aarch64"))]
            tests::after_start(self)?;
            self.resume_participants(operation)?;
            let run = self.run.as_mut().expect("started run");
            run.signals
                .set_poll_owner(instances.first().map(|instance| instance.vcpu_id))?;
            run.admission.store(true, Ordering::Release);
            for member in run.participants.values() {
                run.signals
                    .kick(member.instance.vcpu_id)
                    .map_err(|error| AxVmError::interrupt("wake started vCPU", error))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            return Err(self.rollback_start(operation, "start vCPUs", error));
        }
        self.state = VmStatus::Running;
        self.publish();
        Ok(id)
    }

    fn rollback_start(
        &mut self,
        operation: OperationId,
        context: &'static str,
        error: AxVmError,
    ) -> AxVmError {
        // A failed startup still owns its tasks and interrupt producers. The
        // DMA gate prevents reclamation, never execution rollback, including
        // a run already marked Failed by a startup event.
        match self.shutdown_run(operation) {
            Ok(RunRetirement::Released) => error,
            Ok(RunRetirement::Retained { .. }) => {
                self.record_failure(error.clone());
                error
            }
            Err(cleanup) => {
                let failure = AxVmError::lifecycle_rollback(context, error, cleanup);
                self.record_failure(failure.clone());
                failure
            }
        }
    }

    pub(super) fn pause(&mut self, operation: OperationId) -> AxVmResult {
        if self.state == VmStatus::Paused {
            return Ok(());
        }
        self.pause_run(operation)?;
        match self.exposed_host_dma().suspend() {
            Ok(()) => {
                self.run.as_mut().expect("paused run").host_dma_suspended = true;
                Ok(())
            }
            Err(failure) => {
                let (error, rollback) = *failure;
                match rollback {
                    Some(rollback) => {
                        let failure =
                            AxVmError::lifecycle_rollback("pause host assignment", error, rollback);
                        self.record_failure(failure.clone());
                        Err(failure)
                    }
                    None => {
                        if let Err(rollback) = self.resume(operation) {
                            let failure =
                                AxVmError::lifecycle_rollback("pause VM devices", error, rollback);
                            self.record_failure(failure.clone());
                            return Err(failure);
                        }
                        Err(error)
                    }
                }
            }
        }
    }

    // Quiesce CPU and modeled producers without claiming physical DMA is idle.
    // Callers must enforce DMA policy before revoking mappings or backing.
    pub(super) fn pause_run(&mut self, operation: OperationId) -> AxVmResult {
        self.state = VmStatus::Pausing;
        self.publish();
        let quiet = self.park_participants(operation).and_then(|()| {
            let run = self.run.as_ref().expect("paused run");
            run.ports.suspend()?;
            run.services
                .devices()
                .suspend_lifecycle_devices()
                .map_err(|error| AxVmError::device("suspend VM devices", error))
        });
        if let Err(error) = quiet {
            let rollback = (|| {
                let run = self.run.as_ref().expect("rollback pause");
                run.services
                    .devices()
                    .resume_lifecycle_devices()
                    .map_err(|error| AxVmError::device("undo device pause", error))?;
                run.ports.resume()?;
                self.resume_participants(operation)?;
                self.open_run()?;
                Ok(())
            })();
            match rollback {
                Ok(()) => {
                    self.state = VmStatus::Running;
                    self.start_retired_reservations();
                }
                Err(error) => self.record_failure(error),
            }
            return Err(error);
        }
        self.state = VmStatus::Paused;
        Ok(())
    }

    pub(super) fn resume(&mut self, operation: OperationId) -> AxVmResult {
        if self.state == VmStatus::Running {
            return Ok(());
        }
        let host_dma_suspended = self.run.as_ref().expect("resume run").host_dma_suspended;
        if host_dma_suspended && let Err(failure) = self.exposed_host_dma().resume() {
            let (error, rollback) = *failure;
            if let Some(rollback) = rollback {
                let failure =
                    AxVmError::lifecycle_rollback("resume host assignment", error, rollback);
                self.record_failure(failure.clone());
                return Err(failure);
            }
            return Err(error);
        }
        let result = (|| {
            let run = self.run.as_ref().expect("resume run");
            run.services
                .devices()
                .resume_lifecycle_devices()
                .map_err(|error| AxVmError::device("resume VM devices", error))?;
            run.ports.resume()?;
            self.resume_participants(operation)?;
            self.open_run()?;
            Ok(())
        })();
        if let Err(error) = result {
            let rollback = self.park_participants(operation).and_then(|()| {
                let run = self.run.as_ref().expect("undo resume");
                run.ports.suspend()?;
                run.services
                    .devices()
                    .suspend_lifecycle_devices()
                    .map_err(|error| AxVmError::device("undo device resume", error))?;
                if host_dma_suspended {
                    self.exposed_host_dma().suspend().map_err(|failure| {
                        let (error, rollback) = *failure;
                        rollback.map_or_else(
                            || error.clone(),
                            |rollback| {
                                AxVmError::lifecycle_rollback(
                                    "undo host assignment resume",
                                    error.clone(),
                                    rollback,
                                )
                            },
                        )
                    })?;
                }
                Ok(())
            });
            if let Err(error) = rollback {
                self.record_failure(error);
            }
            return Err(error);
        }
        self.run.as_mut().expect("resumed run").host_dma_suspended = false;
        self.state = VmStatus::Running;
        // Retirements received while Pausing/Paused could not launch CPU_ON.
        // Re-drive their reservations here without requiring another event.
        self.start_retired_reservations();
        Ok(())
    }

    pub(super) fn open_run(&self) -> AxVmResult {
        let run = self.run.as_ref().expect("open prepared run");
        run.admission.store(true, Ordering::Release);
        for member in run.participants.values().filter(|member| !member.returned) {
            run.signals.kick(member.instance.vcpu_id)?;
        }
        Ok(())
    }

    /// Management has preflighted unknown owners; a failed stop is still not
    /// permission to destroy the VM or start a different generation.
    pub(super) fn stop(&mut self, operation: OperationId) -> AxVmResult {
        match self.shutdown_run(operation)? {
            RunRetirement::Released => Ok(()),
            RunRetirement::Retained { blocker } => Err(self
                .last_failure
                .clone()
                .unwrap_or_else(|| blocker.into_error("stop VM devices"))),
        }
    }

    /// Guest exits and startup rollback must stop execution even when direct
    /// access prevents releasing memory. Only a released run can be restarted.
    pub(super) fn shutdown_run(&mut self, operation: OperationId) -> AxVmResult<RunRetirement> {
        let result = self.retire_run(operation);
        match &result {
            Ok(retirement) => self.run_retirement = Some(*retirement),
            Err(error) => self.record_failure(error.clone()),
        }
        result
    }

    /// True after execution halted while physical hosts still own this run's
    /// backing, so management teardown may retry unconfirmed managed owners.
    pub(super) fn halted_retained(&self) -> bool {
        self.state == VmStatus::Stopped
            && matches!(self.run_retirement, Some(RunRetirement::Retained { .. }))
    }

    fn retire_run(&mut self, operation: OperationId) -> AxVmResult<RunRetirement> {
        let host_dma = self.exposed_host_dma();
        let mut blocker = host_dma.unknown_blocker();
        // A retained run already halted execution and closed its producers.
        // Management teardown retries only the missing DMA retirement proof.
        let execution_halted = self.halted_retained();
        if blocker.is_some() {
            #[cfg(all(feature = "fault-injection", target_arch = "aarch64"))]
            tests::before_retained_shutdown(self);
            // Only an earlier halt can leave architecture teardown incomplete.
            // Failure during another operation still needs its execution stopped.
            if self.state == VmStatus::Failed
                && self
                    .run
                    .as_ref()
                    .expect("physical DMA run")
                    .retained_halt_started
            {
                return Err(self.last_failure.clone().unwrap_or_else(|| {
                    AxVmError::invalid_state("shut down guest", "run has failed")
                }));
            }
            if !execution_halted {
                self.run
                    .as_mut()
                    .expect("physical DMA run")
                    .retained_halt_started = true;
            }
        } else {
            self.last_stop_reason
                .get_or_insert(crate::StopReason::Clean);
        }
        if self.run.is_none() {
            self.shared.publish_run_services(None);
            if let Some(ports) = &self.preparing_ports {
                ports.close();
                ports.suspend()?;
            }
            // Creation may have failed after preparing devices but before a run
            // was published. Teardown still owns and quiets those devices.
            if let Some(devices) = &self.vm.resources.devices {
                devices
                    .stop_lifecycle_devices()
                    .map_err(|error| AxVmError::device("stop prepared devices", error))?;
            }
            // An inactive boot root may already have been populated when
            // creation failed. Clear it while boot and host leases are held.
            self.vm.resources.stage2_remap.retire_stopped_root();
            self.restore_boot_host_access()?;
            self.state = VmStatus::Stopped;
            return Ok(RunRetirement::Released);
        }
        if !execution_halted {
            self.halt_run(operation)?;
        }
        let stopped = {
            let run = self.run.as_mut().expect("retire stopped run");
            host_dma.stop(&mut run.stopped_host_dma)
        };
        if let Err(failure) = stopped {
            let (window, error) = *failure;
            self.last_failure = Some(error);
            blocker.get_or_insert(window);
        }
        if blocker.is_none() {
            self.retire_failed_memory_update()?;
            self.invalidate_root(self.vm.resources.nested_paging)?;
        }
        let run = self.run.as_mut().expect("close stopped run");
        run.ports.close();
        // Execution and its producers are quiet even when DMA still owns VM backing.
        for lease in &mut run.exclusive_cpus {
            if let Some(owned) = lease {
                owned
                    .release()
                    .map_err(|error| AxVmError::host("release retired vCPU CPU", error))?;
                *lease = None;
            }
        }
        if let Some(blocker) = blocker {
            // Keep the run, page tables, DMA backing and IVC mappings. A later
            // stop, reset or destroy retries only the unconfirmed owners.
            self.state = VmStatus::Stopped;
            info!(
                "VM[{}] guest execution stopped; retaining physical device resources until every \
                 host assignment confirms DMA retirement",
                self.vm.id()
            );
            return Ok(RunRetirement::Retained { blocker });
        }

        self.run
            .as_ref()
            .expect("retire stopped memory")
            .services
            .memory()
            .retire()?;
        // Keep the committed RAM and BAR backing until the owner clears the
        // final root and retires its diagnostic view.
        self.vm.resources.stage2_remap.retire_stopped_root();
        self.run = None;
        // Boot leases belong to the VM. If restoring a host alias fails, the
        // inactive cleanup path can retry without publishing a retired run.
        self.restore_boot_host_access()?;
        self.state = VmStatus::Stopped;
        Ok(RunRetirement::Released)
    }

    fn restore_boot_host_access(&self) -> AxVmResult {
        for lease in &self.vm.resources.boot_leases {
            // SAFETY: no guest ever entered this root, or every vCPU, device
            // and cached translation retired before the owner cleared it.
            unsafe { lease.restore_host_access()? };
        }
        Ok(())
    }

    /// Closes execution and joins its owners without releasing guest memory.
    fn halt_run(&mut self, operation: OperationId) -> AxVmResult {
        self.shared.publish_run_services(None);
        // Retire the exact run generation before teardown. If a later teardown
        // step fails, this retired run must still be unable to influence host
        // CPU-frequency policy. The binding is released from `close()` once
        // every vCPU has stopped, so guest reads of the current performance
        // keep being served while the guest is still running.
        self.run
            .as_ref()
            .expect("stopping run")
            .ports
            .retire_cpu_freq_hints();
        self.state = VmStatus::Stopping;
        self.publish();
        let run = self.run.as_mut().expect("stopping run");
        run.admission.store(false, Ordering::Release);
        run.signals.close_interrupts();
        for (_, reply) in std::mem::take(&mut run.startup_replies) {
            reply
                .completion
                .finish(Err(AxVmError::OperationCancelled { operation }));
        }
        let mut failure = None;
        // Kick every participant before unregistering any external producer.
        for member in run.participants.values().filter(|member| !member.returned) {
            if let Err(error) = member.port.send(VcpuCommand::Stop { operation }) {
                failure.get_or_insert(error);
            }
        }
        if let Err(error) = run.ports.suspend() {
            failure.get_or_insert(error);
        }
        if let Err(error) = run.services.devices().stop_lifecycle_devices() {
            failure.get_or_insert_with(|| AxVmError::device("stop VM devices", error));
        }
        self.pump_until(|owner| {
            owner.run.as_ref().is_none_or(|run| {
                run.participants
                    .values()
                    .all(|member| member.returned && member.retired)
            })
        })?;
        self.reap_participants()?;
        let run = self.run.as_mut().expect("retained stopping run");
        while !run.signals.interrupts_quiet() {
            crate::host::task::yield_now();
        }
        // Architecture runtime teardown may release physical interrupt
        // bindings. Every vCPU must have returned and retired its backend
        // before this call; AArch64 rejects SPI teardown while a CPU
        // interface is still loaded.
        if let Err(error) = CurrentArch::exit_runtime(&mut self.vm, &run.signals) {
            failure.get_or_insert(error);
        }
        run.services.memory().close();
        self.pump_until(|owner| {
            owner
                .run
                .as_ref()
                .is_none_or(|run| run.services.memory().quiescent())
        })?;
        if let Some(worker) = &mut self.run.as_mut().expect("stop worker").worker
            && let Err(error) = worker.stop()
        {
            failure.get_or_insert(error);
        }
        // Failed producer retirement is not permission to unmap or release its
        // backing, even if no access lease is currently observed. All ownership
        // stays attached to this closed run for the next cleanup attempt.
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }
}
