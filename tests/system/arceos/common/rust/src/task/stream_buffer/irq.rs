//! Hard-kernel-timer coverage of the borrowed IRQ producer and its teardown.

use std::{
    boxed::Box,
    hint::spin_loop,
    string::String,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_alloc::alloc_audit::AllocAuditScope;
use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    sync::{IrqSendOutcome, StreamBuffer, StreamRecvError, StreamSendError},
    task::{
        thread::{
            TaskError, ThreadState,
            current::{set_current_thread_affinity, validate_blocking_context},
        },
        time::{
            MonotonicDeadline,
            hard_timer::{
                HardKernelTimerAction, HardKernelTimerCallback, HardKernelTimerHandle,
                arm_hard_kernel_timer, register_hard_restartable_kernel_timer,
            },
            timer::{KernelTimerCancelOutcome, cancel_kernel_timer},
        },
    },
};

use super::{pin_current_to, single_cpu, wait_until};

pub(super) fn run() -> crate::TestResult {
    hard_irq_two_phase_wake()?;
    irq_full_outcome()?;
    irq_busy_outcome()?;
    blocking_entries_reject_hard_irq_context()?;
    in_flight_registration()?;
    in_flight_close_and_reclaim()
}

const OUTCOME_BUSY: i32 = -1;
const OUTCOME_FULL: i32 = -2;
const OUTCOME_CLOSED: i32 = -3;

fn encode_outcome(outcome: IrqSendOutcome) -> i32 {
    match outcome {
        IrqSendOutcome::Sent(n) => n as i32,
        IrqSendOutcome::Busy => OUTCOME_BUSY,
        IrqSendOutcome::Full => OUTCOME_FULL,
        IrqSendOutcome::Closed => OUTCOME_CLOSED,
    }
}

