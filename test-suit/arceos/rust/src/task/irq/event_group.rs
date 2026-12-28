use std::{
    println,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    task::{
        sched::{CpuId, CpuSet, RtPriority, SchedulePolicy, cpu_topology_len},
        sync::{
            EventGroup, EventGroupError, EventGroupIrqError, EventGroupIrqQueue, WaitMode,
            WaitOrder,
        },
        thread::{TaskError, ThreadState, current},
        time::{
            MonotonicDeadline,
            hard_timer::{
                HardKernelTimerAction, HardKernelTimerCallback,
                register_hard_restartable_kernel_timer,
            },
        },
    },
    thread::builder,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(2);
const BIT0: u32 = 1 << 0;
const BIT1: u32 = 1 << 1;
const BIT2: u32 = 1 << 2;

fn cpu_mask(cpu: u32) -> CpuSet {
    let mut mask = CpuSet::empty(cpu_topology_len().unwrap());
    assert!(mask.insert(CpuId::new(cpu)));
    mask
}

fn wait_until(condition: impl Fn() -> bool, message: &str) {
    let started = ax_monotonic_time();
    while !condition() {
        assert!(ax_monotonic_time() - started < TEST_TIMEOUT, "{message}");
        thread::yield_now();
    }
}

fn deadline_after(duration: Duration) -> MonotonicDeadline {
    MonotonicDeadline::from_duration(ax_monotonic_time() + duration)
}

pub fn run() {
    let original_affinity = current::current_thread_handle()
        .unwrap()
        .affinity()
        .unwrap();
    test_collective_snapshot_broadcast_and_clear();
    test_dynamic_priority_broadcast_order();
    test_sync_bits_rendezvous_and_timeout();
    test_deferred_irq_queue_and_direct_irq_rejection();
    current::set_current_thread_affinity(original_affinity).unwrap();
    println!("task_irq: event group and deferred IRQ queue OK");
}

fn test_collective_snapshot_broadcast_and_clear() {
    let group = Arc::new(EventGroup::with_order(WaitOrder::Priority));
    assert_eq!(
        group.try_wait_bits(0, WaitMode::Any, false),
        Err(EventGroupError::InvalidBits)
    );
    assert_eq!(
        group.wait_bits_until(
            BIT0,
            WaitMode::Any,
            false,
            deadline_after(Duration::from_millis(10))
        ),
        Err(EventGroupError::TimedOut)
    );

    let obs_a = Arc::new(AtomicU32::new(0));
    let obs_b = Arc::new(AtomicU32::new(0));
    let obs_c = Arc::new(AtomicU32::new(0));
    let obs_d = Arc::new(AtomicU32::new(0));

    let spawn_waiter = |name, mask, mode, clear_on_exit, out: Arc<AtomicU32>| {
        let group = Arc::clone(&group);
        let task = builder(name)
            .spawn(move || {
                let seen = group
                    .wait_bits_until(mask, mode, clear_on_exit, deadline_after(TEST_TIMEOUT))
                    .unwrap();
                out.store(seen, Ordering::Release);
            })
            .unwrap();
        wait_until(
            || task.state() == ThreadState::Blocked,
            "event group waiter did not block",
        );
        task
    };

    // Waiters A & C both clear BIT0|BIT1 on exit, while B observes BIT1 without clearing.
    // All three must see the same pre-clear snapshot (BIT0 | BIT1), and D must remain blocked.
    let waiter_a = spawn_waiter(
        "eg-a".into(),
        BIT0 | BIT1,
        WaitMode::All,
        true,
        Arc::clone(&obs_a),
    );
    let waiter_b = spawn_waiter(
        "eg-b".into(),
        BIT1,
        WaitMode::Any,
        false,
        Arc::clone(&obs_b),
    );
    let waiter_c = spawn_waiter(
        "eg-c".into(),
        BIT0 | BIT1,
        WaitMode::All,
        true,
        Arc::clone(&obs_c),
    );
    let waiter_d = spawn_waiter(
        "eg-d".into(),
        BIT0 | BIT2,
        WaitMode::All,
        false,
        Arc::clone(&obs_d),
    );

    assert_eq!(group.set_bits(BIT0), Ok(BIT0));
    assert_eq!(obs_a.load(Ordering::Acquire), 0);
    assert_eq!(obs_b.load(Ordering::Acquire), 0);
    assert_eq!(obs_c.load(Ordering::Acquire), 0);
    assert_eq!(obs_d.load(Ordering::Acquire), 0);

    // Collective broadcast clears BIT0|BIT1 once after delivering pre-clear snapshot to A, B, and C.
    assert_eq!(group.set_bits(BIT1), Ok(0));
    assert_eq!(waiter_a.join().unwrap(), 0);
    assert_eq!(waiter_b.join().unwrap(), 0);
    assert_eq!(waiter_c.join().unwrap(), 0);
    assert_eq!(obs_a.load(Ordering::Acquire), BIT0 | BIT1);
    assert_eq!(obs_b.load(Ordering::Acquire), BIT0 | BIT1);
    assert_eq!(obs_c.load(Ordering::Acquire), BIT0 | BIT1);
    assert_eq!(group.get_bits(), 0);

    // Waiter D was not satisfied and must remain queued until BIT0|BIT2 are set.
    assert_eq!(obs_d.load(Ordering::Acquire), 0);
    assert_eq!(group.set_bits(BIT0 | BIT2), Ok(BIT0 | BIT2));
    assert_eq!(waiter_d.join().unwrap(), 0);
    assert_eq!(obs_d.load(Ordering::Acquire), BIT0 | BIT2);
    assert_eq!(group.clear_bits(BIT0 | BIT2), Ok(BIT0 | BIT2));
    assert_eq!(group.get_bits(), 0);
}

fn test_dynamic_priority_broadcast_order() {
    current::set_current_thread_affinity(cpu_mask(0)).unwrap();

    for (order, rekey, expected_first) in [
        (WaitOrder::Fifo, 0, 0),
        (WaitOrder::Priority, 0, 1),
        (WaitOrder::Priority, 80, 0),
        (WaitOrder::Priority, 60, 0),
        (WaitOrder::Priority, 20, 1),
    ] {
        let group = Arc::new(EventGroup::with_order(order));
        let first_woken = Arc::new(AtomicUsize::new(usize::MAX));
        let spawn = |id, policy| {
            let group = Arc::clone(&group);
            let first_woken = Arc::clone(&first_woken);
            let task = builder("eg-order".into())
                .affinity(cpu_mask(0))
                .policy(policy)
                .spawn(move || {
                    let bits = group.wait_bits(BIT0, WaitMode::Any, true).unwrap();
                    assert_eq!(bits, BIT0);
                    let _ = first_woken.compare_exchange(
                        usize::MAX,
                        id,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                })
                .unwrap();
            wait_until(
                || task.state() == ThreadState::Blocked,
                "ordered event waiter did not block",
            );
            task
        };

        let first = spawn(0, SchedulePolicy::default());
        let second = spawn(1, SchedulePolicy::round_robin(RtPriority::new(60).unwrap()));
        if rekey != 0 {
            first
                .set_policy(SchedulePolicy::fifo(RtPriority::new(90).unwrap()))
                .unwrap();
            first
                .set_policy(SchedulePolicy::fifo(RtPriority::new(rekey).unwrap()))
                .unwrap();
        }

        // Waiter 0 (Fair) vs Waiter 1 (RR 60) pinned to CPU 0: Priority broadcast
        // wakes the higher effective urgency waiter first.
        if order == WaitOrder::Fifo {
            // Give both equal FIFO priority so arrival-order wake determines who runs first.
            let fifo50 = SchedulePolicy::fifo(RtPriority::new(50).unwrap());
            first.set_policy(fifo50).unwrap();
            second.set_policy(fifo50).unwrap();
        }
        assert_eq!(group.set_bits(BIT0), Ok(0));
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(second.join().unwrap(), 0);
        assert_eq!(first_woken.load(Ordering::Acquire), expected_first);
    }
}

fn test_sync_bits_rendezvous_and_timeout() {
    let group = Arc::new(EventGroup::new());
    let all = BIT0 | BIT1 | BIT2;

    // Incomplete rendezvous sets caller's bit and times out.
    assert_eq!(
        group.sync_bits(BIT0, all, Some(deadline_after(Duration::from_millis(10)))),
        Err(EventGroupError::TimedOut)
    );
    assert_eq!(group.clear_bits(all), Ok(BIT0));

    // Three-task atomic rendezvous across 3 consecutive rounds.
    let mut workers = std::vec::Vec::new();
    for bit in [BIT0, BIT1, BIT2] {
        let group = Arc::clone(&group);
        workers.push(
            builder("eg-sync".into())
                .spawn(move || {
                    for _ in 0..3 {
                        let observed = group
                            .sync_bits(bit, all, Some(deadline_after(TEST_TIMEOUT)))
                            .unwrap();
                        assert_eq!(observed, all);
                    }
                })
                .unwrap(),
        );
    }
    for worker in workers {
        assert_eq!(worker.join().unwrap(), 0);
    }
    assert_eq!(group.get_bits(), 0);
}

fn test_deferred_irq_queue_and_direct_irq_rejection() {
    // Pin coordinator and service to CPU 0 so the local hard-timer ISR cannot
    // race the service thread on another CPU before testing deferred visibility
    // and bounded QueueFull backpressure.
    current::set_current_thread_affinity(cpu_mask(0)).unwrap();

    let group = Arc::new(EventGroup::with_order(WaitOrder::Priority));
    let irq_queue = Arc::new(EventGroupIrqQueue::new(Arc::clone(&group), 2).unwrap());

    let service_queue = Arc::clone(&irq_queue);
    let service = builder("eg-irq-service".into())
        .affinity(cpu_mask(0))
        .spawn(move || {
            service_queue.run_service().unwrap();
        })
        .unwrap();

    let waiter_group = Arc::clone(&group);
    let waiter = builder("eg-irq-waiter".into())
        .spawn(move || {
            let bits = waiter_group
                .wait_bits_until(
                    BIT0 | BIT1,
                    WaitMode::All,
                    true,
                    deadline_after(TEST_TIMEOUT),
                )
                .unwrap();
            assert_eq!(bits, BIT0 | BIT1);
        })
        .unwrap();

    wait_until(
        || service.state() == ThreadState::Blocked && waiter.state() == ThreadState::Blocked,
        "event group service or waiter did not block",
    );

    let irq_verified = Arc::new(AtomicBool::new(false));
    let cb_verified = Arc::clone(&irq_verified);
    let cb_group = Arc::clone(&group);
    let cb_queue = Arc::clone(&irq_queue);

    // SAFETY: The callback performs only bounded nonblocking ring-buffer pushes,
    // an atomic store, and context-rejection checks. Timer service reclaims
    // captured Arcs in task context.
    let callback = unsafe {
        HardKernelTimerCallback::new(std::boxed::Box::new(move |_| {
            let unsafe_ctx = EventGroupError::Task(TaskError::UnsafeContext);
            let direct_rejected = cb_group.set_bits(BIT0) == Err(unsafe_ctx)
                && cb_group.clear_bits(BIT0) == Err(unsafe_ctx)
                && cb_group.try_wait_bits(BIT0, WaitMode::Any, false) == Err(unsafe_ctx);
            let push_first = cb_queue.try_set_bits_from_isr(BIT0).is_ok();
            // Deferred contract: EventGroup bits must remain unchanged while still in ISR.
            let deferred_unchanged = cb_group.get_bits() == 0;
            let push_second = cb_queue.try_set_bits_from_isr(BIT1).is_ok();
            let full_rejected =
                cb_queue.try_set_bits_from_isr(BIT2) == Err(EventGroupIrqError::QueueFull);
            cb_verified.store(
                direct_rejected && push_first && deferred_unchanged && push_second && full_rejected,
                Ordering::Release,
            );
            HardKernelTimerAction::Complete
        }))
    };

    register_hard_restartable_kernel_timer(deadline_after(Duration::from_millis(5)), callback)
        .unwrap();

    assert_eq!(waiter.join().unwrap(), 0);
    assert!(
        irq_verified.load(Ordering::Acquire),
        "ISR deferred EventGroup contract failed"
    );
    assert_eq!(group.get_bits(), 0);

    // Enqueue one final update, close, verify post-close rejection, and confirm in-flight drain.
    irq_queue.try_set_bits_from_isr(BIT2).unwrap();
    irq_queue.close();
    assert_eq!(
        irq_queue.try_set_bits_from_isr(BIT0),
        Err(EventGroupIrqError::Closed)
    );
    assert_eq!(service.join().unwrap(), 0);
    assert_eq!(group.get_bits(), BIT2);
}
