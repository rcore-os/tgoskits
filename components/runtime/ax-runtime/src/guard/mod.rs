//! CPU-local implementation of the lock context runtime.

mod state;
use state::{RuntimeGuardState, RuntimeIrqState, RuntimePreemptState, SchedulerBatonState};

/// Installs the one process-wide user-return boundary probe.
///
/// The hook runs after the final no-work snapshot and must not allocate,
/// block, or enter the scheduler. It is never replaced or removed.

#[ax_percpu::def_percpu]
static RUNTIME_GUARD_STATE: RuntimeGuardState = RuntimeGuardState::new();

pub(crate) fn assert_boot_preemption_held() {
    let state = read_state();
    assert_eq!(
        state.irq,
        RuntimeIrqState::new(),
        "IRQ guard crossed a runtime boot phase"
    );
    assert_eq!(
        state.preempt,
        RuntimePreemptState::new(),
        "preemption guard crossed a runtime boot phase"
    );
    assert_eq!(
        current_preempt_depth(),
        1,
        "boot current must retain PREEMPT_DISABLED until scheduler publication"
    );
}
pub(crate) fn release_bootstrap_preemption() {
    let state = read_state();
    assert!(state.irq.is_clear() && state.preempt.is_clear());
    assert_eq!(
        current_preempt_depth(),
        1,
        "bootstrap release requires the exact Linux boot preemption depth"
    );
    with_current_cpu_pin(cpu_local::release_bootstrap_preemption)
        .unwrap_or_else(|error| panic!("bootstrap preemption owner is invalid: {error}"));
    assert_eq!(
        current_preempt_depth(),
        0,
        "bootstrap preemption depth must be released exactly once"
    );
    // Linux's schedule_preempt_disabled() lowers PREEMPT_DISABLED without
    // clearing need-resched, then enters schedule() unconditionally. Do the
    // same after every scheduler dependency and the task identity are live;
    // the scheduler decision, not bootstrap release, consumes pending work.
    assert!(
        ax_plat::arch::interrupt::irqs_enabled(),
        "multitask bootstrap must publish IRQ delivery before releasing PREEMPT_DISABLED"
    );
    ax_task::runtime::switch::schedule_current_cpu()
        .unwrap_or_else(|error| panic!("bootstrap scheduler entry failed: {error}"));
}

/// Services scheduler work and retains IRQ exclusion through userspace entry.
///
/// On success, the caller must complete the private prepared user-entry token
/// immediately. Its architecture return instruction restores the saved user
/// IRQ state, matching Linux's final IRQ-off `exit_to_user_mode_loop()` check.
#[cfg(feature = "uspace")]
pub(crate) fn prepare_user_return() -> Result<(), ax_task::thread::TaskError> {
    loop {
        if !ax_plat::arch::interrupt::irqs_enabled() {
            return Err(ax_task::thread::TaskError::UnsafeContext);
        }
        ax_plat::arch::interrupt::disable_irqs();
        let observe = |pin: &cpu_local::CpuPin<'_>| {
            let state = RUNTIME_GUARD_STATE.with_current(pin, |state| *state);
            if !state.irq.is_clear()
                || !state.preempt.is_clear()
                || current_preempt_depth_pinned(pin) != 0
                || in_hard_irq_on(pin)
            {
                return Err(ax_task::thread::TaskError::UnsafeContext);
            }
            crate::thread::current_cpu_needs_reschedule_pinned(pin)
        };
        // SAFETY: local IRQs were disabled above and stay disabled throughout
        // this non-escaping observation, preventing migration and re-entry.
        let pending = unsafe { cpu_local::with_cpu_pin(observe) }
            .unwrap_or_else(|error| panic!("runtime CPU-local state is invalid: {error}"));
        let pending = match pending {
            Ok(pending) => pending,
            Err(error) => {
                ax_plat::arch::interrupt::enable_irqs();
                return Err(error);
            }
        };
        if !pending {
            // Keep IRQs disabled. The runtime's private prepared user-entry
            // token enters the architecture return path without exposing a
            // kernel IRQ window after the final no-work snapshot.
            return Ok(());
        }

        ax_plat::arch::interrupt::enable_irqs();
        // The ordinary task entry consumes both request classes. Recheck with
        // IRQs disabled after it returns, like exit_to_user_mode_loop().
        ax_task::runtime::switch::schedule_current_cpu()?;
    }
}

