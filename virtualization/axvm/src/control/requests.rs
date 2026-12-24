//! Guest requests execute on the lifecycle owner with exact activation identity.

use axaddrspace::NestedPageTableOps;
use axdevice::Stage2Remap;
use axhvc::HyperCallCode;

use super::{Owner, StartupReply};
use crate::{
    AxVmError, VmStatus, VmVcpuState,
    identity::VcpuInstance,
    operation::OperationCompletion,
    runtime::{
        hvc::{self, GuestReply, GuestRequest, HyperCallAbi},
        vcpus::{CpuOnArgs, VcpuOnError},
    },
};

pub(super) fn cpu_on_success(_abi: HyperCallAbi) -> GuestReply {
    GuestReply::RegisterReturn(0)
}

pub(super) fn cpu_on_failure(abi: HyperCallAbi) -> GuestReply {
    cpu_on_error(abi, VcpuOnError::StartFailed)
}

fn cpu_on_error(abi: HyperCallAbi, error: VcpuOnError) -> GuestReply {
    GuestReply::RegisterReturn(match abi {
        HyperCallAbi::AArch64 => hvc::psci_cpu_on_result(Err(error)),
        HyperCallAbi::Generic => match error {
            VcpuOnError::AlreadyOn => (-6isize) as usize,
            VcpuOnError::OnPending => (-6isize) as usize,
            VcpuOnError::StartFailed => (-1isize) as usize,
        },
    })
}

impl Owner {
    pub(super) fn guest_request(
        &mut self,
        instance: VcpuInstance,
        request: GuestRequest,
        completion: OperationCompletion<GuestReply>,
    ) {
        let valid = self.run.as_ref().is_some_and(|run| {
            run.id == instance.run
                && run
                    .participants
                    .get(&instance.vcpu_id)
                    .is_some_and(|member| member.instance == instance && !member.returned)
        });
        if !valid {
            completion.reject(AxVmError::StaleRun {
                expected: instance.run,
                current: self.last_run,
            });
            return;
        }
        completion.accept();
        let request = match request {
            GuestRequest::Hypercall {
                code: HyperCallCode::PSCICpuOn | HyperCallCode::PSCICpuOn64,
                args,
            } => {
                let run = self.run.as_ref().expect("validated PSCI run");
                let Some(target) =
                    hvc::psci_find_vcpu_by_mpidr(args[0], run.topology.iter().copied())
                else {
                    completion.finish(Ok(GuestReply::RegisterReturn(
                        hvc::PSCI_RET_INVALID_PARAMETERS,
                    )));
                    return;
                };
                GuestRequest::CpuOn {
                    target_vcpu_id: target,
                    entry_point: (args[1] as usize).into(),
                    context_id: args[2] as usize,
                    abi: HyperCallAbi::AArch64,
                }
            }
            request => request,
        };
        match request {
            GuestRequest::CpuOn {
                target_vcpu_id,
                entry_point,
                context_id,
                abi,
            } => {
                self.cpu_on(
                    target_vcpu_id,
                    CpuOnArgs {
                        entry: entry_point,
                        argument: context_id,
                    },
                    abi,
                    completion,
                );
            }
            GuestRequest::CpuOff { abi } => {
                let run = self.run.as_mut().expect("validated CPU_OFF run");
                let online = run
                    .participants
                    .values()
                    .filter(|member| !member.returned && !member.cpu_off)
                    .count();
                let reply = if self.state != VmStatus::Running
                    || (abi == HyperCallAbi::AArch64 && online <= 1)
                {
                    // A denied CPU_OFF keeps the guest running, so the caller
                    // observes the PSCI denial through its return register.
                    GuestReply::RegisterReturn(hvc::psci_cpu_off_result(false))
                } else {
                    run.participants
                        .get_mut(&instance.vcpu_id)
                        .expect("validated CPU_OFF owner")
                        .cpu_off = true;
                    GuestReply::CpuOff
                };
                completion.finish(Ok(reply));
            }
            GuestRequest::Reset => {
                // The caller remains unbound and exits after its reply. The
                // accepted reset is a normal owner command; no callback waits
                // synchronously for a command whose completion needs this task.
                if self.state != VmStatus::Running {
                    let operation = completion.id();
                    completion.finish(Err(AxVmError::OperationCancelled { operation }));
                } else {
                    let _result =
                        self.shared
                            .dispatch_command(crate::manager::Command::GuestReset {
                                run: instance.run,
                                completion,
                            });
                }
            }
            GuestRequest::NestedFault { addr, access_flags } => {
                if self
                    .run
                    .as_ref()
                    .is_some_and(|run| run.committed.permits_host_fault(addr, access_flags))
                {
                    // A pause, root replacement or stop may pump this request
                    // after checking DMA ownership. Retry the instruction on
                    // resume without granting a new mapping during teardown.
                    if self.state != VmStatus::Running
                        || self.run.as_ref().is_some_and(|run| {
                            run.memory_operation.is_some() || run.pending_memory.is_some()
                        })
                    {
                        completion.finish(Ok(GuestReply::RetryInstruction));
                        return;
                    }
                    let result = self.activate_host_windows(completion.id());
                    if let Err(error) = &result {
                        warn!(
                            "{instance:?} operation={:?} state={:?} activate host windows for \
                             GPA={addr:?} access={access_flags:?}: {error}",
                            completion.id(),
                            self.state,
                        );
                    }
                    completion.finish(result.map(|()| GuestReply::RetryInstruction));
                    return;
                }
                let mapping = NestedPageTableOps::query(
                    self.vm.resources.address_space.lock_irqsave().page_table(),
                    addr,
                );
                let reply = match mapping {
                    Ok((_, flags, _)) if flags.contains(access_flags) => {
                        Ok(GuestReply::RetryInstruction)
                    }
                    _ => {
                        if let Some(mapping) = self
                            .vm
                            .resources
                            .stage2_remap
                            .diagnose(addr.as_usize() as u64)
                        {
                            warn!("guest direct mapping fault: {mapping:?}");
                        }
                        Err(AxVmError::memory(
                            "unhandled guest translation fault",
                            format_args!("address={addr:?}, access={access_flags:?}"),
                        ))
                    }
                };
                completion.finish(reply);
            }
            GuestRequest::OwnedConfigWrite(pending) => {
                let bdf = pending.bdf();
                let result = self.publish_pci_write(completion.id(), pending);
                if let Err(error) = &result {
                    warn!(
                        "{instance:?} operation={:?} state={:?} publish PCI configuration \
                         function={bdf}: {error}",
                        completion.id(),
                        self.state,
                    );
                }
                completion.finish(result.map(|()| GuestReply::ConfigWriteCommitted));
            }
            GuestRequest::Hypercall {
                code: HyperCallCode::PSCIAffinityInfo | HyperCallCode::PSCIAffinityInfo64,
                args,
            } => {
                let run = self.run.as_ref().expect("validated affinity run");
                let result = hvc::psci_affinity_info_result_for_domain(
                    args[0],
                    args[1],
                    run.topology.iter().map(|(id, mpidr)| {
                        let state = if run.startup_replies.contains_key(id) {
                            VmVcpuState::Starting
                        } else if run
                            .participants
                            .get(id)
                            .is_some_and(|member| !member.returned && !member.cpu_off)
                        {
                            VmVcpuState::Ready
                        } else {
                            VmVcpuState::Free
                        };
                        (*mpidr, state)
                    }),
                );
                completion.finish(Ok(GuestReply::RegisterReturn(result)));
            }
            GuestRequest::Hypercall { code, .. } => {
                completion.finish(Err(AxVmError::unsupported(
                    "guest hypercall",
                    format_args!("code={:#x}", code as u32),
                )));
            }
        }
    }

