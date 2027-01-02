//! Bounded byte stream buffer behavior on the real ArceOS runtime.
//!
//! The phases use real `Blocked` task states and stage gates to order empty
//! waits, below-trigger publications, multi-write trigger crossings and full
//! buffers; hard-IRQ production runs through real hard kernel timers.

mod irq;

use std::{
    string::String,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use ax_alloc::alloc_audit::AllocAuditWindow;
use ax_std::os::arceos::{
    sync::{
        IrqSendOutcome, StreamBuffer, StreamBufferError, StreamRecvError, StreamSendError,
        fail_next_park_timer_registration,
    },
    task::{
        sched::{CpuId, CpuSet, cpu_topology_len},
        thread::{
            TaskError, ThreadHandle, ThreadState,
            current::{current_thread_handle, current_thread_id, set_current_thread_affinity},
        },
    },
};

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
    close_before_commit()?;
    owner_is_fixed_after_wait()?;
    publish_registration_race()?;
    lost_doorbell_recovery()?;
    idle_wait_allocates_no_waiter_storage()?;
    rewait_after_timeout()?;
    irq::run()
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
    assert_eq!(
        StreamBuffer::new(usize::MAX, 1).err(),
        Some(StreamBufferError::NoMemory)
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
    assert_eq!(producer.try_send(b"x"), Err(StreamSendError::NoSpace));
    assert_eq!(
        producer.send_timeout(b"x", Duration::ZERO),
        Err(StreamSendError::Timeout)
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

/// Consume a previously signalled batch, then start a short receive on an
/// empty ring. Neither the stale signal nor the destination length may turn
/// the first two new bytes into a completed receive.
fn trigger_wait_two_sends() -> crate::TestResult {
    let stream = StreamBuffer::new(8, 4).unwrap();
    let probe = stream.probe();
    let (mut producer, mut consumer) = stream.into_endpoints();
    assert_eq!(producer.try_send(b"seed"), Ok(4));
    let mut previous = [0; 4];
    assert_eq!(consumer.try_recv(&mut previous), Ok(4));
    assert_eq!(&previous, b"seed");
    probe.before_register().arm();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-trigger-recv"))
        .spawn(move || {
            let mut out = [0; 2];
            assert_eq!(
                consumer.recv_timeout(&mut out, Duration::from_secs(3)),
                Ok(2)
            );
            assert_eq!(&out, b"ab");
            assert_eq!(consumer.recv_timeout(&mut out, Duration::ZERO), Ok(2));
            assert_eq!(&out, b"cd");
        })
        .map_err(|_| "failed to spawn the trigger receiver")?;
    wait_until(
        || probe.before_register().reached() && worker.state() == ThreadState::Blocked,
        "receiver did not reach the publication gate",
    )?;
    let parks = worker.park_count_for_test();
    assert_eq!(producer.try_send(b"ab"), Ok(2));
    probe.before_register().release();
    wait_until(
        || worker.park_count_for_test() > parks && worker.state() == ThreadState::Blocked,
        "short receive did not recheck the watermark after the stale notification",
    )?;
    let sent = Instant::now();
    assert_eq!(producer.try_send(b"cd"), Ok(2));
    assert_eq!(worker.join(), Ok(0));
    assert!(sent.elapsed() < Duration::from_secs(2));
    println!("task_stream_buffer: stale notification and short destination OK");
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
            // The first timer registration fails after publishing the waiter.
            // Retrying must block normally, with the original bytes intact.
            fail_next_park_timer_registration();
            assert_eq!(
                producer.send_timeout(b"abcdefg", Duration::from_secs(3)),
                Err(StreamSendError::Task(TaskError::TimerCapacity))
            );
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
    println!("task_stream_buffer: timed send rollback and oversized retry OK");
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

/// An unrelated event forces a re-registration, but must neither deliver a
/// short tail immediately nor shift the deadline by the time already spent.
fn deadline_returns_below_trigger_tail() -> crate::TestResult {
    let stream = StreamBuffer::new(8, 4).unwrap();
    let probe = stream.probe();
    let (mut producer, mut consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-tail-recv"))
        .spawn(move || {
            let mut out = [0; 8];
            let started = Instant::now();
            assert_eq!(
                consumer.recv_timeout(&mut out, Duration::from_secs(2)),
                Ok(2)
            );
            let elapsed = started.elapsed();
            assert_eq!(&out[..2], b"ab");
            assert!(
                elapsed >= Duration::from_millis(1900),
                "returned below trigger too soon"
            );
            assert!(
                elapsed < Duration::from_millis(2600),
                "rebased the caller's deadline"
            );
        })
        .map_err(|_| "failed to spawn the tail receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "tail receiver did not block",
    )?;
    let parks = worker.park_count_for_test();
    assert_eq!(producer.try_send(b"ab"), Ok(2));
    // Separate the original deadline from a wrongly rebased one by 900 ms.
    thread::sleep(Duration::from_millis(900));
    probe.notify_receiver();
    wait_until(
        || worker.park_count_for_test() > parks && worker.state() == ThreadState::Blocked,
        "unrelated notification did not result in a fresh wait",
    )?;
    assert_eq!(worker.join(), Ok(0));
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

/// Staged bytes must remain private if the peer closes before publication.
fn close_before_commit() -> crate::TestResult {
    let stream = StreamBuffer::new(5, 4).unwrap();
    let probe = stream.probe();
    let (mut producer, mut consumer) = stream.into_endpoints();
    probe.before_commit().arm();
    let writer = ax_std::os::arceos::thread::builder(String::from("stream-staged-send"))
        .spawn(move || {
            assert_eq!(producer.try_send(b"abcd"), Err(StreamSendError::Closed));
            assert_eq!(
                producer.send_timeout(b"x", Duration::ZERO),
                Err(StreamSendError::Closed)
            );
            let mut irq = producer.into_irq_producer();
            assert_eq!(irq.try_send(b"x"), IrqSendOutcome::Closed);
            assert_eq!(irq.try_send(b""), IrqSendOutcome::Sent(0));
        })
        .map_err(|_| "failed to spawn the staged writer")?;
    wait_until(
        || probe.before_commit().reached(),
        "writer did not stage a prefix",
    )?;
    assert_eq!(consumer.try_recv(&mut [0; 5]), Err(StreamRecvError::NoData));
    consumer.close();
    probe.before_commit().release();
    assert_eq!(writer.join(), Ok(0));
    assert_eq!(probe.wake_attempts(), 0);
    println!("task_stream_buffer: close before publication OK");
    Ok(())
}

fn owner_is_fixed_after_wait() -> crate::TestResult {
    let (mut producer, mut consumer) = StreamBuffer::new(4, 4).unwrap().into_endpoints();
    assert_eq!(
        consumer.recv_timeout(&mut [0; 1], Duration::from_millis(20)),
        Err(StreamRecvError::Timeout)
    );
    assert_eq!(producer.try_send(b"a"), Ok(1));
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-other-owner"))
        .spawn(move || {
            let mut first = [0; 1];
            assert_eq!(consumer.recv_timeout(&mut first, Duration::ZERO), Ok(1));
            assert_eq!(first, *b"a");
            assert_eq!(
                consumer.recv_timeout(&mut first, Duration::from_secs(1)),
                Err(StreamRecvError::Task(TaskError::InvalidConfiguration))
            );
        })
        .map_err(|_| "failed to spawn the replacement reader")?;
    assert_eq!(worker.join(), Ok(0));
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
    probe.before_register().arm();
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
        || probe.before_register().reached() && worker.state() == ThreadState::Blocked,
        "the receiver did not reach the publish window",
    )?;
    assert_eq!(
        producer
            .try_send(b"abcd")
            .map_err(|_| "send must succeed")?,
        4
    );
    let before = worker.park_count_for_test();
    probe.before_register().release();
    wait_until(
        || DONE.load(Ordering::Acquire),
        "the published bytes must complete the receive",
    )?;
    assert_eq!(
        worker.park_count_for_test(),
        before,
        "an already committed trigger crossing must cancel publication before blocking"
    );
    assert_eq!(worker.join(), Ok(0));
    println!("task_stream_buffer: publish/registration race OK");
    Ok(())
}

/// A failed direct wake must be retried without another write, close or
/// periodic receiver timer.
fn lost_doorbell_recovery() -> crate::TestResult {
    let old_affinity = pin_current_to(0);
    static DONE: AtomicBool = AtomicBool::new(false);
    DONE.store(false, Ordering::Release);

    let stream = StreamBuffer::new(8, 4).map_err(|_| "capacity 8 stream must construct")?;
    let probe = stream.probe();
    let (mut producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-lost-wake-recv"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let n = consumer
                .recv_timeout(&mut out, Duration::from_secs(3))
                .expect("the task worker must recover the published bytes");
            assert_eq!(n, 4);
            assert_eq!(&out[..4], b"abcd");
            DONE.store(true, Ordering::Release);
        })
        .map_err(|_| "failed to spawn the recovery receiver")?;
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "receiver did not block on the empty stream",
    )?;
    let parks = worker.park_count_for_test();
    probe.fail_next_data_wake();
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
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "recovery waited for the caller's deadline"
    );
    assert_eq!(probe.wake_attempts(), 1);
    assert_eq!(probe.direct_wakes(), 0);
    assert_eq!(
        worker.park_count_for_test(),
        parks,
        "the receiver must not poll for lost wakes"
    );
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    println!(
        "task_stream_buffer: lost doorbell recovery OK elapsed_us={}",
        elapsed.as_micros()
    );
    set_current_thread_affinity(old_affinity).unwrap();
    Ok(())
}

/// After warmup, an open idle stream must park once per deadline without
/// allocating or adding periodic receiver wakes as the interval grows.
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
    let (mut producer, consumer) = stream.into_endpoints();
    let worker = ax_std::os::arceos::thread::builder(String::from("stream-idle-alloc-recv"))
        .affinity(single_cpu(1))
        .spawn(move || {
            let mut consumer = consumer;
            let mut out = [0u8; 8];
            let owner = current_thread_handle().unwrap();
            let before = owner.park_count_for_test();
            // First blocking receive lazily initializes the fixed wait
            // registration and is excluded from the measured windows.
            assert!(matches!(
                consumer.recv_timeout(&mut out, WARMUP),
                Err(StreamRecvError::Timeout)
            ));
            let warm = owner.park_count_for_test();
            let short_window = AllocAuditWindow::enter();
            assert!(matches!(
                consumer.recv_timeout(&mut out, SHORT_WAIT),
                Err(StreamRecvError::Timeout)
            ));
            SHORT_ALLOCATIONS.store(short_window.finish(), Ordering::Release);
            let short = owner.park_count_for_test();
            let long_window = AllocAuditWindow::enter();
            assert!(matches!(
                consumer.recv_timeout(&mut out, LONG_WAIT),
                Err(StreamRecvError::Timeout)
            ));
            LONG_ALLOCATIONS.store(long_window.finish(), Ordering::Release);
            let long = owner.park_count_for_test();
            assert_eq!([warm - before, short - warm, long - short], [1, 1, 1]);
            println!(
                "task_stream_buffer: idle waits parks={} short_allocs={} long_allocs={}",
                long - before,
                SHORT_ALLOCATIONS.load(Ordering::Acquire),
                LONG_ALLOCATIONS.load(Ordering::Acquire)
            );
        })
        .map_err(|_| "failed to spawn the idle-wait receiver")?;
    wait_until(
        || {
            SHORT_ALLOCATIONS.load(Ordering::Acquire) != usize::MAX
                && LONG_ALLOCATIONS.load(Ordering::Acquire) != usize::MAX
        },
        "idle wait windows did not finish",
    )?;
    let reader = worker.id();
    assert_eq!(worker.join().map_err(|_| "receiver must exit cleanly")?, 0);
    // A weak upgrade can fail during a temporary reap claim even when a
    // leaked lease prevents removal. Require the registry to retire the ID.
    wait_until(
        || matches!(ThreadHandle::lookup(reader), Err(TaskError::StaleThreadId)),
        "writer still pins the exited reader",
    )?;
    assert_eq!(producer.try_send(b"x"), Err(StreamSendError::Closed));
    assert_eq!(
        SHORT_ALLOCATIONS.load(Ordering::Acquire),
        0,
        "idle waits must not allocate waiter storage"
    );
    assert_eq!(
        LONG_ALLOCATIONS.load(Ordering::Acquire),
        0,
        "longer idle waits must not allocate waiter storage"
    );
    set_current_thread_affinity(old_affinity).expect("test task affinity must be restored");
    Ok(())
}

/// Failed timer setup and timeout both withdraw the old park. A subsequent
/// receive must observe the next trigger crossing on its own generation.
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
    fail_next_park_timer_registration();
    assert_eq!(
        consumer.recv_timeout(&mut out, Duration::from_secs(2)),
        Err(StreamRecvError::Task(TaskError::TimerCapacity))
    );
    assert!(matches!(
        consumer.recv_timeout(&mut out, Duration::from_millis(150)),
        Err(StreamRecvError::Timeout)
    ));
    let started = Instant::now();
    GO.store(true, Ordering::Release);
    assert_eq!(
        consumer
            .recv_timeout(&mut out, Duration::from_secs(2))
            .map_err(|_| "the rewaited receive must observe the new bytes")?,
        4
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the new park must not sleep until expiry"
    );
    assert_eq!(&out[..4], b"abcd");
    assert_eq!(sender.join().map_err(|_| "sender must exit cleanly")?, 0);
    println!("task_stream_buffer: rewait after timer failure and timeout OK");
    Ok(())
}
