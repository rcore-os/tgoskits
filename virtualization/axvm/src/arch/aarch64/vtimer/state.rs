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
use arm_vgic::{GicV3Native, GicV3VcpuBinding, GicVcpuId, LoadedLocalPpi, PpiId, VgicResult};
use ax_std::os::arceos::sync::RawSpinLock;

use crate::{
    arch::aarch64::{
        gic::AxvmVgicBackend,
        policy::{ArmTimerKind, ArmTimerSnapshot},
    },
    host::{HostCpu, HostHardTimerAction, HostTime, HostTimer, default_host},
};

type HardKernelTimerHandle = <crate::host::arceos::ArceOsHost as HostTimer>::HardTimerHandle;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

#[derive(Clone, Copy)]
struct HostTimerActivation {
    token: usize,
    owner_cpu: usize,
}

#[derive(Clone, Copy)]
struct ScheduledWaitTimer {
    handle: HardKernelTimerHandle,
    owner_cpu: usize,
    owner_thread: crate::host::task::ThreadId,
    epoch: u64,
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
pub(in crate::arch::aarch64) struct Aarch64TimerBinding {
    vgic: GicV3Native,
    backend: Arc<AxvmVgicBackend>,
    vcpu: GicVcpuId,
    virtual_ppi: PpiId,
    physical_ppi: PpiId,
    host_virtual_timer_intid: u32,
    frequency: u64,
    registered: AtomicBool,
    wait_state: Arc<Aarch64TimerWaitState>,
    scheduled: RawSpinLock<Option<ScheduledWaitTimer>>,
    host_activation: RawSpinLock<Option<HostTimerActivation>>,
}

impl Aarch64TimerBinding {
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
            .is_none_or(|activation| activation.owner_cpu == current_cpu)
    }

