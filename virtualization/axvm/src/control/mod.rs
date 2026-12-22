//! One task owns lifecycle transitions, backend transfers and resource retirement.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    AxVmError, AxVmResult, OperationId, RunId, VmStatus,
    arch::current::CurrentArch,
    architecture::ArchOps,
    boot::{BootImageProvider, PreparedGuestBoot},
    guest_memory::{CommittedMappings, DecodeMemory},
    identity::VcpuInstance,
    manager::{Command, ControlExit, ControlMessage, ControlShared, VmCreatePlan, VmHandle},
    operation::OperationCompletion,
    runtime::{
        hvc::{GuestReply, HyperCallAbi},
        vcpus::{CpuOnArgs, VcpuPort},
    },
    services::{DevicePorts, RunServices, RunSignalWorker, RunSignals},
    vm::AxVM,
};

mod confirmations;
mod memory;
use confirmations::ConfirmationReceipt;
mod events;
mod host_dma;
mod lifecycle;
mod observations;
mod participants;
mod requests;

struct Participant {
    instance: VcpuInstance,
    task: crate::ThreadHandle,
    port: Arc<VcpuPort>,
    startup: OperationId,
    started: bool,
    parked: ConfirmationReceipt,
    resumed: ConfirmationReceipt,
    root_installed: ConfirmationReceipt,
    returned: bool,
    retired: bool,
    cpu_off: bool,
}

struct StartupReply {
    operation: OperationId,
    completion: OperationCompletion<GuestReply>,
    abi: HyperCallAbi,
    args: CpuOnArgs,
}

/// No task-service mutex or mutable backend is reachable from this run's entry.
struct RunState {
    id: RunId,
    signals: Arc<RunSignals>,
    worker: Option<RunSignalWorker>,
    ports: Arc<DevicePorts>,
    services: Arc<RunServices>,
    architecture: Arc<<CurrentArch as ArchOps>::Entry>,
    admission: Arc<AtomicBool>,
    /// Sole source of committed RAM, BAR views and the published revision.
    committed: CommittedMappings,
    decode: Arc<DecodeMemory>,
    participants: BTreeMap<usize, Participant>,
    exclusive_cpus: Vec<Option<crate::host::task::ExclusiveCpuLease>>,
    cancelled_startups: Vec<(usize, Box<crate::runtime::vcpus::PreparedVcpuThread>)>,
    startup_replies: BTreeMap<usize, StartupReply>,
    activations: Vec<u64>,
    joined_activations: Vec<u64>,
    topology: Vec<(usize, u64)>,
    failure: Option<AxVmError>,
    retained_halt_started: bool,
    host_dma_suspended: bool,
    /// Managed owners whose terminal stop this run already confirmed.
    stopped_host_dma: Vec<Arc<dyn axdevice::DeviceLifecycle>>,
    pending_memory: Option<memory::PreparedMemoryUpdate>,
    memory_operation: Option<OperationId>,
    retired_entries: u64,
    retired_parks: u64,
}

