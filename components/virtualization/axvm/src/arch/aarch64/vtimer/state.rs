//! Connects vCPU-owned architectural timer state to VGIC PPIs and host wakeups.

use std::{
    boxed::Box,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use aarch64_cpu_ext::registers::{CNTPCT_EL0, Readable};
use arm_vgic::{
    EntryInputs, GicV3Native, GicVcpuId, InterruptState, LocalCpuContext, PpiId,
    VcpuInterruptBinding, VgicError, VgicResult,
};
use ax_std::os::arceos::sync::RawSpinLock;
use axvm_types::{VmBackendError, VmBackendResult};

use super::super::{gic, policy::ArmRunExit, vgic_backend_result};
use crate::{
    arch::aarch64::{
        gic::AxvmVgicBackend,
        policy::{ArmTimerKind, ArmTimerSnapshot},
    },
    host::{HostCpu, HostHardTimerAction, HostTime, HostTimer, default_host},
};

type HardKernelTimerHandle = <crate::host::arceos::ArceOsHost as HostTimer>::HardTimerHandle;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

struct OwnedIrqActivation {
    token: usize,
    owner_cpu: usize,
}

#[derive(Clone, Copy)]
struct WaitTimerRegistration {
    handle: HardKernelTimerHandle,
    owner_cpu: usize,
    owner_thread: crate::host::task::ThreadId,
    epoch: u64,
    phase: WaitTimerPhase,
}

#[derive(Clone, Copy)]
enum WaitTimerPhase {
    RegisteredIdle,
    Armed,
}

struct LocalIrqActivation<'scope, 'cpu> {
    activation: OwnedIrqActivation,
    cpu: &'scope LocalCpuContext<'cpu>,
}

impl<'scope, 'cpu> LocalIrqActivation<'scope, 'cpu> {
    fn from_hardware(token: usize, cpu: &'scope LocalCpuContext<'cpu>) -> Self {
        Self {
            activation: OwnedIrqActivation {
                token,
                owner_cpu: cpu.cpu(),
            },
            cpu,
        }
    }

    fn intid(&self) -> u32 {
        gic::host_irq_intid(self.activation.token)
    }

    fn route(self) -> VmBackendResult {
        debug_assert_eq!(self.activation.owner_cpu, self.cpu.cpu());
        gic::route_acknowledged_host_irq(self.activation.token)
            .map_err(|_| VmBackendError::InvalidState)
    }
}

fn wait_timer_owner_matches(
    owner_cpu: usize,
    owner_thread: crate::host::task::ThreadId,
    current_cpu: usize,
    current_thread: crate::host::task::ThreadId,
) -> bool {
    owner_cpu == current_cpu && owner_thread == current_thread
}

pub(in crate::arch::aarch64) type Aarch64TimerWaitToken = crate::vm::VcpuTimerWaitToken;

struct Aarch64TimerWaitState {
    completion: crate::vm::VcpuTimerWaitGeneration,
    deadline_counter: AtomicU64,
    armed_timer_epoch: AtomicU64,
    next_timer_epoch: AtomicU64,
    active_timer_epoch: AtomicU64,
}

impl Aarch64TimerWaitState {
    const fn new() -> Self {
        Self {
            completion: crate::vm::VcpuTimerWaitGeneration::new(),
            deadline_counter: AtomicU64::new(0),
            armed_timer_epoch: AtomicU64::new(0),
            next_timer_epoch: AtomicU64::new(0),
            active_timer_epoch: AtomicU64::new(0),
        }
    }

    fn arm(&self, deadline_counter: u64, timer_epoch: u64) -> Aarch64TimerWaitToken {
        self.deadline_counter
            .store(deadline_counter, Ordering::Relaxed);
        self.armed_timer_epoch.store(timer_epoch, Ordering::Relaxed);
        self.completion.arm()
    }

    fn armed_deadline_for_epoch(&self, timer_epoch: u64) -> Option<(Aarch64TimerWaitToken, u64)> {
        loop {
            let token = self.completion.armed_token()?;
            let deadline_counter = self.deadline_counter.load(Ordering::Relaxed);
            let armed_timer_epoch = self.armed_timer_epoch.load(Ordering::Relaxed);
            if self.completion.armed_token() == Some(token) {
                return (armed_timer_epoch == timer_epoch).then_some((token, deadline_counter));
            }
        }
    }

    fn begin_timer_epoch(&self) -> u64 {
        let epoch = self
            .next_timer_epoch
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |epoch| {
                epoch.checked_add(1)
            })
            .unwrap_or_else(|_| panic!("AArch64 hard timer epoch exhausted"))
            .checked_add(1)
            .expect("AArch64 hard timer epoch must remain finite");
        self.active_timer_epoch.store(epoch, Ordering::Release);
        epoch
    }

    fn timer_epoch_is_active(&self, epoch: u64) -> bool {
        self.active_timer_epoch.load(Ordering::Acquire) == epoch
    }

    fn retire_timer_epoch(&self, epoch: u64) {
        let _ =
            self.active_timer_epoch
                .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    fn publish_completion_for_epoch(&self, timer_epoch: u64, token: Aarch64TimerWaitToken) -> bool {
        if self.armed_timer_epoch.load(Ordering::Acquire) != timer_epoch {
            return false;
        }
        // The completed generation is the Linux kvm_vcpu_check_block-style
        // condition. Publish it before the direct wake so a wake-before-park
        // interleaving cannot merely wake and then re-enter the wait loop.
        self.completion.complete(token)
    }

    fn cancel_arm(&self, token: Aarch64TimerWaitToken) {
        self.completion.cancel(token);
    }

    fn is_completed(&self, token: Aarch64TimerWaitToken) -> bool {
        self.completion.is_completed(token)
    }

    fn invalidate(&self) -> bool {
        self.completion.invalidate()
    }
}

/// Bridges one vCPU's canonical timer contexts into its private VGIC lines.
///
/// The binding owns only delivery plumbing. Compare values, controls, and
/// interrupt conditions remain in the VM timer policy; pending/active/EOI state remains
/// in the VGIC.
pub(in crate::arch::aarch64) struct VcpuTimerDelivery {
    vgic: GicV3Native,
    backend: Arc<AxvmVgicBackend>,
    vcpu: GicVcpuId,
    virtual_ppi: PpiId,
    physical_ppi: PpiId,
    host_virtual_timer_intid: u32,
    frequency: u64,
    registered: AtomicBool,
    wait_state: Arc<Aarch64TimerWaitState>,
    scheduled: RawSpinLock<Option<WaitTimerRegistration>>,
    host_activation: RawSpinLock<Option<OwnedIrqActivation>>,
}

impl VcpuTimerDelivery {
    pub(in crate::arch::aarch64) fn new(
        vgic: GicV3Native,
        backend: Arc<AxvmVgicBackend>,
        vcpu: GicVcpuId,
        virtual_ppi: PpiId,
        physical_ppi: PpiId,
        host_virtual_timer_intid: u32,
        frequency: u64,
    ) -> VgicResult<Arc<Self>> {
        let binding = Arc::new(Self {
            vgic,
            backend: backend.clone(),
            vcpu,
            virtual_ppi,
            physical_ppi,
            host_virtual_timer_intid,
            frequency,
            registered: AtomicBool::new(false),
            wait_state: Arc::new(Aarch64TimerWaitState::new()),
            scheduled: RawSpinLock::new(None),
            host_activation: RawSpinLock::new(None),
        });
        backend.register_timer_ppi(vcpu, virtual_ppi, Arc::downgrade(&binding))?;
        binding.registered.store(true, Ordering::Release);
        Ok(binding)
    }

    /// Completes a banked PPI activation before this vCPU migrates to another pCPU.
    pub(in crate::arch::aarch64) fn prepare_run(&self) -> VgicResult {
        let current_cpu = default_host().this_cpu_id();
        let migrated = self
            .host_activation
            .lock_irqsave()
            .as_ref()
            .is_some_and(|activation| activation.owner_cpu != current_cpu);
        if migrated {
            self.retire_host_activation()?;
        }
        Ok(())
    }

    /// A late migration must retry outside the CPU-bound execution scope.
    /// Retaining a same-CPU active PPI prevents an asserted guest timer from
    /// retriggering physical exits before the guest can retire its virtual IRQ.
    pub(in crate::arch::aarch64) fn entry_cpu_is_ready(&self) -> bool {
        let current_cpu = default_host().this_cpu_id();
        self.host_activation
            .lock_irqsave()
            .as_ref()
            .is_none_or(|activation| activation.owner_cpu == current_cpu)
    }

    /// Runs one guest entry, keeping IAR results owned until the harvested
    /// hardware state determines which activation can still be live.
    pub(in crate::arch::aarch64) fn run_guest(
        &self,
        interface: &VcpuInterruptBinding,
        cpu: &LocalCpuContext<'_>,
        snapshot: ArmTimerSnapshot,
        hardware_assisted: bool,
        run: impl FnOnce() -> (
            VmBackendResult<ArmRunExit>,
            VmBackendResult<ArmTimerSnapshot>,
        ),
    ) -> VmBackendResult<(ArmRunExit, bool)> {
        let levels = self.sample_levels(snapshot, physical_counter());
        let mut owned = if hardware_assisted {
            self.host_activation.lock_irqsave().take()
        } else {
            None
        };
        if owned
            .as_ref()
            .is_some_and(|activation| activation.owner_cpu != cpu.cpu())
        {
            self.restore_activation(owned);
            return Err(VmBackendError::InvalidState);
        }
        let local_ppi = owned.as_ref().and_then(|_| {
            let id = u8::try_from(self.host_virtual_timer_intid).ok()?;
            Some((self.virtual_ppi, PpiId::new(id).ok()?))
        });
        let mut local_irq = None;
        let mut host_irq = None;
        let mut mapped_live = None;
        let result = interface.with_loaded_interface(
            cpu,
            EntryInputs {
                ppi_levels: &levels,
                local_ppi,
            },
            |loaded| {
                let (exit, snapshot) = run();
                let exit = match exit {
                    Ok(ArmRunExit::HostInterrupt(Some(token))) => {
                        let irq = LocalIrqActivation::from_hardware(token, cpu);
                        if irq.intid() == self.host_virtual_timer_intid {
                            // A new acknowledgement proves the preceding
                            // activation finished. Old LR retirement must not
                            // be able to complete the new token.
                            let _retired = owned.take();
                            self.host_activation.lock_irqsave().take();
                            local_irq = Some(irq);
                        } else {
                            host_irq = Some(irq);
                        }
                        Ok(ArmRunExit::HostInterrupt(None))
                    }
                    exit => exit,
                };
                mapped_live = loaded
                    .mapped_list_register()
                    .map(|index| gic::local_ppi_is_live(index, cpu));
                if mapped_live.is_none() {
                    self.restore_activation(owned.take());
                }
                let samples = snapshot
                    .as_ref()
                    .ok()
                    .map(|&snapshot| self.sample_levels(snapshot, physical_counter()));
                ((exit, snapshot, samples), samples)
            },
        );
        // The mapping loan has ended. A still-live LR was converted back to
        // software delivery, so the borrowed physical activation needs DIR.
        let old_result = match mapped_live {
            Some(true) => owned.take().map_or(Ok(()), |activation| {
                self.complete_or_retain(cpu, activation)
            }),
            Some(false) => {
                let _retired = owned.take();
                Ok(())
            }
            None => {
                self.restore_activation(owned.take());
                Ok(())
            }
        };
        let host_result = host_irq.map_or(Ok(()), LocalIrqActivation::route);
        let mut reenter = false;
        let observation = result.as_ref().ok().and_then(|((_, _, samples), states)| {
            samples.as_ref().map(|samples| (samples[0].1, states[0]))
        });
        let local_result = if let Some(irq) = local_irq {
            let (asserted, still_active) =
                observation.map_or((false, false), |(asserted, state)| {
                    (
                        asserted,
                        matches!(
                            state,
                            InterruptState::Active | InterruptState::ActivePending
                        ),
                    )
                });
            if asserted || still_active {
                self.restore_activation(Some(irq.activation));
                reenter = asserted;
                Ok(())
            } else {
                self.complete_or_retain(cpu, irq.activation)
            }
        } else if observation.is_some_and(|(asserted, state)| {
            !asserted
                && !matches!(
                    state,
                    InterruptState::Active | InterruptState::ActivePending
                )
        }) {
            self.retire_local_host_activation().map_err(VgicError::from)
        } else {
            Ok(())
        };
        vgic_backend_result(old_result)?;
        vgic_backend_result(local_result)?;
        host_result?;
        let ((exit, snapshot, _), _) = vgic_backend_result(result)?;
        snapshot?;
        exit.map(|exit| (exit, reenter))
    }

    fn restore_activation(&self, activation: Option<OwnedIrqActivation>) {
        if let Some(activation) = activation {
            let mut slot = self.host_activation.lock_irqsave();
            assert!(slot.is_none(), "one banked timer activation per vCPU");
            *slot = Some(activation);
        }
    }

    fn complete_or_retain(
        &self,
        cpu: &LocalCpuContext<'_>,
        activation: OwnedIrqActivation,
    ) -> VgicResult {
        if activation.owner_cpu != cpu.cpu() {
            let owner = activation.owner_cpu;
            self.restore_activation(Some(activation));
            return Err(arm_vgic::GicV3BackendError::value(
                "complete timer activation",
                "activation belongs to another CPU",
                owner as u64,
            )
            .into());
        }
        if let Err(error) = gic::complete_local_irq(activation.token) {
            self.restore_activation(Some(activation));
            return Err(error.into());
        }
        Ok(())
    }

    /// Re-evaluates both timers and arms the earliest wakeup for guest WFI.
    pub(in crate::arch::aarch64) fn arm_wait(
        &self,
        snapshot: ArmTimerSnapshot,
    ) -> VgicResult<Option<Aarch64TimerWaitToken>> {
        self.wait_state.invalidate();
        let now_counter = physical_counter();
        // The caller checks for pending deliveries after arming and before
        // blocking. A masked timer line does not prevent the other timer from
        // scheduling its future wakeup.
        self.publish_levels(snapshot, now_counter)?;
        let Some(deadline_counter) = snapshot.earliest_deadline(now_counter) else {
            return Ok(None);
        };

        #[cfg(feature = "rt-trace")]
        super::super::rt_trace::record(
            super::super::rt_trace::Event::TimerArm,
            self.vcpu.raw() as u64,
            deadline_counter,
        );
        let deadline_ns = host_deadline_ns(deadline_counter, now_counter, self.frequency);
        let deadline = Duration::from_nanos(deadline_ns);
        let current_thread = crate::host::task::current_thread();
        let owner_thread = current_thread.id();
        {
            let _pin = ax_std::os::arceos::guard::PreemptGuard::new();
            let current_cpu = default_host().this_cpu_id();
            let existing = *self.scheduled.lock_irqsave();
            if let Some(existing) = existing
                && wait_timer_owner_matches(
                    existing.owner_cpu,
                    existing.owner_thread,
                    current_cpu,
                    owner_thread,
                )
            {
                let wait_token = self.wait_state.arm(deadline_counter, existing.epoch);
                default_host()
                    .arm_hard_timer(existing.handle, deadline)
                    .map_err(|error| {
                        self.wait_state.cancel_arm(wait_token);
                        arm_vgic::VgicError::HostService {
                            operation: "arm blocked-vCPU architectural timer",
                            detail: std::format!("stable hard timer arm failed: {error}"),
                        }
                    })?;
                *self.scheduled.lock_irqsave() = Some(WaitTimerRegistration {
                    phase: WaitTimerPhase::Armed,
                    ..existing
                });
                return Ok(Some(wait_token));
            }
        }

        self.cancel_wait_registration()?;
        let epoch = self.wait_state.begin_timer_epoch();
        let wait_token = self.wait_state.arm(deadline_counter, epoch);
        let frequency = self.frequency;
        let wait_state = Arc::clone(&self.wait_state);
        let wake = current_thread.wake_handle();
        let registration = unsafe {
            // SAFETY: the stable callback reads only the architectural counter
            // and atomically published arm state, then invokes the prebound
            // hard-IRQ-safe ThreadWakeHandle. It does not allocate, free,
            // sleep, log, or acquire AxVM/VGIC/runtime locks.
            default_host().register_hard_restartable_timer(
                deadline,
                Box::new(move |_| {
                    if !wait_state.timer_epoch_is_active(epoch) {
                        return HostHardTimerAction::Complete;
                    }
                    let Some((wait_token, deadline_counter)) =
                        wait_state.armed_deadline_for_epoch(epoch)
                    else {
                        return HostHardTimerAction::Disarm;
                    };
                    let now_counter = physical_counter();
                    if !counter_reached_deadline(now_counter, deadline_counter) {
                        let deadline_ns =
                            host_deadline_ns(deadline_counter, now_counter, frequency);
                        return HostHardTimerAction::Rearm(Duration::from_nanos(deadline_ns));
                    }
                    if wait_state.publish_completion_for_epoch(epoch, wait_token) {
                        #[cfg(feature = "rt-trace")]
                        super::super::rt_trace::record_span(
                            super::super::rt_trace::Event::TimerComplete,
                            epoch,
                            deadline_counter,
                            now_counter.wrapping_sub(deadline_counter),
                        );
                        let _result = wake.wake();
                    }
                    HostHardTimerAction::Disarm
                }),
            )
        };
        let handle = registration.map_err(|error| {
            self.wait_state.retire_timer_epoch(epoch);
            self.wait_state.cancel_arm(wait_token);
            arm_vgic::VgicError::HostService {
                operation: "register blocked-vCPU architectural timer",
                detail: std::format!("stable hard timer registration failed: {error}"),
            }
        })?;
        *self.scheduled.lock_irqsave() = Some(WaitTimerRegistration {
            handle,
            owner_cpu: handle.owner().as_usize(),
            owner_thread,
            epoch,
            phase: WaitTimerPhase::Armed,
        });
        Ok(Some(wait_token))
    }

    pub(in crate::arch::aarch64) fn timer_wait_completed(
        &self,
        token: Aarch64TimerWaitToken,
    ) -> bool {
        self.wait_state.is_completed(token)
    }

    /// Disarms an outstanding wait before entry or suspend. Keep the stable
    /// callback registered for reuse without disarming the owner timer queue
    /// again on every subsequent VM exit.
    pub(in crate::arch::aarch64) fn disarm_wait(&self) -> VgicResult {
        let scheduled = *self.scheduled.lock_irqsave();
        let Some(scheduled) =
            scheduled.filter(|timer| matches!(timer.phase, WaitTimerPhase::Armed))
        else {
            return Ok(());
        };
        self.wait_state.invalidate();
        default_host()
            .disarm_hard_timer(scheduled.handle)
            .map_err(|error| arm_vgic::VgicError::HostService {
                operation: "disarm blocked-vCPU architectural timer",
                detail: std::format!("{error}"),
            })?;
        *self.scheduled.lock_irqsave() = Some(WaitTimerRegistration {
            phase: WaitTimerPhase::RegisteredIdle,
            ..scheduled
        });
        Ok(())
    }

    /// Clears both private timer lines and invalidates all scheduled work.
    pub(in crate::arch::aarch64) fn reset(&self) -> VgicResult {
        self.disarm_wait()?;
        self.vgic.set_ppi_levels(
            self.vcpu,
            &[(self.virtual_ppi, false), (self.physical_ppi, false)],
        )?;
        self.retire_host_activation()
    }

    /// Stops producers and retires the stable timer registration.
    pub(in crate::arch::aarch64) fn stop(&self) -> VgicResult {
        self.reset()?;
        self.cancel_wait_registration()
    }

    fn cancel_wait_registration(&self) -> VgicResult {
        let previous = self.scheduled.lock_irqsave().take();
        if let Some(previous) = previous {
            self.wait_state.retire_timer_epoch(previous.epoch);
            if let Err(error) = default_host().cancel_timer(previous.handle.into()) {
                *self.scheduled.lock_irqsave() = Some(previous);
                return Err(VgicError::HostService {
                    operation: "cancel blocked-vCPU architectural timer",
                    detail: std::format!("{error}"),
                });
            }
        }
        Ok(())
    }

    fn sample_levels(
        &self,
        snapshot: ArmTimerSnapshot,
        physical_counter: u64,
    ) -> [(PpiId, bool); 2] {
        [
            (
                self.virtual_ppi,
                snapshot.irq_asserted(ArmTimerKind::Virtual, physical_counter),
            ),
            (
                self.physical_ppi,
                snapshot.irq_asserted(ArmTimerKind::Physical, physical_counter),
            ),
        ]
    }

    fn publish_levels(&self, snapshot: ArmTimerSnapshot, physical_counter: u64) -> VgicResult {
        self.vgic
            .set_ppi_levels(self.vcpu, &self.sample_levels(snapshot, physical_counter))
    }

    /// Native deactivation never waits for a different CPU. Task preparation
    /// retires migrated activations before the next hardware binding.
    pub(in crate::arch::aarch64) fn retire_local_host_activation(
        &self,
    ) -> Result<(), arm_vgic::GicV3BackendError> {
        let activation = {
            let mut active = self.host_activation.lock_irqsave();
            if let Some(activation) = active.as_ref()
                && activation.owner_cpu != default_host().this_cpu_id()
            {
                return Err(arm_vgic::GicV3BackendError::value(
                    "retire host virtual-timer PPI",
                    "activation belongs to another CPU",
                    activation.owner_cpu as u64,
                ));
            }
            active.take()
        };
        if let Some(activation) = activation
            && let Err(error) = gic::complete_local_irq(activation.token)
        {
            self.restore_activation(Some(activation));
            return Err(error);
        }
        Ok(())
    }

    pub(in crate::arch::aarch64) fn retire_host_activation(&self) -> VgicResult {
        let activation = self.host_activation.lock_irqsave().take();
        let Some(activation) = activation else {
            return Ok(());
        };
        if let Err(error) = self.complete_host_activation(&activation) {
            *self.host_activation.lock_irqsave() = Some(activation);
            return Err(error);
        }
        Ok(())
    }

    fn complete_host_activation(&self, activation: &OwnedIrqActivation) -> VgicResult {
        let current_cpu = default_host().this_cpu_id();
        if activation.owner_cpu == current_cpu {
            return gic::complete_local_irq(activation.token).map_err(Into::into);
        }

        struct Completion {
            token: usize,
            result: Result<(), arm_vgic::GicV3BackendError>,
        }

        unsafe fn complete_remote(argument: *mut ()) {
            // SAFETY: synchronous rendezvous retains the exclusive result
            // storage until this CPU finishes handling the banked IRQ.
            let completion = unsafe { &mut *argument.cast::<Completion>() };
            completion.result = gic::complete_local_irq(completion.token);
        }

        let mut completion = Completion {
            token: activation.token,
            result: Ok(()),
        };
        crate::host::task::run_on_cpu_sync(
            activation.owner_cpu,
            complete_remote,
            (&mut completion as *mut Completion).cast(),
        )
        .map_err(|error| arm_vgic::VgicError::HostService {
            operation: "deactivate host virtual-timer PPI",
            detail: std::format!(
                "cannot run completion on owner CPU {}: {error:?}",
                activation.owner_cpu
            ),
        })?;
        completion.result.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_timer_reuse_requires_the_same_cpu_and_thread_generation() {
        let owner = crate::host::task::ThreadId::from_parts(3, 7);

        assert!(wait_timer_owner_matches(2, owner, 2, owner));
        assert!(!wait_timer_owner_matches(
            2,
            owner,
            2,
            crate::host::task::ThreadId::from_parts(3, 8)
        ));
        assert!(!wait_timer_owner_matches(2, owner, 1, owner));
    }

    #[test]
    fn stale_timer_epoch_cannot_complete_rearmed_wait() {
        let state = Aarch64TimerWaitState::new();
        let old_epoch = state.begin_timer_epoch();
        let old_token = state.arm(10, old_epoch);

        // Model an old hard callback that crossed its first epoch check before
        // migration invalidated the registration and armed a new wait.
        assert!(state.timer_epoch_is_active(old_epoch));
        assert!(state.invalidate());
        let new_epoch = state.begin_timer_epoch();
        let new_token = state.arm(20, new_epoch);
        assert_ne!(old_token, new_token);
        assert_ne!(old_epoch, new_epoch);

        let (observed_token, _) = state.armed_deadline_for_epoch(new_epoch).unwrap();
        assert_eq!(observed_token, new_token);
        assert!(!state.publish_completion_for_epoch(old_epoch, observed_token));
        assert!(!state.is_completed(new_token));
    }
}

impl Drop for VcpuTimerDelivery {
    fn drop(&mut self) {
        if self.registered.swap(false, Ordering::AcqRel) {
            self.backend
                .unregister_timer_ppi(self.vcpu, self.virtual_ppi);
        }
        debug_assert!(
            self.scheduled.lock_irqsave().is_none(),
            "timer registration must be retired explicitly"
        );
        debug_assert!(
            self.host_activation.lock_irqsave().is_none(),
            "banked activation must be retired on its owner"
        );
    }
}

pub(in crate::arch::aarch64) fn physical_counter() -> u64 {
    CNTPCT_EL0.get()
}

fn host_deadline_ns(deadline_counter: u64, now_counter: u64, frequency: u64) -> u64 {
    let now_ns = default_host().monotonic_time().as_nanos();
    let remaining_ticks = deadline_counter.wrapping_sub(now_counter) as i64;
    if remaining_ticks <= 0 {
        return now_ns.min(u128::from(u64::MAX)) as u64;
    }
    let delta_ns = (remaining_ticks as u128)
        .saturating_mul(NANOS_PER_SECOND)
        .saturating_add(u128::from(frequency - 1))
        / u128::from(frequency);
    now_ns.saturating_add(delta_ns).min(u128::from(u64::MAX)) as u64
}

fn counter_reached_deadline(counter: u64, deadline: u64) -> bool {
    counter.wrapping_sub(deadline) as i64 >= 0
}
