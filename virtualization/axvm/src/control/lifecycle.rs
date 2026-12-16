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
    AxVmError, AxVmResult, OperationId, RunId, VmStatus,
    arch::current::{self, CurrentArch},
    architecture::ArchOps,
    guest_memory::{CommittedRam, DecodeMemory, GuestMemoryPort, MemoryRevision},
    identity::next_generation,
    runtime::vcpus::{VcpuCommand, VcpuEvent},
    services::{DevicePorts, RunServices, RunSignalWorker, RunSignals},
};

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
        let memory = self.vm.prepare_memory_layout()?;
        let revision = MemoryRevision {
            run: id,
            sequence: 1,
        };
        // Only fully owned RAM can be replayed. Static device windows and
        // active shared BAR plans are retained separately by this run.
        let committed = CommittedRam::from_leases(revision, &self.vm.resources.boot_leases)?;
        self.boot
            .clone()
            .load_images(memory.main_memory().clone(), &mut self.vm, &*self.images)?;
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
        self.run = Some(RunState {
            id,
            signals,
            worker: None,
            ports,
            services,
            architecture,
            admission: Arc::new(AtomicBool::new(false)),
            physical_dma_possible: false,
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
            pending_memory: None,
            memory_operation: None,
            retired_entries: 0,
            retired_parks: 0,
        });
        self.preparing_ports = None;
        Ok(())
    }

    pub(super) fn start(&mut self, operation: OperationId) -> AxVmResult<RunId> {
        if self.run.is_none() {
            let generation = next_generation(&mut self.run_generation, "VM run")?;
            let id = RunId::new(self.shared.key(), generation);
            let signals = RunSignals::new(id, self.vm.config().phys_cpu_ls.cpu_num())?;
            let ports = DevicePorts::new(
                signals.clone(),
                Arc::downgrade(&self.shared),
                self.cpu_freq_backend.clone(),
            );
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
                return match self.stop(operation) {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(AxVmError::lifecycle_rollback(
                        "start VM signal worker",
                        error,
                        cleanup,
                    )),
                };
            }
        }
        if let Err(error) = CurrentArch::enter_runtime(&mut self.vm, &run.signals) {
            return match self.stop(operation) {
                Ok(()) => Err(error),
                Err(cleanup) => {
                    let failure =
                        AxVmError::lifecycle_rollback("start IRQ runtime", error, cleanup);
                    self.record_failure(failure.clone());
                    Err(failure)
                }
            };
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
            self.resume_participants(operation)?;
            let run = self.run.as_mut().expect("started run");
            run.signals
                .set_poll_owner(instances.first().map(|instance| instance.vcpu_id))?;
            // A mapped physical device may start bus mastering from the
            // first guest instruction, even if a later wakeup fails.
            run.physical_dma_possible = self
                .vm
                .resources
                .planned_devices()
                .graph()
                .host_mappings()
                .next()
                .is_some();
            run.admission.store(true, Ordering::Release);
            for member in run.participants.values() {
                run.signals
                    .kick(member.instance.vcpu_id)
                    .map_err(|error| AxVmError::interrupt("wake started vCPU", error))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let cleanup = self.stop(operation);
            if let Err(cleanup) = cleanup {
                self.record_failure(cleanup);
            }
            return Err(error);
        }
        self.state = VmStatus::Running;
        self.publish();
        Ok(id)
    }

    pub(super) fn pause(&mut self, operation: OperationId) -> AxVmResult {
        if self.state == VmStatus::Paused {
            return Ok(());
        }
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
                    .map_err(|error| AxVmError::device("undo device resume", error))
            });
            if let Err(error) = rollback {
                self.record_failure(error);
            }
            return Err(error);
        }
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

    pub(super) fn stop(&mut self, operation: OperationId) -> AxVmResult {
        let result = self.stop_run(operation);
        if let Err(error) = &result {
            self.record_failure(error.clone());
        }
        result
    }

    pub(super) fn require_dma_quiescence(&self, operation: &'static str) -> AxVmResult {
        if self
            .run
            .as_ref()
            .is_some_and(|run| run.physical_dma_possible)
        {
            return Err(AxVmError::unsupported(
                operation,
                "passthrough DMA quiescence is unconfirmed",
            ));
        }
        Ok(())
    }

    fn stop_run(&mut self, operation: OperationId) -> AxVmResult {
        // Internal stops (faults and start rollback) also retain the entire
        // run on failure, but must freeze admission via record_failure.
        self.require_dma_quiescence("retire VM run")?;
        self.last_stop_reason
            .get_or_insert(crate::StopReason::Clean);
        self.shared.publish_run_services(None);
        if self.run.is_none() {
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
            self.vm.resources.stage2_remap.retire_stopped_bars()?;
            self.state = VmStatus::Stopped;
            return Ok(());
        }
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
        self.retire_failed_memory_update()?;
        self.invalidate_root(self.vm.resources.nested_paging)?;
        self.vm.resources.stage2_remap.retire_stopped_bars()?;
        self.run
            .as_ref()
            .expect("retire stopped memory")
            .services
            .memory()
            .retire()?;
        // Dynamic grants belong to this run. Clear their translations
        // while the run still retains every backing, before dropping it.
        self.vm.resources.stage2_remap.clear_stopped()?;
        let resources = &self.vm.resources;
        if resources.boot_leases.iter().any(|lease| lease.exclusive()) {
            for lease in &resources.boot_leases {
                // SAFETY: no physical device was exposed to the guest. All
                // vCPUs and software devices retired, the old root was
                // invalidated on every execution CPU and is now empty.
                // The host owner drains coherent lines before reopening WB.
                unsafe { lease.restore_host_access()? };
            }
        }
        self.shared.publish_run_services(None);
        // Device routes, decode views and workers are now quiet. New starts
        // prepare fresh controllers and fresh ports for another RunId.
        let run = self.run.as_mut().expect("close stopped run");
        run.ports.close();
        for lease in &mut run.exclusive_cpus {
            if let Some(owned) = lease {
                owned
                    .release()
                    .map_err(|error| AxVmError::host("release retired vCPU CPU", error))?;
                *lease = None;
            }
        }
        self.run = None;
        self.state = VmStatus::Stopped;
        Ok(())
    }
}