#[derive(Clone, Copy)]
enum Confirmation {
    Started,
    Parked,
    Resumed,
    RootInstalled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfirmationProgress {
    Pending,
    Complete,
    Cancelled,
}

impl RunState {
    fn confirmation(
        &self,
        instance: VcpuInstance,
        operation: OperationId,
        confirmation: Confirmation,
    ) -> ConfirmationProgress {
        if instance.run != self.id {
            return ConfirmationProgress::Cancelled;
        }
        let allows_retirement = matches!(
            confirmation,
            Confirmation::Parked | Confirmation::RootInstalled
        );
        // An absent participant is quiet only after this exact activation was
        // joined. A late event from an older activation cannot satisfy a wait.
        if self.joined_activations.get(instance.vcpu_id) == Some(&instance.activation) {
            return if allows_retirement {
                ConfirmationProgress::Complete
            } else {
                ConfirmationProgress::Cancelled
            };
        }
        let Some(member) = self
            .participants
            .get(&instance.vcpu_id)
            .filter(|member| member.instance == instance)
        else {
            return ConfirmationProgress::Cancelled;
        };
        let confirmed = match confirmation {
            Confirmation::Started => member.started && member.startup == operation,
            Confirmation::Parked => member.parked.completed(instance, operation),
            Confirmation::Resumed => member.resumed.completed(instance, operation),
            Confirmation::RootInstalled => member.root_installed.completed(instance, operation),
        };
        if confirmed {
            ConfirmationProgress::Complete
        } else if member.returned && !allows_retirement {
            ConfirmationProgress::Cancelled
        } else {
            ConfirmationProgress::Pending
        }
    }
}

struct Owner {
    shared: Arc<ControlShared>,
    vm: AxVM,
    boot: PreparedGuestBoot,
    images: Arc<dyn BootImageProvider + Send + Sync>,
    vcpu_schedule_policy: crate::SchedulePolicy,
    state: VmStatus,
    run: Option<RunState>,
    run_generation: u64,
    last_run: Option<RunId>,
    current_operation: Option<OperationId>,
    last_failure: Option<AxVmError>,
    last_stop_reason: Option<crate::StopReason>,
    run_retirement: Option<crate::RunRetirement>,
    deferred: VecDeque<ControlMessage>,
    guest_stop: Option<RunId>,
    preparing_ports: Option<Arc<DevicePorts>>,
    cpu_freq_backend: Option<Arc<dyn crate::GuestCpuFreqBackend>>,
}

pub(crate) fn run(
    shared: Arc<ControlShared>,
    exit: Arc<ControlExit>,
    plan: VmCreatePlan,
    creation: OperationCompletion<VmHandle>,
) {
    creation.accept();
    let first_run = RunId::new(shared.key(), 1);
    let signals = match RunSignals::new(first_run, plan.config.phys_cpu_ls.cpu_num()) {
        Ok(signals) => signals,
        Err(error) => {
            creation.finish(Err(error.clone()));
            shared.close_for_destroy(&exit);
            exit.record_creation_failure(error);
            return;
        }
    };
    let ports = DevicePorts::new(
        signals.clone(),
        Arc::downgrade(&shared),
        plan.cpu_freq_backend.clone(),
    );
    let vm = match AxVM::new(shared.key(), plan.config, ports.access_ports()) {
        Ok(vm) => vm,
        Err(error) => {
            // The port bound this first run generation before AxVM accepted
            // the topology. Drop that binding on construction failure so a
            // never-published run cannot retain host CPU-frequency state.
            ports.close();
            creation.finish(Err(error.clone()));
            shared.close_for_destroy(&exit);
            exit.record_creation_failure(error);
            return;
        }
    };
    let mut owner = Owner {
        shared: shared.clone(),
        vm,
        boot: plan.boot,
        images: plan.images,
        vcpu_schedule_policy: plan.vcpu_schedule_policy,
        state: VmStatus::Ready,
        run: None,
        run_generation: 1,
        last_run: None,
        current_operation: Some(creation.id()),
        last_failure: None,
        last_stop_reason: None,
        run_retirement: None,
        deferred: VecDeque::new(),
        guest_stop: None,
        preparing_ports: Some(ports.clone()),
        cpu_freq_backend: plan.cpu_freq_backend,
    };
    match owner.prepare_run(first_run, signals, ports) {
        Ok(()) => {
            let result = exit.promote_native_power_lease().map(|()| {
                owner.current_operation = None;
                owner.publish();
            });
            match result {
                Ok(()) => creation.finish(Ok(shared.handle())),
                Err(error) => {
                    // Resources were installed but native authority failed to
                    // promote. Keep the failed instance and its resources for
                    // the normal destroy/exit cleanup path instead of
                    // releasing authority before resource cleanup completes.
                    owner.record_failure(error.clone());
                    owner.current_operation = None;
                    owner.publish();
                    creation.finish(Err(error));
                }
            }
        }
        Err(error) => {
            // The owner and provisional reservation remain attached to the
            // failed instance until its destroy/exit cleanup completes; a
            // provisional reservation is not yet a runtime generation lease.
            owner.record_failure(error.clone());
            owner.current_operation = None;
            owner.publish();
            creation.finish(Err(error));
        }
    }
    loop {
        if let Some(expected) = owner.guest_stop {
            if owner.run.as_ref().is_none_or(|run| run.id != expected) {
                owner.guest_stop = None;
            } else {
                match shared.new_operation::<()>() {
                    Ok((observer, completion)) => {
                        owner.guest_stop = None;
                        drop(observer);
                        completion.accept();
                        let result = owner.shutdown_run(completion.id()).map(|_| ());
                        owner.finish(result, completion);
                    }
                    Err(error) => {
                        // Identity exhaustion cannot justify entering the guest
                        // or retiring unacknowledged resources. Freeze execution
                        // and retain the request and all owned resources.
                        owner.record_failure(error);
                        owner.publish();
                    }
                }
            }
        }
        let message = owner.deferred.pop_front().or_else(|| shared.next_message());
        match message {
            Some(ControlMessage::Command(command)) => {
                if owner.command(command, &exit) {
                    break;
                }
            }
            Some(message) => owner.internal(message),
            None => break,
        }
    }
    // A successful destroy reaches this point only after every external user of
    // the VM's resources retired. The task extension publishes completion after
    // this owner and its original stack have been retired by the scheduler.
}

impl Owner {
    fn command(&mut self, command: Command, exit: &ControlExit) -> bool {
        // Reject management requests before changing a live DMA owner's state.
        // Nonreturning guest resets instead stop execution and retain backing.
        // A halted retained run may retry its unconfirmed managed owners while
        // unknown assignments keep blocking release and later generations.
        let (dma_operation, retries_retirement) = match &command {
            Command::Pause(..) => (Some("pause VM devices"), false),
            Command::Stop(..) => (Some("stop VM devices"), true),
            Command::Reset(..) => (Some("reset VM devices"), true),
            Command::Destroy(..) => (Some("destroy VM devices"), true),
            _ => (None, false),
        };
        if let Some(operation) = dma_operation
            && !(retries_retirement && self.halted_retained())
            && let Err(error) = self.require_known_host_dma(operation)
        {
            command.reject(error);
            return false;
        }
        let operation = command.id();
        self.current_operation = Some(operation);
        self.publish();
        let destroyed = match command {
            Command::Start(completion) => {
                if matches!(self.state, VmStatus::Ready | VmStatus::Stopped) {
                    completion.accept();
                    let result = self.start(operation);
                    self.finish(result, completion);
                } else {
                    completion.reject(self.transition_error(VmStatus::Running, "start"));
                }
                false
            }
            Command::Pause(completion) => {
                if matches!(self.state, VmStatus::Running | VmStatus::Paused) {
                    completion.accept();
                    let result = self.pause(operation);
                    self.finish(result, completion);
                } else {
                    completion.reject(self.transition_error(VmStatus::Paused, "pause"));
                }
                false
            }
            Command::Resume(completion) => {
                if matches!(self.state, VmStatus::Paused | VmStatus::Running) {
                    completion.accept();
                    let result = self.resume(operation);
                    self.finish(result, completion);
                } else {
                    completion.reject(self.transition_error(VmStatus::Running, "resume"));
                }
                false
            }
            Command::Stop(reason, completion) => {
                if self.state != VmStatus::Stopped {
                    self.last_stop_reason = Some(reason);
                }
                completion.accept();
                let result = self.stop(operation);
                self.finish(result, completion);
                false
            }
            Command::Reset(completion) => {
                completion.accept();
                let result = self.stop(operation).and_then(|()| self.start(operation));
                self.finish(result, completion);
                false
            }
            Command::GuestReset { run, completion } => {
                if self.state != VmStatus::Running
                    || self.run.as_ref().is_none_or(|current| current.id != run)
                {
                    completion.finish(Err(AxVmError::OperationCancelled { operation }));
                } else {
                    // A reset guest must leave before stop can join it. Reply
                    // only after this FIFO command validates the original run.
                    self.last_stop_reason = Some(crate::StopReason::GuestReset);
                    completion.finish(Ok(GuestReply::Stopped));
                    let result =
                        self.shutdown_run(operation)
                            .and_then(|retirement| match retirement {
                                crate::RunRetirement::Released => self.start(operation).map(|_| ()),
                                crate::RunRetirement::Retained { .. } => Ok(()),
                            });
                    if let Err(error) = result {
                        self.last_failure = Some(error);
                    }
                }
                false
            }
            Command::UpdateOwnedRam { update, completion } => {
                let expected = update.expected();
                match self.run.as_ref() {
                    Some(run) if run.id == expected.run && run.committed.revision() == expected => {
                        completion.accept();
                        let result = self.update_owned_ram(operation, update);
                        self.finish(result, completion);
                    }
                    Some(run) => completion.reject(AxVmError::StaleRevision {
                        expected,
                        current: run.committed.revision(),
                    }),
                    None => completion.reject(AxVmError::StaleRun {
                        expected: expected.run,
                        current: self.last_run,
                    }),
                }
                false
            }
            Command::Destroy(completion) => {
                completion.accept();
                match self.stop(operation) {
                    Ok(()) => {
                        self.state = VmStatus::Destroyed;
                        self.current_operation = None;
                        self.publish();
                        exit.handoff(completion);
                        for message in self.deferred.drain(..) {
                            let closed = AxVmError::EntryClosed {
                                vm: self.shared.key(),
                            };
                            match message {
                                ControlMessage::Command(Command::Destroy(completion)) => {
                                    exit.handoff(completion)
                                }
                                ControlMessage::Command(command) => command.reject(closed),
                                ControlMessage::Guest { completion, .. } => {
                                    completion.reject(closed)
                                }
                                _ => unreachable!(
                                    "only commands and configuration writes are deferred"
                                ),
                            }
                        }
                        self.shared.close_for_destroy(exit);
                        true
                    }
                    Err(error) => {
                        self.finish(Err(error), completion);
                        false
                    }
                }
            }
        };
        if !destroyed {
            self.current_operation = None;
            self.publish();
        }
        destroyed
    }