/// Validates a public scheduler entry before it can publish task state.
pub(crate) fn validate_schedule_context(
    _origin: ax_task::runtime::switch::RuntimeScheduleOrigin,
) -> ax_task::runtime::RuntimeStatus {
    use ax_task::runtime::RuntimeStatus;

    if !ax_plat::arch::interrupt::irqs_enabled() {
        return RuntimeStatus::UnsafeContext;
    }
    // Linux's public scheduling entry validates the task-context preemption
    // word while already inside one IRQ-excluded boundary. Keep the same
    // single window here instead of toggling IRQs once for the guard-state
    // read and again while sampling the architecture depth.
    ax_plat::arch::interrupt::disable_irqs();
    let valid = with_current_cpu_pin(|pin| {
        let state = RUNTIME_GUARD_STATE.with_current(pin, |state| *state);
        state.irq.is_clear()
            && state.preempt.is_clear()
            && current_preempt_depth_pinned(pin) == 0
            && !in_hard_irq_on(pin)
    });
    ax_plat::arch::interrupt::enable_irqs();
    if valid {
        RuntimeStatus::Success
    } else {
        RuntimeStatus::UnsafeContext
    }
}

/// Validates an owner-only CpuLocal access against the fixed CPU guard state.
pub(crate) fn validate_owner_cpu_context() -> ax_task::runtime::RuntimeStatus {
    use ax_task::runtime::RuntimeStatus;

    // Every valid owner scope already disabled raw IRQs before reconstructing
    // the CpuLocal reference. Refuse to create a diagnostic IRQ window here:
    // doing so would itself permit the scheduler re-entry this check prevents.
    if ax_plat::arch::interrupt::irqs_enabled() {
        return RuntimeStatus::UnsafeContext;
    }
    with_current_cpu_pin(|pin| {
        let state = RUNTIME_GUARD_STATE.with_current(pin, |state| *state);
        if in_hard_irq_on(pin) && state.irq.is_clear() {
            if state.preempt.is_clear() && current_preempt_depth_pinned(pin) != 0 {
                return RuntimeStatus::Success;
            }
            return RuntimeStatus::UnsafeContext;
        }
        if state.owns_cpu_context() {
            RuntimeStatus::Success
        } else {
            RuntimeStatus::UnsafeContext
        }
    })
}

#[cfg(not(any(test, feature = "host-test")))]
pub(crate) fn inherits_hardirq_cpu_owner() -> bool {
    if ax_plat::arch::interrupt::irqs_enabled() {
        return false;
    }
    with_current_cpu_pin(|pin| {
        let state = RUNTIME_GUARD_STATE.with_current(pin, |state| *state);
        in_hard_irq_on(pin) && state.irq.is_clear() && state.preempt.is_clear()
    })
}