/// A real hard timer writes in two invocations: the below-trigger write must
/// not complete the blocked receive, the crossing write wakes it directly and
/// in order before the receive's own deadline, and the whole IRQ path
/// allocates nothing.
fn hard_irq_two_phase_wake() -> crate::TestResult {
    static PHASE: AtomicUsize = AtomicUsize::new(0);
    static IRQ_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
    static OUTCOME_0: AtomicI32 = AtomicI32::new(0);
    static OUTCOME_1: AtomicI32 = AtomicI32::new(0);
    static NOTIFIED_NS: AtomicU64 = AtomicU64::new(0);
    static RESUMED_NS: AtomicU64 = AtomicU64::new(0);
    static RECV_ELAPSED_MS: AtomicU64 = AtomicU64::new(u64::MAX);
    static DONE: AtomicBool = AtomicBool::new(false);
    PHASE.store(0, Ordering::Release);
    IRQ_ALLOCATIONS.store(0, Ordering::Release);
    OUTCOME_0.store(0, Ordering::Release);
    OUTCOME_1.store(0, Ordering::Release);
    RECV_ELAPSED_MS.store(u64::MAX, Ordering::Release);
    DONE.store(false, Ordering::Release);

    // The timer owner is this task: arming the second phase must come from
    // the same CPU as the registration.
    let old_affinity = pin_current_to(0);
    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let probe = stream.probe();
    let (producer, consumer) = stream.into_endpoints();
    let mut irq_producer = producer.into_irq_producer();
    let callback = unsafe {
        // SAFETY: each invocation runs one bounded `try_send` plus a scoped
        // allocation counter, allocates nothing, and the owned endpoint is
        // reclaimed by the timer's task-context cancellation path. Both
        // invocations only disarm, so no close notification can stand in for
        // the direct wake while the receive is observed.
        HardKernelTimerCallback::new(Box::new(move |_| {
            let phase = PHASE.fetch_add(1, Ordering::AcqRel);
            let scope = AllocAuditScope::enter();
            let outcome = if phase == 0 {
                irq_producer.try_send(b"ab")
            } else {
                NOTIFIED_NS.store(ax_monotonic_time().as_nanos() as u64, Ordering::Release);
                irq_producer.try_send(b"cd")
            };
            IRQ_ALLOCATIONS.fetch_add(scope.finish(), Ordering::AcqRel);
            let slot = if phase == 0 { &OUTCOME_0 } else { &OUTCOME_1 };
            slot.store(encode_outcome(outcome), Ordering::Release);
            HardKernelTimerAction::Disarm
        }))
    };
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-irq-recv"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let started = Instant::now();
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(3))
                .expect("the crossing hard-IRQ write must complete the receive");
            RESUMED_NS.store(ax_monotonic_time().as_nanos() as u64, Ordering::Release);
            RECV_ELAPSED_MS.store(started.elapsed().as_millis() as u64, Ordering::Release);
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"abcd");
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the hard-IRQ receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    let timer = register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(10)),
        callback,
    )
    .map_err(|_| "failed to register the hard producer timer")?;
    // Wait on the recorded result itself, not on the phase counter: the
    // counter advances before the outcome is published.
    wait_until(
        || OUTCOME_0.load(Ordering::Acquire) != 0,
        "the first hard-IRQ write must run",
    )?;
    assert_eq!(OUTCOME_0.load(Ordering::Acquire), 2);
    assert_eq!(
        probe.wake_attempts(),
        0,
        "a below-trigger hard-IRQ write must not ring the doorbell"
    );
    assert!(
        !DONE.load(Ordering::Acquire),
        "a below-trigger hard-IRQ write must not complete the receive"
    );
    // The main task confirms the first phase before triggering the second.
    arm_hard_kernel_timer(
        timer,
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(10)),
    )
    .map_err(|_| "failed to arm the second hard-IRQ write")?;
    wait_until(
        || OUTCOME_1.load(Ordering::Acquire) != 0,
        "the crossing hard-IRQ write must run",
    )?;
    assert_eq!(OUTCOME_1.load(Ordering::Acquire), 2);
    // Disarm leaves the producer open: neither close nor a worker retry
    // can substitute for this direct delivery.
    assert_eq!(probe.wake_attempts(), 1);
    assert_eq!(probe.direct_wakes(), 1);
    wait_until(
        || DONE.load(Ordering::Acquire),
        "the crossing hard-IRQ write must wake the receiver",
    )?;
    assert_eq!(
        IRQ_ALLOCATIONS.load(Ordering::Acquire),
        0,
        "the hard-IRQ send path must not allocate"
    );
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    // The receiver must resume on the second send before its own deadline:
    // a wake that never lands would still read the bytes at the 3 s expiry.
    assert!(
        RECV_ELAPSED_MS.load(Ordering::Acquire) < 2000,
        "the receive must resume on the direct wake, not at its deadline"
    );
    // The callback payload (and its producer endpoint) is reclaimed by the
    // timer's task-context completion or cancellation path.
    let cancel =
        cancel_kernel_timer(timer.into()).map_err(|_| "cancel must reach the owner base")?;
    assert!(
        matches!(
            cancel,
            KernelTimerCancelOutcome::Cancelled | KernelTimerCancelOutcome::CancellationDeferred
        ),
        "a disarm must cancel cleanly or defer while the callback exits"
    );
    set_current_thread_affinity(old_affinity).expect("test task affinity must be restored");
    let latency = RESUMED_NS
        .load(Ordering::Acquire)
        .saturating_sub(NOTIFIED_NS.load(Ordering::Acquire));
    println!(
        "task_stream_buffer: hard IRQ two-phase wake OK send_to_recv_ns={latency} wakes={} \
         allocations={}",
        probe.direct_wakes(),
        IRQ_ALLOCATIONS.load(Ordering::Acquire)
    );
    Ok(())
}