    /// Moves the local timer acknowledgement into a single live VGIC image.
    ///
    /// The canonical retirement callback sees no physical token while GIC
    /// hardware owns it. If the guest cannot take the hardware-backed LR,
    /// return the activation to the software path before entering.
    pub(in crate::arch::aarch64) fn load_guest_interface<'binding>(
        &self,
        interface: &'binding GicV3VcpuBinding,
    ) -> VgicResult<Option<LoadedTimerPpi<'binding>>> {
        let Some(host_ppi) = u8::try_from(self.host_virtual_timer_intid)
            .ok()
            .and_then(|id| PpiId::new(id).ok())
        else {
            return interface.load().map(|()| None);
        };
        let activation = self.host_activation.lock_irqsave().take();
        let Some(activation) = activation else {
            return interface.load().map(|()| None);
        };
        if activation.owner_cpu != default_host().this_cpu_id() {
            *self.host_activation.lock_irqsave() = Some(activation);
            return interface.load().map(|()| None);
        }

        let mapping = interface.load_with_local_ppi(self.virtual_ppi, host_ppi);
        match mapping {
            Ok(Some(mapping)) => Ok(Some(LoadedTimerPpi {
                activation,
                mapping,
            })),
            other => {
                *self.host_activation.lock_irqsave() = Some(activation);
                other.map(|_| None)
            }
        }
    }

    /// Claims one acknowledged host CNTV PPI without deactivating it.
    pub(in crate::arch::aarch64) fn accept_host_irq(&self, token: usize) -> bool {
        if super::super::gic::host_irq_intid(token) != self.host_virtual_timer_intid {
            return false;
        }
        let activation = HostTimerActivation {
            token,
            owner_cpu: default_host().this_cpu_id(),
        };
        let mut active = self.host_activation.lock_irqsave();
        if active.is_some() {
            drop(active);
            super::super::gic::deactivate_host_irq(token);
        } else {
            *active = Some(activation);
        }
        true
    }

    /// Publishes the current timer output levels before VGIC state is saved.
    pub(in crate::arch::aarch64) fn synchronize(&self, snapshot: ArmTimerSnapshot) -> VgicResult {
        self.invalidate_wait();
        self.publish_levels(snapshot, physical_counter())
            .map(|_| ())
    }

    /// Recomputes timer outputs immediately before the VGIC is loaded.
    pub(in crate::arch::aarch64) fn publish_for_entry(
        &self,
        snapshot: ArmTimerSnapshot,
    ) -> VgicResult {
        self.publish_levels(snapshot, physical_counter())
            .map(|_| ())
    }

    /// Re-evaluates both timers and arms the earliest wakeup for guest WFI.
    pub(in crate::arch::aarch64) fn arm_wait(
        &self,
        snapshot: ArmTimerSnapshot,
    ) -> VgicResult<Option<Aarch64TimerWaitToken>> {
        self.invalidate_wait();
        let now_counter = physical_counter();
        if self.publish_levels(snapshot, now_counter)? {
            return Ok(None);
        }
        let Some(deadline_counter) = snapshot.earliest_deadline(now_counter) else {
            return Ok(None);
        };

        let deadline_ns = host_deadline_ns(deadline_counter, now_counter, self.frequency);
        let deadline = Duration::from_nanos(deadline_ns);
        let current_cpu = default_host().this_cpu_id();
        let current_thread = crate::host::task::current_thread();
        let owner_thread = current_thread.id();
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
            return Ok(Some(wait_token));
        }

        let previous = self.scheduled.lock_irqsave().take();
        if let Some(previous) = previous {
            self.wait_state.retire_timer_epoch(previous.epoch);
            cancel_wait_timer(previous.handle);
        }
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
        *self.scheduled.lock_irqsave() = Some(ScheduledWaitTimer {
            handle,
            owner_cpu: current_cpu,
            owner_thread,
            epoch,
        });
        Ok(Some(wait_token))
    }

    pub(in crate::arch::aarch64) fn timer_wait_completed(
        &self,
        token: Aarch64TimerWaitToken,
    ) -> bool {
        self.wait_state.is_completed(token)
    }

    /// Invalidates the logical wait without calling a task-side host service.
    pub(in crate::arch::aarch64) fn invalidate_wait(&self) {
        self.wait_state.invalidate();
    }

    /// Disarms host work only from task context, outside a hardware binding.
    pub(in crate::arch::aarch64) fn disarm_wait(&self) -> VgicResult {
        self.wait_state.invalidate();
        let scheduled = *self.scheduled.lock_irqsave();
        if let Some(scheduled) = scheduled
            && let Err(error) = default_host().disarm_hard_timer(scheduled.handle)
        {
            return Err(arm_vgic::VgicError::HostService {
                operation: "disarm blocked-vCPU architectural timer",
                detail: std::format!("{error}"),
            });
        }
        Ok(())
    }

    /// Clears both private timer lines and invalidates all scheduled work.
    pub(in crate::arch::aarch64) fn reset(&self) -> VgicResult {
        self.disarm_wait()?;
        self.vgic
            .set_ppi_level(self.vcpu, self.virtual_ppi, false)?;
        self.vgic
            .set_ppi_level(self.vcpu, self.physical_ppi, false)?;
        self.retire_host_activation()
    }

    fn publish_levels(
        &self,
        snapshot: ArmTimerSnapshot,
        physical_counter: u64,
    ) -> VgicResult<bool> {
        let virtual_level = snapshot.irq_asserted(ArmTimerKind::Virtual, physical_counter);
        let physical_level = snapshot.irq_asserted(ArmTimerKind::Physical, physical_counter);
        self.vgic
            .set_ppi_level(self.vcpu, self.virtual_ppi, virtual_level)?;
        self.vgic
            .set_ppi_level(self.vcpu, self.physical_ppi, physical_level)?;
        Ok(virtual_level || physical_level)
    }

    /// Native deactivation never waits for a different CPU. Task preparation
    /// retires migrated activations before the next hardware binding.
    pub(in crate::arch::aarch64) fn retire_local_host_activation(
        &self,
    ) -> Result<(), arm_vgic::GicV3BackendError> {
        let activation = {
            let mut active = self.host_activation.lock_irqsave();
            if let Some(activation) = *active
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
        if let Some(activation) = activation {
            super::super::gic::deactivate_host_irq(activation.token);
        }
        Ok(())
    }

    pub(in crate::arch::aarch64) fn retire_host_activation(&self) -> VgicResult {
        let activation = self.host_activation.lock_irqsave().take();
        let Some(activation) = activation else {
            return Ok(());
        };
        if let Err(error) = self.complete_host_activation(activation) {
            *self.host_activation.lock_irqsave() = Some(activation);
            return Err(error);
        }
        Ok(())
    }

    fn complete_host_activation(&self, activation: HostTimerActivation) -> VgicResult {
        let current_cpu = default_host().this_cpu_id();
        if activation.owner_cpu == current_cpu {
            super::super::gic::deactivate_host_irq(activation.token);
            return Ok(());
        }

        let mut token = activation.token;
        crate::host::task::run_on_cpu_sync(
            activation.owner_cpu,
            deactivate_host_timer_irq,
            (&mut token as *mut usize).cast(),
        )
        .map_err(|error| arm_vgic::VgicError::HostService {
            operation: "deactivate host virtual-timer PPI",
            detail: std::format!(
                "cannot run completion on owner CPU {}: {error:?}",
                activation.owner_cpu
            ),
        })
    }
}