/// Reports whether the current CPU is in a context that must not sleep.
#[cfg(feature = "fs")]
pub(crate) fn in_atomic_context() -> bool {
    if !ax_plat::arch::interrupt::irqs_enabled() {
        return true;
    }
    if ax_irq::in_irq_context() {
        return true;
    }

    // A raw local-IRQ window gives a coherent snapshot of preemption nesting
    // without recursively entering ax-kspin's LockRuntime hooks.
    ax_plat::arch::interrupt::disable_irqs();
    let guarded = read_state().has_context_guard(current_preempt_depth());
    ax_plat::arch::interrupt::enable_irqs();
    guarded
}
#[cfg(not(any(test, feature = "host-test")))]
pub(crate) fn enter_irq() {
    let outer_irqs_enabled = ax_plat::arch::interrupt::irqs_enabled();
    ax_plat::arch::interrupt::disable_irqs();

    with_guard_state_mut(|state| state.enter_irq(outer_irqs_enabled));
}
#[cfg(not(any(test, feature = "host-test")))]
pub(crate) fn exit_irq(owner: &'static str) {
    let (must_schedule, restore_irqs) = with_current_cpu_pin(|pin| {
        let preempt_depth = current_preempt_depth_pinned(pin);
        with_guard_state_mut_pinned(pin, |state| {
            if irq_guard_exit_needs_schedule(state, preempt_depth, || {
                // SAFETY: raw IRQ exclusion retains the same CPU while this
                // query observes the current CpuRemote's sticky request. The
                // closure is reached only at the final schedulable IRQ boundary;
                // nested irqsave guards leave the decision to preempt-enable.
                let needs_reschedule = unsafe {
                    ax_task::runtime::cpu::current_needs_immediate_scheduler_work_pinned()
                }
                .unwrap_or_else(|error| {
                    panic!("IRQ guard exit lost the current scheduler owner: {error:?}")
                });
                if needs_reschedule {
                    publish_preemption_pending_pinned(pin, true);
                }
                needs_reschedule
            }) {
                (true, false)
            } else {
                (false, state.exit_irq(owner))
            }
        })
    });

    if must_schedule {
        // SAFETY: the final task-context IRQ guard and raw IRQ exclusion stay
        // live until scheduler-frame entry atomically consumes that depth.
        if let Err(error) =
            unsafe { ax_task::runtime::switch::schedule_current_cpu_from_irq_guard_exit() }
        {
            panic!("IRQ-guard-exit scheduler entry failed: {error}");
        }
        return;
    }

    if restore_irqs {
        ax_plat::arch::interrupt::enable_irqs();
    }
}

#[cfg(not(any(test, feature = "host-test")))]
pub(crate) fn publish_local_scheduler_work() -> bool {
    assert!(
        !ax_plat::arch::interrupt::irqs_enabled(),
        "local scheduler-work query requires an IRQ publication guard"
    );
    with_current_cpu_pin(|pin| {
        publish_preemption_pending_pinned(pin, true);
        in_hard_irq_on(pin)
            || RUNTIME_GUARD_STATE.with_current(pin, |state| {
                state.local_scheduler_work_is_self_serviced(current_preempt_depth_pinned(pin))
            })
    })
}