/// A full buffer reports `Full` and overwrites nothing.
fn irq_full_outcome() -> crate::TestResult {
    static OUTCOME: AtomicI32 = AtomicI32::new(0);
    OUTCOME.store(0, Ordering::Release);

    let stream = StreamBuffer::new(4, 4).map_err(|_| "capacity 4 stream must construct")?;
    let (producer, mut consumer) = stream.into_endpoints();
    let mut irq_producer = producer.into_irq_producer();
    assert_eq!(
        irq_producer.try_send(b"1234"),
        IrqSendOutcome::Sent(4),
        "the initial fill must succeed"
    );
    let callback = unsafe {
        // SAFETY: one bounded `try_send` and one atomic store per invocation;
        // the owned endpoint is reclaimed in task context.
        HardKernelTimerCallback::new(Box::new(move |_| {
            OUTCOME.store(
                encode_outcome(irq_producer.try_send(b"x")),
                Ordering::Release,
            );
            HardKernelTimerAction::Complete
        }))
    };
    let _timer = register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(10)),
        callback,
    )
    .map_err(|_| "failed to register the hard producer timer")?;
    wait_until(
        || OUTCOME.load(Ordering::Acquire) != 0,
        "the hard-IRQ full-buffer attempt must run",
    )?;
    assert_eq!(OUTCOME.load(Ordering::Acquire), OUTCOME_FULL);
    let mut out = [0u8; 8];
    assert_eq!(
        consumer
            .try_recv(&mut out)
            .map_err(|_| "receive must succeed")?,
        4
    );
    assert_eq!(&out[..4], b"1234");
    // The hard callback's endpoint is reclaimed after completion, so the
    // drained stream resolves to Closed.
    assert!(matches!(
        consumer.recv_timeout(&mut out, Duration::from_secs(2)),
        Err(StreamRecvError::Closed)
    ));
    println!("task_stream_buffer: IRQ full outcome OK");
    Ok(())
}

/// A contended state lock reports `Busy`, distinct from `Full`, accepts
/// nothing, and a retry of the same input succeeds later.
fn irq_busy_outcome() -> crate::TestResult {
    static FIRST_OUTCOME: AtomicI32 = AtomicI32::new(0);
    static RETRY_OUTCOME: AtomicI32 = AtomicI32::new(0);
    static HOLDING: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    FIRST_OUTCOME.store(0, Ordering::Release);
    RETRY_OUTCOME.store(0, Ordering::Release);
    HOLDING.store(false, Ordering::Release);
    RELEASE.store(false, Ordering::Release);

    let old_affinity = pin_current_to(0);
    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let probe = stream.probe();
    let (producer, mut consumer) = stream.into_endpoints();
    let mut irq_producer = producer.into_irq_producer();
    assert_eq!(
        irq_producer.try_send(b"12"),
        IrqSendOutcome::Sent(2),
        "the initial write must succeed"
    );
    let holder = ax_std::os::arceos::thread::builder(String::from("stream-lock-holder"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let limit = ax_monotonic_time() + Duration::from_secs(5);
            let hold = probe.hold_state();
            HOLDING.store(true, Ordering::Release);
            while !RELEASE.load(Ordering::Acquire) && ax_monotonic_time() < limit {
                spin_loop();
            }
            drop(hold);
        })
        .map_err(|_| "failed to spawn the lock holder")?;
    wait_until(
        || HOLDING.load(Ordering::Acquire),
        "the remote holder must take the state lock",
    )?;
    let callback = unsafe {
        // SAFETY: one bounded `try_send` and one atomic store per invocation.
        // The first attempt observes the remote holder, the rearmed retry
        // needs no spin; the owned endpoint is reclaimed in task context.
        HardKernelTimerCallback::new(Box::new(move |_| {
            let outcome = irq_producer.try_send(b"z");
            if FIRST_OUTCOME.load(Ordering::Acquire) == 0 {
                FIRST_OUTCOME.store(encode_outcome(outcome), Ordering::Release);
                HardKernelTimerAction::Disarm
            } else {
                RETRY_OUTCOME.store(encode_outcome(outcome), Ordering::Release);
                HardKernelTimerAction::Complete
            }
        }))
    };
    let timer = register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
        callback,
    )
    .map_err(|_| "failed to register the hard producer timer")?;
    wait_until(
        || FIRST_OUTCOME.load(Ordering::Acquire) != 0,
        "the contended hard-IRQ attempt must run",
    )?;
    assert_eq!(FIRST_OUTCOME.load(Ordering::Acquire), OUTCOME_BUSY);
    RELEASE.store(true, Ordering::Release);
    holder.join().map_err(|_| "lock holder must exit cleanly")?;
    arm_hard_kernel_timer(
        timer,
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
    )
    .map_err(|_| "failed to arm the uncontended retry")?;
    wait_until(
        || RETRY_OUTCOME.load(Ordering::Acquire) != 0,
        "the retried hard-IRQ attempt must run",
    )?;
    assert_eq!(RETRY_OUTCOME.load(Ordering::Acquire), 1);
    // The busy attempt accepted nothing and the retry carried the same bytes.
    let mut out = [0u8; 8];
    assert_eq!(
        consumer
            .recv_timeout(&mut out, Duration::from_secs(2))
            .map_err(|_| "the retried bytes must be readable")?,
        3
    );
    assert_eq!(&out[..3], b"12z");
    set_current_thread_affinity(old_affinity).expect("test task affinity must be restored");
    println!("task_stream_buffer: IRQ busy outcome OK");
    Ok(())
}