    fn cpu_on(
        &mut self,
        target: usize,
        args: CpuOnArgs,
        abi: HyperCallAbi,
        completion: OperationCompletion<GuestReply>,
    ) {
        if self.state != VmStatus::Running {
            let status = if abi == HyperCallAbi::AArch64 {
                hvc::PSCI_RET_DENIED
            } else {
                (-1isize) as usize
            };
            completion.finish(Ok(GuestReply::RegisterReturn(status)));
            return;
        }
        let run = self.run.as_mut().expect("CPU_ON run");
        if target >= run.activations.len() {
            let status = if abi == HyperCallAbi::AArch64 {
                hvc::PSCI_RET_INVALID_PARAMETERS
            } else {
                (-3isize) as usize
            };
            completion.finish(Ok(GuestReply::RegisterReturn(status)));
            return;
        }
        if run.startup_replies.contains_key(&target) {
            completion.finish(Ok(cpu_on_error(abi, VcpuOnError::OnPending)));
            return;
        }
        if run
            .participants
            .get(&target)
            .is_some_and(|member| !member.cpu_off && !member.returned)
        {
            completion.finish(Ok(cpu_on_error(abi, VcpuOnError::AlreadyOn)));
            return;
        }
        let operation = completion.id();
        run.startup_replies.insert(
            target,
            StartupReply {
                operation,
                completion,
                abi,
                args,
            },
        );
        // A CPU_OFF activation must return its backend, retire its original
        // stack and join before a new task can consume that backend.
        self.start_retired_reservations();
    }

    pub(super) fn start_retired_reservations(&mut self) {
        if self.state != VmStatus::Running {
            return;
        }
        let Some(run) = &self.run else {
            return;
        };
        let candidates = run
            .startup_replies
            .iter()
            .filter(|(id, _)| !run.participants.contains_key(id))
            .map(|(id, reply)| {
                (
                    *id,
                    reply.operation,
                    CpuOnArgs {
                        entry: reply.args.entry,
                        argument: reply.args.argument,
                    },
                )
            })
            .collect::<Vec<_>>();
        for (id, operation, args) in candidates {
            if let Err(error) = self.spawn_vcpu(id, operation, Some(args)) {
                warn!("CPU_ON startup failed: {error}");
                if let Some(reply) = self
                    .run
                    .as_mut()
                    .expect("CPU_ON run retained")
                    .startup_replies
                    .remove(&id)
                {
                    reply.completion.finish(Ok(cpu_on_failure(reply.abi)));
                }
                // A TASK_NEW cancellation emits no vCPU event. Drive its
                // retained transfer now; on failure freeze admission and let
                // the owner perform the normal stop/retirement transaction.
                if let Err(cleanup) = self.reap_participants() {
                    self.record_failure(cleanup);
                    self.guest_stop = self.run.as_ref().map(|run| run.id);
                    break;
                }
            }
        }
    }
}