#[cfg(all(
    any(test, feature = "host-test"),
    any(feature = "ipi", feature = "wake-ipi")
))]
pub(crate) const fn publish_local_scheduler_work() -> bool {
    false
}
pub(crate) fn finish_initial_context_switch() {
    assert_eq!(
        current_preempt_depth(),
        0,
        "initial scheduler frame must own only the transferred scheduler baton"
    );
    let needs_reschedule = {
        // SAFETY: the transferred scheduler baton and raw IRQ exclusion retain
        // this CPU until its initial switch tail has been consumed.
        unsafe { ax_task::runtime::cpu::current_needs_immediate_scheduler_work_pinned() }
            .unwrap_or_else(|error| panic!("initial scheduler tail lost its owner: {error:?}"))
    };
    let _task_context_safe = exit_scheduler_frame_guard_inner(
        ax_task::runtime::switch::RuntimeSchedulerReturn::Task,
        needs_reschedule,
        "initial scheduler frame",
    );
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreemptExitOrigin {
    Task,
    IrqReturn,
}
impl PreemptExitOrigin {
    const fn is_irq_return(self) -> bool {
        matches!(self, Self::IrqReturn)
    }
}

#[cfg(not(test))]
fn exit_lock_preempt(origin: PreemptExitOrigin, token: cpu_local::PreemptionToken) {
    let irq_return = origin.is_irq_return();
    assert!(
        !irq_return || !ax_plat::arch::interrupt::irqs_enabled(),
        "IRQ-return preemption exit requires hardware IRQs disabled"
    );
    let cpu_local::PreemptionExit::Pending(pending) = cpu_local::finish_preemption(token) else {
        return;
    };

    // Like Linux's preempt_count_dec_and_test(), only the final pending exit
    // enters the IRQ-excluded scheduling path. The retained depth pins this
    // execution until the scheduler baton or pending.release() consumes it.
    let irqs_were_enabled = ax_plat::arch::interrupt::irqs_enabled();
    if irqs_were_enabled {
        ax_plat::arch::interrupt::disable_irqs();
    }

    let must_schedule = claim_preempt_exit_scheduler(origin, irqs_were_enabled);

    // A pending final exit retains depth one until either a CPU-local scheduler
    // baton or a later safe point owns the observation. Releasing it never
    // clears the pending bit; the scheduler tail republishes the authoritative
    // ax-task state after it has processed the current runqueue.
    pending.release();

    if must_schedule {
        use ax_task::runtime::switch::RuntimeSchedulerEntry;

        let entry = match origin {
            PreemptExitOrigin::Task => RuntimeSchedulerEntry::PreemptExit,
            PreemptExitOrigin::IrqReturn => RuntimeSchedulerEntry::IrqReturn,
        };
        // SAFETY: the preclaimed CPU-local baton and raw IRQ exclusion replace
        // the exact final preemption depth without exposing a preemptible gap.
        if let Err(error) =
            unsafe { ax_task::runtime::switch::schedule_current_cpu_from_preempt_exit(entry) }
        {
            panic!("preemption-exit scheduler entry failed: {error}");
        }
        assert_eq!(
            ax_plat::arch::interrupt::irqs_enabled(),
            !irq_return,
            "scheduler continuation restored the wrong hardware IRQ state"
        );
        return;
    }

    if !irq_return && irqs_were_enabled {
        ax_plat::arch::interrupt::enable_irqs();
    }
}

#[cfg(not(test))]
fn claim_preempt_exit_scheduler(origin: PreemptExitOrigin, irqs_were_enabled: bool) -> bool {
    with_current_cpu_pin(|pin| {
        let preempt_depth = current_preempt_depth_pinned(pin);
        with_guard_state_mut_pinned(pin, |state| {
            let must_schedule = preempt_exit_needs_schedule(
                state,
                preempt_depth,
                origin,
                irqs_were_enabled,
                || in_hard_irq_on(pin),
            );
            if must_schedule {
                assert!(
                    state.claim_preempt_exit_scheduler(preempt_depth),
                    "final preemption depth could not become the scheduler baton"
                );
            }
            must_schedule
        })
    })
}

/// Enters an ordinary lock-preemption scope unless a stronger owner scope is active.
///
/// Scheduler frames and runtime IRQ guards already retain this CPU with raw
/// local IRQs disabled. Reusing that ownership matches Linux rq locking: one
/// outer rq/IRQ transaction covers its internal task-state locks, so those
/// locks must not repeatedly mutate the suspended task's preemption word.
#[cfg(not(any(test, feature = "host-test")))]
#[inline(always)]
pub(crate) fn enter_lock_preempt() -> Option<cpu_local::PreemptionToken> {
    if !ax_plat::arch::interrupt::irqs_enabled() {
        let state = read_state();
        if state.owns_cpu_context()
            || (state.irq.is_clear()
                && state.preempt.is_clear()
                && with_current_cpu_pin(in_hard_irq_on))
        {
            return None;
        }
    }
    let token = cpu_local::enter_preemption();
    Some(token)
}

#[cfg(any(test, feature = "host-test"))]
pub(crate) const fn enter_lock_preempt() -> Option<cpu_local::PreemptionToken> {
    None
}

#[cfg(not(test))]
pub(crate) fn exit_preempt(token: cpu_local::PreemptionToken) {
    exit_lock_preempt(PreemptExitOrigin::Task, token);
}

#[cfg(test)]
pub(crate) fn exit_preempt(_token: cpu_local::PreemptionToken) {
    panic!("unit-test runtime cannot exit an unowned preemption guard")
}

#[cfg(not(test))]
pub(crate) fn exit_preempt_from_irq_return(token: cpu_local::PreemptionToken) {
    exit_lock_preempt(PreemptExitOrigin::IrqReturn, token);
}

#[cfg(test)]
pub(crate) fn exit_preempt_from_irq_return(_token: cpu_local::PreemptionToken) {
    panic!("unit-test runtime cannot exit an unowned IRQ-return guard")
}
/// Checks only context constraints after the selected preemption word returned
/// `FinalPending`; that transition is already the reschedule observation.
fn preempt_exit_needs_schedule(
    state: &RuntimeGuardState,
    preempt_depth: u32,
    origin: PreemptExitOrigin,
    irqs_were_enabled: bool,
    in_hard_irq: impl FnOnce() -> bool,
) -> bool {
    state.irq.is_clear()
        && preempt_depth == 1
        && matches!(state.preempt.scheduler_baton, SchedulerBatonState::Finished)
        && (origin.is_irq_return() || irqs_were_enabled)
        && !in_hard_irq()
}
#[cfg(any(test, not(feature = "host-test")))]
fn irq_guard_exit_needs_schedule(
    state: &RuntimeGuardState,
    preempt_depth: u32,
    needs_reschedule: impl FnOnce() -> bool,
) -> bool {
    state.irq.depth == 1
        && state.irq.outer_irqs_enabled
        && preempt_depth == 0
        && state.preempt.is_clear()
        && needs_reschedule()
}
pub(crate) fn enter_scheduler_frame_guard(
    _origin: ax_task::runtime::switch::RuntimeScheduleOrigin,
    entry: ax_task::runtime::switch::RuntimeSchedulerEntry,
) -> ax_task::runtime::switch::RuntimeSchedulerFrameEnterResult {
    use ax_task::runtime::switch::{RuntimeSchedulerEntry, RuntimeSchedulerFrameEnterResult};

    let irqs_enabled = ax_plat::arch::interrupt::irqs_enabled();
    if entry == RuntimeSchedulerEntry::IrqReturnContinuation {
        if irqs_enabled || in_hard_irq() {
            return RuntimeSchedulerFrameEnterResult::failure();
        }
        #[cfg(feature = "qperf-metrics")]
        crate::thread::record_irq_return_scheduler_continuation();
        if !enter_irq_return_continuation_scheduler() {
            return RuntimeSchedulerFrameEnterResult::failure();
        }
        // SAFETY: the continuation reacquired its baton with local IRQs masked.
        return unsafe { with_irq_disabled_cpu_pin(crate::thread::scheduler_frame_capabilities) };
    }
    let raw_state_valid = match entry {
        RuntimeSchedulerEntry::Task => irqs_enabled,
        RuntimeSchedulerEntry::PreemptExit
        | RuntimeSchedulerEntry::IrqReturn
        | RuntimeSchedulerEntry::IrqGuardExit => !irqs_enabled,
        RuntimeSchedulerEntry::IrqReturnContinuation => unreachable!(),
    };
    if !raw_state_valid {
        return RuntimeSchedulerFrameEnterResult::failure();
    }

    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: local IRQ exclusion pins this CPU until the callback returns.
    let capabilities =
        unsafe { with_irq_disabled_cpu_pin(|pin| claim_scheduler_cpu_state(pin, entry)) };
    let Some(capabilities) = capabilities else {
        if irqs_enabled {
            ax_plat::arch::interrupt::enable_irqs();
        }
        return RuntimeSchedulerFrameEnterResult::failure();
    };
    capabilities
}

fn enter_irq_return_continuation_scheduler() -> bool {
    assert!(
        !ax_plat::arch::interrupt::irqs_enabled(),
        "IRQ-return continuation must enter with hardware IRQs disabled"
    );
    let Some(token) = enter_lock_preempt() else {
        return false;
    };

    // Linux preempt_schedule_irq() disables preemption before opening local
    // IRQs between __schedule() passes. The token prevents an interrupt in
    // this window from recursively scheduling, while carrying no CpuPin,
    // owner borrow, or scheduler baton across the IRQ-enabled interval.
    ax_plat::arch::interrupt::enable_irqs();
    // x86 STI defers maskable interrupts through the following instruction.
    // Keep one architecture relaxation in the window so a pending IRQ can be
    // delivered before CLI closes the next scheduler transaction.
    core::hint::spin_loop();
    #[cfg(feature = "qperf-metrics")]
    crate::thread::record_irq_return_scheduler_window();
    ax_plat::arch::interrupt::disable_irqs();

    let cpu_local::PreemptionExit::Pending(pending) = cpu_local::finish_preemption(token) else {
        panic!("IRQ-return continuation lost its pending scheduler request");
    };
    let preclaimed =
        with_guard_state_mut(|state| state.claim_preempt_exit_scheduler(current_preempt_depth()));
    pending.release();
    preclaimed
        && with_guard_state_mut(|state| state.enter_preclaimed_scheduler(current_preempt_depth()))
}

fn claim_scheduler_cpu_state(
    pin: &cpu_local::CpuPin<'_>,
    entry: ax_task::runtime::switch::RuntimeSchedulerEntry,
) -> Option<ax_task::runtime::switch::RuntimeSchedulerFrameEnterResult> {
    use ax_task::runtime::switch::RuntimeSchedulerEntry;

    if in_hard_irq_on(pin) {
        return None;
    }
    let preempt_depth = current_preempt_depth_pinned(pin);
    let claimed = with_guard_state_mut_pinned(pin, |state| match entry {
        RuntimeSchedulerEntry::Task => state.claim_task_scheduler(preempt_depth),
        RuntimeSchedulerEntry::PreemptExit | RuntimeSchedulerEntry::IrqReturn => {
            state.enter_preclaimed_scheduler(preempt_depth)
        }
        RuntimeSchedulerEntry::IrqReturnContinuation => unreachable!(),
        RuntimeSchedulerEntry::IrqGuardExit => state.claim_irq_exit_scheduler(preempt_depth),
    });
    claimed.then(|| crate::thread::scheduler_frame_capabilities(pin))
}
pub(crate) fn exit_scheduler_frame_guard(
    return_to: ax_task::runtime::switch::RuntimeSchedulerReturn,
    needs_reschedule: bool,
) -> bool {
    exit_scheduler_frame_guard_inner(return_to, needs_reschedule, "resumed scheduler frame")
}
fn exit_scheduler_frame_guard_inner(
    return_to: ax_task::runtime::switch::RuntimeSchedulerReturn,
    needs_reschedule: bool,
    owner: &'static str,
) -> bool {
    use ax_task::runtime::switch::RuntimeSchedulerReturn;

    assert!(
        !ax_plat::arch::interrupt::irqs_enabled(),
        "scheduler baton must keep hardware IRQs disabled until switch tail"
    );
    // SAFETY: the checked IRQ mask prevents migration until the callback returns.
    unsafe {
        with_irq_disabled_cpu_pin(|pin| {
            publish_preemption_pending_pinned(pin, needs_reschedule);
            with_guard_state_mut_pinned(pin, |state| state.exit_scheduler_preempt(owner));
            crate::clock_event_runtime::finish_deferred_rearm_pinned(pin);
        });
    }
    match return_to {
        RuntimeSchedulerReturn::Task => {
            ax_plat::arch::interrupt::enable_irqs();
            true
        }
        RuntimeSchedulerReturn::IrqReturn => false,
    }
}

/// Linear proof that one fixed CPU owns the scheduler baton for a raw switch.
///
/// Construction validates the dynamic guard state before any active-mm side
/// effect. Local IRQ exclusion and the borrowed CPU pin then prevent the
/// state or CPU identity from changing before the token is consumed.
#[must_use = "the prepared scheduler baton must be transferred to the switch tail"]
pub(crate) struct PreparedSchedulerSwitchBaton<'pin, 'cpu> {
    pin: &'pin cpu_local::CpuPin<'cpu>,
}

impl PreparedSchedulerSwitchBaton<'_, '_> {
    /// Commits the already-validated baton to the incoming switch tail.
    #[inline(always)]
    pub(crate) fn transfer(self) {
        // SAFETY: construction validated the scheduler-owned state on this
        // exact pin. IRQ exclusion prevents migration, re-entry, or another
        // guard-state mutation until this move-only token is consumed.
        unsafe {
            cpu_local::with_exclusive_cpu(self.pin, |exclusive| {
                RUNTIME_GUARD_STATE.with_current_mut(exclusive, |state| {
                    state.commit_prepared_scheduler_preempt();
                });
            });
        }
    }
}

/// Validates the fixed CPU-local baton before the raw switch becomes visible.
pub(crate) fn prepare_scheduler_switch_baton<'pin, 'cpu>(
    pin: &'pin cpu_local::CpuPin<'cpu>,
) -> PreparedSchedulerSwitchBaton<'pin, 'cpu> {
    assert!(
        !ax_plat::arch::interrupt::irqs_enabled(),
        "scheduler switch requires local IRQs disabled"
    );
    let state = RUNTIME_GUARD_STATE.with_current(pin, |state| *state);
    assert!(
        state.irq.is_clear() && state.preempt.has_active_scheduler_baton(),
        "scheduler switch requires the active CPU-local scheduler baton"
    );
    PreparedSchedulerSwitchBaton { pin }
}
fn in_hard_irq() -> bool {
    ax_irq::in_irq_context()
}

fn in_hard_irq_on(pin: &cpu_local::CpuPin<'_>) -> bool {
    ax_irq::in_irq_context_pinned(pin)
}

#[inline(always)]
fn read_state() -> RuntimeGuardState {
    if !ax_plat::arch::interrupt::irqs_enabled() {
        // Raw IRQ exclusion already fixes the CPU and prevents every local
        // guard-state mutation. Reading the CPU-owned object directly avoids
        // rebuilding task-current identity inside an existing owner scope.
        return unsafe { RUNTIME_GUARD_STATE.with_current_cpu_area(|state| *state) }
            .unwrap_or_else(|error| panic!("runtime CPU-owner state is invalid: {error}"));
    }
    with_guard_state(|state| *state)
}

#[inline(always)]
fn current_preempt_depth() -> u32 {
    with_current_cpu_pin(current_preempt_depth_pinned)
}

#[inline(always)]
fn current_preempt_depth_pinned(pin: &cpu_local::CpuPin<'_>) -> u32 {
    cpu_local::preemption_snapshot(pin)
        .unwrap_or_else(|error| panic!("architecture preemption state is invalid: {error}"))
        .depth()
}
fn publish_preemption_pending_pinned(pin: &cpu_local::CpuPin<'_>, pending: bool) {
    if pending {
        cpu_local::set_preemption_pending(pin)
    } else {
        cpu_local::clear_preemption_pending(pin)
    }
    .unwrap_or_else(|error| panic!("architecture preemption publication failed: {error}"));
}

fn with_current_cpu_pin<R>(
    operation: impl for<'scope> FnOnce(&cpu_local::CpuPin<'scope>) -> R,
) -> R {
    let restore_irqs = ax_plat::arch::interrupt::irqs_enabled();
    if restore_irqs {
        ax_plat::arch::interrupt::disable_irqs();
    }
    // SAFETY: local IRQ exclusion prevents migration for the complete
    // non-escaping CPU-local operation.
    let result = unsafe { with_irq_disabled_cpu_pin(operation) };
    if restore_irqs {
        ax_plat::arch::interrupt::enable_irqs();
    }
    result
}