/// Blocking task endpoints reject hard-IRQ callers with a typed context error
/// instead of a park invariant panic.
fn blocking_entries_reject_hard_irq_context() -> crate::TestResult {
    static OUTCOME: AtomicI32 = AtomicI32::new(0);
    OUTCOME.store(0, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (producer, consumer) = stream.into_endpoints();
    let mut producer = producer;
    let mut consumer = consumer;
    let callback = unsafe {
        // SAFETY: both attempts stop at the context gate and record one atomic
        // outcome; the owned endpoints are reclaimed in task context.
        HardKernelTimerCallback::new(Box::new(move |_| {
            let mut out = [0u8; 4];
            let send_rejected = matches!(
                producer.send_timeout(b"x", Duration::from_millis(1)),
                Err(StreamSendError::Task(TaskError::UnsafeContext))
            );
            let recv_rejected = matches!(
                consumer.recv_timeout(&mut out, Duration::from_millis(1)),
                Err(StreamRecvError::Task(TaskError::UnsafeContext))
            );
            OUTCOME.store(
                if send_rejected && recv_rejected {
                    1
                } else {
                    -1
                },
                Ordering::Release,
            );
            HardKernelTimerAction::Complete
        }))
    };
    let _timer = register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(10)),
        callback,
    )
    .map_err(|_| "failed to register the context-probe timer")?;
    wait_until(
        || OUTCOME.load(Ordering::Acquire) != 0,
        "the hard-IRQ context probe must run",
    )?;
    assert_eq!(OUTCOME.load(Ordering::Acquire), 1);
    println!("task_stream_buffer: blocking context gate OK");
    Ok(())
}

