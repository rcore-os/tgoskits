//! Bounded byte stream buffer behavior on the real ArceOS runtime.
//!
//! The phases use real `Blocked` task states and stage gates to order empty
//! waits, below-trigger publications, multi-write trigger crossings and full
//! buffers; hard-IRQ production runs through real hard kernel timers.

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

use ax_alloc::alloc_audit::{AllocAuditScope, AllocAuditWindow};
use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    sync::{
        IrqSendOutcome, StreamBuffer, StreamBufferError, StreamRecvError, StreamSendError,
        irq::IrqNotifyResult,
    },
    task::{
        sched::{CpuId, CpuSet, cpu_topology_len},
        thread::{
            TaskError, ThreadHandle, ThreadState,
            current::{current_thread_id, set_current_thread_affinity, validate_blocking_context},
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

fn wait_until(mut condition: impl FnMut() -> bool, message: &'static str) -> crate::TestResult {
    let started = Instant::now();
    while !condition() {
        if started.elapsed() >= Duration::from_secs(5) {
            return Err(message);
        }
        thread::yield_now();
    }
    Ok(())
}

fn single_cpu(cpu: u32) -> CpuSet {
    let mut set = CpuSet::empty(cpu_topology_len().expect("CPU topology must be published"));
    assert!(
        set.insert(CpuId::new(cpu)),
        "CPU {cpu} must be in the topology"
    );
    set
}

fn pin_current_to(cpu: u32) -> CpuSet {
    let current = current_thread_id().expect("test runs in a scheduler task");
    let old = ThreadHandle::lookup(current)
        .and_then(|thread| thread.affinity())
        .expect("current affinity must be available");
    set_current_thread_affinity(single_cpu(cpu)).expect("test task must stay on its CPU");
    old
}

pub fn run() -> crate::TestResult {
    invalid_construction()?;
    wrap_partial_accept()?;
    entry_read_below_trigger()?;
    trigger_wait_two_sends()?;
    send_request_larger_than_capacity()?;
    deadline_partial_accept_without_rebase()?;
    deadline_returns_below_trigger_tail()?;
    close_tail_and_termination()?;
    hard_irq_two_phase_wake()?;
    irq_full_outcome()?;
    irq_busy_outcome()?;
    publish_registration_race()?;
    lost_doorbell_recovery()?;
    idle_wait_allocates_no_waiter_storage()?;
    rewait_after_timeout()?;
    blocking_entries_reject_hard_irq_context()?;
    retire_outlives_in_flight_notifier()?;
    in_flight_close_and_reclaim()?;
    Ok(())
}

/// Invalid capacity or trigger requests are rejected without publishing
/// endpoints.
fn invalid_construction() -> crate::TestResult {
    assert_eq!(
        StreamBuffer::new(0, 1).map(|_| ()).unwrap_err(),
        StreamBufferError::ZeroCapacity
    );
    assert_eq!(
        StreamBuffer::new(5, 0).map(|_| ()).unwrap_err(),
        StreamBufferError::InvalidTriggerLevel {
            capacity: 5,
            trigger_level: 0
        }
    );
    assert_eq!(
        StreamBuffer::new(5, 6).map(|_| ()).unwrap_err(),
        StreamBufferError::InvalidTriggerLevel {
            capacity: 5,
            trigger_level: 6
        }
    );
    println!("task_stream_buffer: invalid construction OK");
    Ok(())
}

/// A wrapped write position accepts only the free prefix and preserves FIFO
/// byte order across the wrap.
fn wrap_partial_accept() -> crate::TestResult {
    let stream = StreamBuffer::new(5, 4).map_err(|_| "capacity 5 stream must construct")?;
    let (mut producer, mut consumer) = stream.into_endpoints();
    assert_eq!(
        producer
            .try_send(b"abcd")
            .map_err(|_| "send must succeed")?,
        4
    );
    let mut out = [0u8; 8];
    assert_eq!(
        consumer
            .try_recv(&mut out[..3])
            .map_err(|_| "receive must succeed")?,
        3
    );
    assert_eq!(&out[..3], b"abc");
    // Four free bytes remain at the wrapped write position: the non-blocking
    // send accepts `efgh` and leaves `i` with the caller.
    assert_eq!(
        producer
            .try_send(b"efghi")
            .map_err(|_| "send must succeed")?,
        4
    );
    assert_eq!(
        consumer
            .try_recv(&mut out)
            .map_err(|_| "receive must succeed")?,
        5
    );
    assert_eq!(&out[..5], b"defgh");
    assert!(matches!(
        consumer.try_recv(&mut out),
        Err(StreamRecvError::NoData)
    ));
    // Empty input and empty output complete zero bytes without state change.
    assert_eq!(
        producer
            .try_send(b"")
            .map_err(|_| "empty send must succeed")?,
        0
    );
    assert_eq!(
        consumer
            .try_recv(&mut [])
            .map_err(|_| "empty receive must succeed")?,
        0
    );
    println!("task_stream_buffer: wrap and partial accept OK");
    Ok(())
}

/// A receive that enters on visible bytes copies them immediately, even below
/// the trigger level.
fn entry_read_below_trigger() -> crate::TestResult {
    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (mut producer, mut consumer) = stream.into_endpoints();
    assert_eq!(
        producer.try_send(b"ab").map_err(|_| "send must succeed")?,
        2
    );
    let mut out = [0u8; 8];
    assert_eq!(
        consumer
            .recv_timeout(&mut out, Duration::ZERO)
            .map_err(|_| "entry read must succeed")?,
        2
    );
    assert_eq!(&out[..2], b"ab");
    println!("task_stream_buffer: entry read below trigger OK");
    Ok(())
}

/// Two hard-free writes cross the trigger level exactly once: the first must
/// not complete the blocked receive, the second delivers both in order.
fn trigger_wait_two_sends() -> crate::TestResult {
    static DONE: AtomicBool = AtomicBool::new(false);
    DONE.store(false, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (mut producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-trigger-recv"))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(2))
                .expect("trigger crossing must complete the receive");
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"abcd");
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the trigger receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    assert_eq!(
        producer.try_send(b"ab").map_err(|_| "send must succeed")?,
        2
    );
    let limit = Instant::now() + Duration::from_millis(100);
    while Instant::now() < limit {
        assert!(
            !DONE.load(Ordering::Acquire),
            "a below-trigger write must not complete the receive"
        );
        thread::yield_now();
    }
    assert_eq!(
        producer.try_send(b"cd").map_err(|_| "send must succeed")?,
        2
    );
    wait_until(
        || DONE.load(Ordering::Acquire),
        "trigger crossing must wake the receiver",
    )?;
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    println!("task_stream_buffer: trigger wait two sends OK");
    Ok(())
}

/// A request larger than the capacity waits only for the whole capacity and is
/// then accepted as its leading prefix.
fn send_request_larger_than_capacity() -> crate::TestResult {
    static SENT: AtomicUsize = AtomicUsize::new(usize::MAX);
    SENT.store(usize::MAX, Ordering::Release);

    let stream = StreamBuffer::new(5, 5).map_err(|_| "capacity 5 stream must construct")?;
    let (producer, mut consumer) = stream.into_endpoints();
    let mut producer = producer;
    assert_eq!(
        producer
            .try_send(b"12345")
            .map_err(|_| "fill must succeed")?,
        5
    );
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-big-send"))
        .spawn(move || {
            let n = producer
                .send_timeout(b"abcdefg", Duration::from_secs(3))
                .expect("a free capacity must satisfy the request");
            SENT.store(n, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the oversized writer")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "writer did not block on the full stream",
    )?;
    let mut out = [0u8; 16];
    assert_eq!(
        consumer
            .try_recv(&mut out)
            .map_err(|_| "receive must succeed")?,
        5
    );
    assert_eq!(&out[..5], b"12345");
    wait_until(
        || SENT.load(Ordering::Acquire) != usize::MAX,
        "writer must accept its prefix once the capacity is free",
    )?;
    assert_eq!(SENT.load(Ordering::Acquire), 5);
    assert_eq!(worker.join().map_err(|_| "writer must exit cleanly")?, 0);
    // Exactly the first five request bytes were committed; `fg` stayed with
    // the caller. The writer endpoint left with the task, so the drained
    // stream reports Closed.
    assert_eq!(
        consumer
            .try_recv(&mut out)
            .map_err(|_| "receive must succeed")?,
        5
    );
    assert_eq!(&out[..5], b"abcde");
    assert!(matches!(
        consumer.try_recv(&mut out),
        Err(StreamRecvError::Closed)
    ));
    println!("task_stream_buffer: oversized send OK");
    Ok(())
}

/// The deadline accepts the writable prefix, and repeated writer wakes never
/// rebase that deadline.
fn deadline_partial_accept_without_rebase() -> crate::TestResult {
    static RESULT: AtomicUsize = AtomicUsize::new(usize::MAX);
    static ELAPSED_MS: AtomicU64 = AtomicU64::new(u64::MAX);
    RESULT.store(usize::MAX, Ordering::Release);
    ELAPSED_MS.store(u64::MAX, Ordering::Release);

    let stream = StreamBuffer::new(5, 1).map_err(|_| "capacity 5 stream must construct")?;
    let (producer, mut consumer) = stream.into_endpoints();
    let mut producer = producer;
    assert_eq!(
        producer
            .try_send(b"12345")
            .map_err(|_| "fill must succeed")?,
        5
    );
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-deadline-send"))
        .spawn(move || {
            let started = Instant::now();
            let outcome = producer.send_timeout(b"xyz", Duration::from_millis(2000));
            // Publish the elapsed time before the result: the result is the
            // completion signal, so its observer must already see the timing.
            ELAPSED_MS.store(started.elapsed().as_millis() as u64, Ordering::Release);
            match outcome {
                Ok(n) => RESULT.store(n, Ordering::Release),
                Err(_) => RESULT.store(usize::MAX, Ordering::Release),
            }
        })
        .map_err(|_| "failed to spawn the timed writer")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "writer did not block on the full stream",
    )?;
    // Free one byte at a time: each release wakes the writer, but one free
    // byte cannot hold the three-byte request, so it must rewait on the
    // original deadline.
    let mut one = [0u8; 1];
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        consumer
            .try_recv(&mut one)
            .map_err(|_| "receive must succeed")?,
        1
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        consumer
            .try_recv(&mut one)
            .map_err(|_| "receive must succeed")?,
        1
    );
    wait_until(
        || RESULT.load(Ordering::Acquire) != usize::MAX,
        "writer must complete at its deadline",
    )?;
    assert_eq!(RESULT.load(Ordering::Acquire), 2);
    assert!(
        ELAPSED_MS.load(Ordering::Acquire) < 2400,
        "writer wakes must not rebase the deadline"
    );
    assert_eq!(worker.join().map_err(|_| "writer must exit cleanly")?, 0);
    // The two freed bytes plus `xy` remain; `z` stayed with the caller.
    let mut out = [0u8; 8];
    assert_eq!(
        consumer
            .try_recv(&mut out)
            .map_err(|_| "receive must succeed")?,
        5
    );
    assert_eq!(&out[..5], b"345xy");
    println!("task_stream_buffer: deadline prefix without rebase OK");
    Ok(())
}

/// A receive that waits on the empty buffer still returns below-trigger bytes
/// at its deadline instead of discarding them or reporting a timeout.
fn deadline_returns_below_trigger_tail() -> crate::TestResult {
    static RESULT: AtomicUsize = AtomicUsize::new(usize::MAX);
    static ELAPSED_MS: AtomicU64 = AtomicU64::new(u64::MAX);
    RESULT.store(usize::MAX, Ordering::Release);
    ELAPSED_MS.store(u64::MAX, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (mut producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-tail-recv"))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let started = Instant::now();
            match consumer.recv_timeout(&mut out, Duration::from_millis(500)) {
                Ok(n) => RESULT.store(n, Ordering::Release),
                Err(_) => RESULT.store(usize::MAX, Ordering::Release),
            }
            ELAPSED_MS.store(started.elapsed().as_millis() as u64, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the tail receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    // Below the trigger level no doorbell is sent: the receive must keep
    // waiting and only surface the bytes at its deadline.
    assert_eq!(
        producer.try_send(b"ab").map_err(|_| "send must succeed")?,
        2
    );
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    assert_eq!(RESULT.load(Ordering::Acquire), 2);
    assert!(
        ELAPSED_MS.load(Ordering::Acquire) >= 300,
        "a below-trigger publication must not complete the receive early"
    );
    println!("task_stream_buffer: deadline below-trigger tail OK");
    Ok(())
}

/// A producer close keeps the below-trigger tail readable and then reports
/// closed; a consumer close rejects new bytes and releases a blocked writer.
fn close_tail_and_termination() -> crate::TestResult {
    static DONE: AtomicBool = AtomicBool::new(false);
    DONE.store(false, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (mut producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-close-recv"))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(2))
                .expect("the close must deliver the below-trigger tail");
            assert_eq!(n, 2);
            assert_eq!(&out[..2], b"ab");
            let started = Instant::now();
            match consumer.recv_timeout(&mut out, Duration::from_secs(2)) {
                Err(StreamRecvError::Closed) => {}
                other => panic!("a drained closed stream must report Closed, got {other:?}"),
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "a drained closed stream must not wait for a deadline"
            );
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the close receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    assert_eq!(
        producer.try_send(b"ab").map_err(|_| "send must succeed")?,
        2
    );
    producer.close();
    wait_until(
        || DONE.load(Ordering::Acquire),
        "the producer close must complete the receive",
    )?;
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);

    static WRITER_DONE: AtomicBool = AtomicBool::new(false);
    WRITER_DONE.store(false, Ordering::Release);
    let stream = StreamBuffer::new(4, 1).map_err(|_| "capacity 4 stream must construct")?;
    let (producer, consumer) = stream.into_endpoints();
    let mut producer = producer;
    assert_eq!(
        producer
            .try_send(b"1234")
            .map_err(|_| "fill must succeed")?,
        4
    );
    let writer = ax_std::os::arceos::thread::builder(String::from("stream-close-send"))
        .spawn(move || {
            match producer.send_timeout(b"x", Duration::from_secs(2)) {
                Err(StreamSendError::Closed) => {}
                other => panic!("a consumer close must reject new bytes, got {other:?}"),
            }
            WRITER_DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the blocked writer")?;
    wait_until(
        || writer.state() == ThreadState::Blocked,
        "writer did not block on the full stream",
    )?;
    consumer.close();
    wait_until(
        || WRITER_DONE.load(Ordering::Acquire),
        "the consumer close must release the writer",
    )?;
    assert_eq!(writer.join().map_err(|_| "writer must exit cleanly")?, 0);
    println!("task_stream_buffer: close tail and termination OK");
    Ok(())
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
    // Isolate the direct-wake path from the bounded recheck fallback: the
    // receiver parks only until its deadline, and the fallback is verified
    // separately by the lost-doorbell recovery case with it enabled.
    probe.disable_recheck_fallback();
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
                irq_producer.try_send(b"cd")
            };
            IRQ_ALLOCATIONS.fetch_add(scope.finish(), Ordering::AcqRel);
            let slot = if phase == 0 { &OUTCOME_0 } else { &OUTCOME_1 };
            slot.store(encode_outcome(outcome), Ordering::Release);
            HardKernelTimerAction::Disarm
        }))
    };
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-irq-recv"))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let started = Instant::now();
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(3))
                .expect("the crossing hard-IRQ write must complete the receive");
            // Publish the timing before the completion signal.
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
        probe.data_doorbell_rings(),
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
    // The crossing write rings exactly one doorbell whose direct wake removed
    // and woke the registered receiver; this isolates the direct-wake path
    // from the bounded recheck fallback and from any close notification.
    assert_eq!(probe.data_doorbell_rings(), 1);
    assert_eq!(
        probe.last_data_doorbell_result(),
        Some(IrqNotifyResult::Notified)
    );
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
    println!("task_stream_buffer: hard IRQ two-phase wake OK");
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
            let hold = probe.hold_state();
            HOLDING.store(true, Ordering::Release);
            while !RELEASE.load(Ordering::Acquire) {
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
                HardKernelTimerAction::Rearm(MonotonicDeadline::from_duration(
                    ax_monotonic_time() + Duration::from_millis(50),
                ))
            } else {
                RETRY_OUTCOME.store(encode_outcome(outcome), Ordering::Release);
                HardKernelTimerAction::Complete
            }
        }))
    };
    let _timer = register_hard_restartable_kernel_timer(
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
    wait_until(
        || RETRY_OUTCOME.load(Ordering::Acquire) != 0,
        "the retried hard-IRQ attempt must run",
    )?;
    assert_eq!(RETRY_OUTCOME.load(Ordering::Acquire), 1);
    holder.join().map_err(|_| "lock holder must exit cleanly")?;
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

/// A publication that lands between the receiver's empty observation and its
/// park registration must still be delivered without another notification.
fn publish_registration_race() -> crate::TestResult {
    static DONE: AtomicBool = AtomicBool::new(false);
    DONE.store(false, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let probe = stream.probe();
    let (mut producer, consumer) = stream.into_endpoints();
    probe.arm_publish_window_gate();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-gated-recv"))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(3))
                .expect("published bytes must not be reported as a timeout");
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"abcd");
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the gated receiver")?;
    wait_until(
        || probe.publish_window_reached(),
        "the receiver did not reach the publish window",
    )?;
    assert_eq!(
        producer
            .try_send(b"abcd")
            .map_err(|_| "send must succeed")?,
        4
    );
    probe.release_publish_window_gate();
    wait_until(
        || DONE.load(Ordering::Acquire),
        "the published bytes must complete the receive",
    )?;
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    println!("task_stream_buffer: publish/registration race OK");
    Ok(())
}

/// A published write whose doorbell is lost with no further interrupt must
/// still surface at the bounded recheck point, not at the far deadline.
fn lost_doorbell_recovery() -> crate::TestResult {
    static DONE: AtomicBool = AtomicBool::new(false);
    DONE.store(false, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let probe = stream.probe();
    let (mut producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-lost-wake-recv"))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(3))
                .expect("the bounded recheck must recover the published bytes");
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"abcd");
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the recovery receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    probe.suppress_next_data_doorbell();
    let started = Instant::now();
    assert_eq!(
        producer
            .try_send(b"abcd")
            .map_err(|_| "send must succeed")?,
        4
    );
    wait_until(
        || DONE.load(Ordering::Acquire),
        "the receiver must recover without a doorbell",
    )?;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a lost direct wake must recover at the recheck point, not the deadline"
    );
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    println!("task_stream_buffer: lost doorbell recovery OK");
    Ok(())
}

/// Empty idle waits keep rechecking for lost doorbells without rebuilding
/// waiter storage: the number of heap allocations does not grow with the
/// duration spent waiting.
fn idle_wait_allocates_no_waiter_storage() -> crate::TestResult {
    const WARMUP: Duration = Duration::from_millis(30);
    const SHORT_WAIT: Duration = Duration::from_millis(80);
    const LONG_WAIT: Duration = Duration::from_millis(240);
    static SHORT_ALLOCATIONS: AtomicUsize = AtomicUsize::new(usize::MAX);
    static LONG_ALLOCATIONS: AtomicUsize = AtomicUsize::new(usize::MAX);
    SHORT_ALLOCATIONS.store(usize::MAX, Ordering::Release);
    LONG_ALLOCATIONS.store(usize::MAX, Ordering::Release);

    let old_affinity = pin_current_to(0);
    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    // Keep the producer endpoint alive on the test task so every empty wait
    // is an open, idle wait rather than a closed-stream completion.
    let (_producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-idle-alloc-recv"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            // First blocking receive lazily initializes the fixed wait
            // registration and is excluded from the measured windows.
            assert!(matches!(
                consumer.recv_timeout(&mut out, WARMUP),
                Err(StreamRecvError::Timeout)
            ));
            let short_window = AllocAuditWindow::enter();
            assert!(matches!(
                consumer.recv_timeout(&mut out, SHORT_WAIT),
                Err(StreamRecvError::Timeout)
            ));
            SHORT_ALLOCATIONS.store(short_window.finish(), Ordering::Release);
            let long_window = AllocAuditWindow::enter();
            assert!(matches!(
                consumer.recv_timeout(&mut out, LONG_WAIT),
                Err(StreamRecvError::Timeout)
            ));
            LONG_ALLOCATIONS.store(long_window.finish(), Ordering::Release);
        })
        .map_err(|_| "failed to spawn the idle-wait receiver")?;
    wait_until(
        || {
            SHORT_ALLOCATIONS.load(Ordering::Acquire) != usize::MAX
                && LONG_ALLOCATIONS.load(Ordering::Acquire) != usize::MAX
        },
        "idle wait windows did not finish",
    )?;
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    assert_eq!(
        SHORT_ALLOCATIONS.load(Ordering::Acquire),
        0,
        "idle rechecks must not allocate waiter storage"
    );
    assert_eq!(
        LONG_ALLOCATIONS.load(Ordering::Acquire),
        0,
        "longer idle waits must not add allocation per recheck"
    );
    set_current_thread_affinity(old_affinity).expect("test task affinity must be restored");
    println!("task_stream_buffer: idle wait allocation-free OK");
    Ok(())
}