    fn finish<T>(&mut self, result: AxVmResult<T>, completion: OperationCompletion<T>) {
        if let Err(error) = &result {
            self.last_failure = Some(error.clone());
        }
        self.current_operation = None;
        self.publish();
        completion.finish(result);
    }

    fn transition_error(&self, to: VmStatus, operation: &'static str) -> AxVmError {
        AxVmError::invalid_transition(self.state, to, operation)
    }

    fn record_failure(&mut self, error: AxVmError) {
        self.state = VmStatus::Failed;
        self.last_failure = Some(error.clone());
        if let Some(run) = &mut self.run {
            // Confirmation waits observe this failure as well as snapshots.
            // A failed reaper may have no remaining task to emit another event.
            // Retiring keeps a still-running vCPU's device reads served; the
            // binding is released once the run is closed.
            run.ports.retire_cpu_freq_hints();
            run.failure.get_or_insert(error);
            run.admission.store(false, Ordering::Release);
            run.signals.close_interrupts();
            for member in run.participants.values().filter(|member| !member.returned) {
                member.port.signals.close_entry();
                if let Err(error) = run.signals.kick(member.instance.vcpu_id) {
                    error!(
                        "cannot kick failed VM participant {:?}: {error}",
                        member.instance
                    );
                }
            }
        } else if let Some(ports) = &self.preparing_ports {
            // Preparation may have bound a run generation before publishing a
            // RunState. No vCPU of a never-published run can reach the device,
            // so that capability is retired and released outright.
            ports.retire_cpu_freq_hints();
            ports.release_cpu_freq_binding();
        }
        self.shared.publish_run_services(None);
    }
}