/// The task cannot finish its wait while the IRQ still owns the claim.
/// Once the claim is released, the task can destroy the registration even
/// before the IRQ returns to its still-live writer.
fn in_flight_registration() -> crate::TestResult {
    use ax_std::os::arceos::task::diagnostics::ParkWakeGate;

    static DONE: AtomicBool = AtomicBool::new(false);
    static SENT: AtomicI32 = AtomicI32::new(0);
    DONE.store(false, Ordering::Release);
    SENT.store(0, Ordering::Release);
    let old_affinity = pin_current_to(0);
    let stream = StreamBuffer::new(8, 4).unwrap();
    let (producer, mut consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-drain-recv"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let mut out = [0u8; 8];
            assert_eq!(
                consumer.recv_timeout(&mut out, Duration::from_secs(4)),
                Ok(4)
            );
            assert_eq!(&out[..4], b"abcd");
            drop(consumer);
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the reclamation receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "IRQ receiver did not park",
    )?;
    let gate = ParkWakeGate::for_irq_notification(worker.id());
    let mut writer = producer.into_irq_producer();
    let owner = ax_std::os::arceos::thread::builder(String::from("stream-drain-irq"))
        .affinity(single_cpu(2))
        .spawn(move || {
            // SAFETY: one bounded send, with an independently timed atomic
            // gate after the scheduler wake. Completion reclaims the writer
            // in task context; the controller runs on a separate CPU.
            let callback = unsafe {
                HardKernelTimerCallback::new(Box::new(move |_| {
                    SENT.store(encode_outcome(writer.try_send(b"abcd")), Ordering::Release);
                    HardKernelTimerAction::Complete
                }))
            };
            register_hard_restartable_kernel_timer(
                MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
                callback,
            )
            .expect("the reclamation timer must register");
        })
        .map_err(|_| "failed to start the IRQ owner")?;
    wait_until(
        || gate.publisher_held() && worker.state() == ThreadState::Running,
        "receiver did not resume under the held IRQ claim",
    )?;
    assert!(!DONE.load(Ordering::Acquire));
    assert!(!gate.irq_reclaimed_in_task());
    gate.release_to_irq_return();
    wait_until(
        || DONE.load(Ordering::Acquire) && gate.irq_reclaimed_in_task(),
        "the IRQ or producer retained the registration after completion",
    )?;
    assert_eq!(SENT.load(Ordering::Acquire), 0);
    gate.finish_irq_return();
    assert_eq!(owner.join(), Ok(0));
    assert_eq!(worker.join(), Ok(0));
    wait_until(
        || SENT.load(Ordering::Acquire) == 4,
        "IRQ send did not return",
    )?;
    set_current_thread_affinity(old_affinity).unwrap();
    println!("task_stream_buffer: IRQ claim drained and released in task context OK");
    Ok(())
}