/// Couples the physical acknowledgement with the live list register that
/// retires it. Both must be resolved on the CPU that acknowledged the PPI.
pub(in crate::arch::aarch64) struct LoadedTimerPpi<'binding> {
    activation: HostTimerActivation,
    mapping: LoadedLocalPpi<'binding>,
}

impl LoadedTimerPpi<'_> {
    pub(in crate::arch::aarch64) fn save(
        self,
        timer: &Aarch64TimerBinding,
        irq_guard: &super::super::policy::ArmHostIrqGuard,
        new_acknowledgement: Option<usize>,
    ) -> VgicResult {
        let live =
            super::super::gic::local_ppi_is_live(self.mapping.list_register_index(), irq_guard);
        let result = self.mapping.save();

        // A new acknowledge of this banked PPI can only occur after hardware
        // retires the old activation. It must never be deactivated by old-LR
        // cleanup, even when saving the interface fails.
        if live
            && !new_acknowledgement.is_some_and(|token| {
                super::super::gic::host_irq_intid(token) == timer.host_virtual_timer_intid
            })
        {
            // The saved vCPU now owns a software LR. Release the physical
            // activation even if the save failed, so a withdrawn pending LR
            // cannot suppress the next hardware timer assertion.
            super::super::gic::deactivate_host_irq(self.activation.token);
        }
        result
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

fn cancel_wait_timer(handle: HardKernelTimerHandle) {
    if let Err(error) = default_host().cancel_timer(handle.into()) {
        warn!("failed to cancel blocked-vCPU architectural timer: {error}");
    }
}

impl Drop for Aarch64TimerBinding {
    fn drop(&mut self) {
        if self.registered.swap(false, Ordering::AcqRel) {
            self.backend
                .unregister_timer_ppi(self.vcpu, self.virtual_ppi);
        }
        self.wait_state.invalidate();
        let scheduled = self.scheduled.lock_irqsave().take();
        if let Some(scheduled) = scheduled {
            self.wait_state.retire_timer_epoch(scheduled.epoch);
            cancel_wait_timer(scheduled.handle);
        }
        let activation = self.host_activation.lock_irqsave().take();
        if let Some(activation) = activation
            && let Err(error) = self.complete_host_activation(activation)
        {
            warn!("failed to complete host timer PPI while dropping binding: {error}");
        }
    }
}

/// # Safety
///
/// `arg` must point to a live `usize` for the duration of the synchronous
/// cross-CPU call.
unsafe fn deactivate_host_timer_irq(arg: *mut ()) {
    let token = unsafe { *arg.cast::<usize>() };
    super::super::gic::deactivate_host_irq(token);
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