/// A timed-out receive retires its registration: the next receive registers
/// fresh, waits for and observes only new publications.
fn rewait_after_timeout() -> crate::TestResult {
    static GO: AtomicBool = AtomicBool::new(false);
    GO.store(false, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let (producer, mut consumer) = stream.into_endpoints();
    let main_id = current_thread_id().expect("test runs in a scheduler task");
    let sender = ax_std::os::arceos::thread::builder(String::from("stream-rewait-send"))
        .spawn(move || {
            let mut producer = producer;
            while !GO.load(Ordering::Acquire) {
                thread::yield_now();
            }
            // Publish only while the rewaited receive is blocked, so the
            // bytes must cross the fresh registration's park.
            let limit = Instant::now() + Duration::from_secs(3);
            while ThreadHandle::lookup(main_id)
                .map(|thread| thread.state() != ThreadState::Blocked)
                .unwrap_or(true)
            {
                assert!(Instant::now() < limit, "the rewaited receive did not block");
                thread::yield_now();
            }
            assert_eq!(
                producer
                    .try_send(b"abcd")
                    .map_err(|_| "send must succeed")
                    .unwrap(),
                4
            );
        })
        .map_err(|_| "failed to spawn the rewait sender")?;
    let mut out = [0u8; 8];
    assert!(matches!(
        consumer.recv_timeout(&mut out, Duration::from_millis(150)),
        Err(StreamRecvError::Timeout)
    ));
    GO.store(true, Ordering::Release);
    assert_eq!(
        consumer
            .recv_timeout(&mut out, Duration::from_secs(2))
            .map_err(|_| "the rewaited receive must observe the new bytes")?,
        4
    );
    assert_eq!(&out[..4], b"abcd");
    assert_eq!(sender.join().map_err(|_| "sender must exit cleanly")?, 0);
    println!("task_stream_buffer: rewait after timeout OK");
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

/// A consumer teardown must keep its wait registration alive while a hard-IRQ
/// notifier still owns its cell-claimed reference: the retire blocks until the
/// in-flight notifier releases, so the node's final free stays in task context.
fn retire_outlives_in_flight_notifier() -> crate::TestResult {
    static GO: AtomicBool = AtomicBool::new(false);
    static DONE: AtomicBool = AtomicBool::new(false);
    GO.store(false, Ordering::Release);
    DONE.store(false, Ordering::Release);

    let old_affinity = pin_current_to(0);
    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let probe = stream.probe();
    // The receiver must stay registered continuously, or a periodic recheck
    // could detach its registration in the exact window the IRQ fires in and
    // the notification would only set the sticky pending bit.
    probe.disable_recheck_fallback();
    // Freeze the notifier after its final release publication and before its
    // own reference release: the hazard window the retire guard covers.
    probe.arm_notify_release_gate();
    let (producer, consumer) = stream.into_endpoints();
    let owner = ax_std::os::arceos::thread::builder(String::from("stream-retire-owner"))
        .affinity(single_cpu(1))
        .spawn(move || {
            // Trigger the IRQ only after the receiver is registered: an early
            // notification would only set the sticky pending bit and never
            // reach the claim path the gate freezes.
            while !GO.load(Ordering::Acquire) {
                thread::yield_now();
            }
            let mut irq_producer = producer.into_irq_producer();
            let callback = unsafe {
                // SAFETY: one bounded `try_send`; the owned endpoint is
                // reclaimed by the timer's task-context completion path.
                HardKernelTimerCallback::new(Box::new(move |_| {
                    let _outcome = irq_producer.try_send(b"abcd");
                    HardKernelTimerAction::Complete
                }))
            };
            register_hard_restartable_kernel_timer(
                MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(10)),
                callback,
            )
            .expect("the retire-probe timer must register");
        })
        .map_err(|_| "failed to spawn the retire-probe timer owner")?;
    // Pin the receiver off the timer-owner CPU: CPU 1 is frozen inside the
    // notifier release gate while this task must run its teardown.
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-retire-recv"))
        .affinity(single_cpu(2))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(3))
                .expect("the crossing hard-IRQ write must complete the receive");
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"abcd");
            // The explicit teardown runs while the notifier is frozen.
            drop(consumer);
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the retire-probe receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    GO.store(true, Ordering::Release);
    // Wait directly for the gate: reaching it proves the timer registered and
    // the notification claimed the waiter, so gating on registration state
    // would only add a dependency on the registering task's CPU.
    wait_until(
        || probe.notify_release_gate_reached(),
        "the notifier must reach its release gate",
    )?;
    // The observation comes from inside the retire wait loop itself: a
    // teardown without the wait cannot produce it. The notifier is frozen, so
    // the wait loop cannot finish before the release below.
    wait_until(
        || probe.consumer_retire_waited(),
        "the consumer teardown must await the outstanding notifier reference",
    )?;
    assert!(
        !probe.consumer_retire_finished(),
        "teardown must wait for the in-flight notifier's reference release"
    );
    assert!(
        !DONE.load(Ordering::Acquire),
        "the consumer task must not finish its teardown early"
    );
    probe.release_notify_gate();
    wait_until(
        || DONE.load(Ordering::Acquire) && probe.consumer_retire_finished(),
        "teardown must finish once the notifier releases its reference",
    )?;
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    owner.join().map_err(|_| "timer owner must exit cleanly")?;
    set_current_thread_affinity(old_affinity).expect("test task affinity must be restored");
    println!("task_stream_buffer: retire outlives in-flight notifier OK");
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
        // SAFETY: one bounded `try_send`, one atomic store and a test stage
        // gate bounded by the closing task. The owned endpoint and witness are
        // reclaimed by the timer's task-context completion path. The first
        // invocation only disarms, so the freezing stage cannot start before
        // the owner publishes the timer handle.
        HardKernelTimerCallback::new(Box::new(move |_| {
            let _owned = (&irq_producer, &witness);
            if !FIRST_DISARMED.swap(true, Ordering::AcqRel) {
                return HardKernelTimerAction::Disarm;
            }
            CALLBACK_ACTIVE.store(true, Ordering::Release);
            while !RELEASE.load(Ordering::Acquire) {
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