/// # Safety
/// Local interrupts must be disabled throughout the non-escaping operation.
unsafe fn with_irq_disabled_cpu_pin<R>(
    operation: impl for<'scope> FnOnce(&cpu_local::CpuPin<'scope>) -> R,
) -> R {
    // SAFETY: the caller's local IRQ exclusion prevents migration until the
    // callback returns and the scoped pin is no longer accessible.
    unsafe { cpu_local::with_cpu_pin(operation) }
        .unwrap_or_else(|error| panic!("runtime CPU-local state is invalid: {error}"))
}

fn with_guard_state<R>(operation: impl for<'value> FnOnce(&'value RuntimeGuardState) -> R) -> R {
    with_current_cpu_pin(|pin| RUNTIME_GUARD_STATE.with_current(pin, operation))
}
fn with_guard_state_mut<R>(
    operation: impl for<'value> FnOnce(&'value mut RuntimeGuardState) -> R,
) -> R {
    with_current_cpu_pin(|pin| with_guard_state_mut_pinned(pin, operation))
}

fn with_guard_state_mut_pinned<R>(
    pin: &cpu_local::CpuPin<'_>,
    operation: impl for<'value> FnOnce(&'value mut RuntimeGuardState) -> R,
) -> R {
    assert!(
        !ax_plat::arch::interrupt::irqs_enabled(),
        "mutable runtime guard state requires local IRQ exclusion"
    );
    // SAFETY: local IRQ exclusion prevents migration, re-entry, and every
    // conflicting owner access for the complete callback.
    unsafe {
        cpu_local::with_exclusive_cpu(pin, |exclusive| {
            RUNTIME_GUARD_STATE.with_current_mut(exclusive, operation)
        })
    }
}

#[cfg(test)]
mod tests;