/// Cancelling a timer with its hard callback still in flight defers the
/// reclaim: the owned endpoint is released only after the callback exits and
/// strictly in task context, and its committed tail stays readable.
fn in_flight_close_and_reclaim() -> crate::TestResult {
    static CALLBACK_ACTIVE: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    static SEND_OUTCOME: AtomicI32 = AtomicI32::new(0);
    static DROPPED: AtomicBool = AtomicBool::new(false);
    static DROPPED_IN_TASK: AtomicBool = AtomicBool::new(false);
    static DROPPED_WHILE_ACTIVE: AtomicBool = AtomicBool::new(false);
    static TIMER_HANDLE: OnceLock<HardKernelTimerHandle> = OnceLock::new();
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    static FIRST_DISARMED: AtomicBool = AtomicBool::new(false);
    CALLBACK_ACTIVE.store(false, Ordering::Release);
    RELEASE.store(false, Ordering::Release);
    SEND_OUTCOME.store(0, Ordering::Release);
    DROPPED.store(false, Ordering::Release);
    DROPPED_IN_TASK.store(false, Ordering::Release);
    DROPPED_WHILE_ACTIVE.store(false, Ordering::Release);
    REGISTERED.store(false, Ordering::Release);
    FIRST_DISARMED.store(false, Ordering::Release);

    struct ReclaimWitness;
    impl Drop for ReclaimWitness {
        fn drop(&mut self) {
            DROPPED_IN_TASK.store(validate_blocking_context().is_ok(), Ordering::Release);
            DROPPED_WHILE_ACTIVE.store(CALLBACK_ACTIVE.load(Ordering::Acquire), Ordering::Release);
            DROPPED.store(true, Ordering::Release);
        }
    }

    let old_affinity = pin_current_to(0);
    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (producer, mut consumer) = stream.into_endpoints();
    let mut irq_producer = producer.into_irq_producer();
    let witness = ReclaimWitness;
    let callback = unsafe {
        // SAFETY: the gate has an independent monotonic limit even if the
        // cancelling CPU stalls. The owned endpoint and witness are
        // reclaimed by the timer's task-context completion path. The first
        // invocation only disarms, so the freezing stage cannot start before
        // the owner publishes the timer handle.
        HardKernelTimerCallback::new(Box::new(move |_| {
            let _owned = (&irq_producer, &witness);
            if !FIRST_DISARMED.swap(true, Ordering::AcqRel) {
                return HardKernelTimerAction::Disarm;
            }
            let limit = ax_monotonic_time() + Duration::from_secs(5);
            CALLBACK_ACTIVE.store(true, Ordering::Release);
            while !RELEASE.load(Ordering::Acquire) && ax_monotonic_time() < limit {
                spin_loop();
            }
            SEND_OUTCOME.store(
                encode_outcome(irq_producer.try_send(b"xy")),
                Ordering::Release,
            );
            CALLBACK_ACTIVE.store(false, Ordering::Release);
            HardKernelTimerAction::Complete
        }))
    };
    // The timer owner is another CPU: the spinning hard callback must not
    // block this task's cancel-and-close stage.
    let owner = ax_std::os::arceos::thread::builder(String::from("stream-timer-owner"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let handle = register_hard_restartable_kernel_timer(
                MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
                callback,
            )
            .expect("the in-flight timer must register");
            let _ = TIMER_HANDLE.set(handle);
            REGISTERED.store(true, Ordering::Release);
            // Arm the freezing stage strictly after the handle is published:
            // a freezing callback that preempts this CPU before the publish
            // would deadlock the stage below.
            while !FIRST_DISARMED.load(Ordering::Acquire) {
                thread::yield_now();
            }
            arm_hard_kernel_timer(
                handle,
                MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
            )
            .expect("the freezing stage must arm");
        })
        .map_err(|_| "failed to spawn the timer owner")?;
    wait_until(
        || REGISTERED.load(Ordering::Acquire),
        "the in-flight timer must register",
    )?;
    wait_until(
        || CALLBACK_ACTIVE.load(Ordering::Acquire),
        "the hard callback must enter its in-flight stage",
    )?;
    let handle = *TIMER_HANDLE
        .get()
        .expect("the timer handle must be published");
    assert_eq!(
        cancel_kernel_timer(handle.into()).map_err(|_| "cancel must reach the owner base")?,
        KernelTimerCancelOutcome::CancellationDeferred,
        "an in-flight hard callback must defer the cancellation"
    );
    assert!(
        !DROPPED.load(Ordering::Acquire),
        "the owned endpoint must not be reclaimed while the callback is in flight"
    );
    RELEASE.store(true, Ordering::Release);
    wait_until(
        || DROPPED.load(Ordering::Acquire),
        "the in-flight callback must be reclaimed after it exits",
    )?;
    assert_eq!(SEND_OUTCOME.load(Ordering::Acquire), 2);
    assert!(
        !DROPPED_WHILE_ACTIVE.load(Ordering::Acquire),
        "teardown must not run before the source is silent"
    );
    assert!(
        DROPPED_IN_TASK.load(Ordering::Acquire),
        "the final endpoint release must happen in task context"
    );
    assert_eq!(
        cancel_kernel_timer(handle.into())
            .map_err(|_| "the completed timer must stay inspectable")?,
        KernelTimerCancelOutcome::AlreadyCompleted
    );
    // The close does not withdraw committed bytes: the tail below the trigger
    // level stays readable, then the drained stream reports Closed.
    let mut out = [0u8; 8];
    assert_eq!(
        consumer
            .recv_timeout(&mut out, Duration::from_secs(2))
            .map_err(|_| "the committed tail must stay readable")?,
        2
    );
    assert_eq!(&out[..2], b"xy");
    assert!(matches!(
        consumer.recv_timeout(&mut out, Duration::from_secs(2)),
        Err(StreamRecvError::Closed)
    ));
    owner.join().map_err(|_| "timer owner must exit cleanly")?;
    set_current_thread_affinity(old_affinity).expect("test task affinity must be restored");
    println!("task_stream_buffer: in-flight close and reclaim OK");
    Ok(())
}
