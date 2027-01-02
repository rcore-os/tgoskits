//! IRQ-cell delivery and generation ownership independent of any device.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    task::{
        diagnostics::ParkWakeGate,
        sync::{
            WaitQueue, fail_next_park_timer_registration,
            irq::{
                IrqNotifyResult, IrqRegisterResult, IrqWaitCell, IrqWaitRegistration,
                IrqWorkerWaiter,
            },
        },
        thread::{
            TaskError, ThreadState, WakeResult,
            current::{
                CurrentParkDisposition, CurrentParkStart, begin_current_park, current_thread_handle,
            },
        },
        time::MonotonicDeadline,
    },
};

use super::{single_cpu_affinity, wait_for_probe};

pub(super) fn run(cpus: usize) {
    notification_during_park(cpus, false);
    notification_during_park(cpus, true);
    last_remote_wake(cpus);
}

fn notification_during_park(cpus: usize, abandon: bool) {
    let receiver = current_thread_handle().unwrap();
    let cell = Arc::new(IrqWaitCell::new());
    let registration = IrqWaitRegistration::new(receiver.wake_handle());
    assert_eq!(cell.notify(), IrqNotifyResult::Pending);
    assert!(matches!(
        cell.register(&registration),
        IrqRegisterResult::ConsumedPending
    ));
    let IrqRegisterResult::Registered(token) = cell.register(&registration) else {
        panic!("a consumed notification must leave the cell reusable");
    };
    let gate = ParkWakeGate::for_irq_notification(receiver.id());
    let prepared = Arc::new(AtomicBool::new(false));
    let ready = prepared.clone();
    let remote = cell.clone();
    let publisher = ax_std::os::arceos::thread::builder("irq-wake-before-park".into())
        .affinity(single_cpu_affinity(cpus, 1))
        .spawn(move || {
            wait_for_probe(&ready, "receiver did not prepare a park");
            // Prepublish an independent wake. The cell must recognize the
            // retained wake instead of leaving a retry or stale pending bit.
            assert_eq!(receiver.wake_handle().wake(), WakeResult::Notified);
            assert_eq!(remote.notify(), IrqNotifyResult::Notified);
        })
        .unwrap();
    let CurrentParkStart::Prepared(park) = begin_current_park().unwrap() else {
        panic!("unexpected wake before IRQ registration");
    };
    prepared.store(true, Ordering::Release);
    let started = Instant::now();
    while !gate.publisher_held() {
        assert!(started.elapsed() < Duration::from_secs(2));
        core::hint::spin_loop();
    }
    let drain = token.detach();
    assert!(!drain.is_quiescent());
    assert!(matches!(
        cell.register(&registration),
        IrqRegisterResult::Occupied
    ));
    if abandon {
        // A caller may drop both owners instead of synchronously draining.
        // The task worker must retain the pin across the notifier's borrow.
        drop(registration);
        drop(drain);
        assert!(!gate.irq_reclaimed_in_task());
        gate.release_publisher();
        assert_eq!(
            park.commit().unwrap().disposition(),
            CurrentParkDisposition::NotifiedBeforeBlock
        );
        assert_eq!(publisher.join(), Ok(0));
        let started = Instant::now();
        while !gate.irq_reclaimed_in_task() {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "abandoned pin was not reclaimed"
            );
            thread::yield_now();
        }
        return;
    }
    gate.release_publisher();
    assert_eq!(
        park.commit().unwrap().disposition(),
        CurrentParkDisposition::NotifiedBeforeBlock
    );
    assert_eq!(publisher.join(), Ok(0));
    assert!(drain.is_quiescent());
    assert!(matches!(
        cell.register(&registration),
        IrqRegisterResult::Occupied
    ));
    drain.finish();
    assert!(!cell.is_pending());
    let IrqRegisterResult::Registered(token) = cell.register(&registration) else {
        panic!("the completed notification must not reach a later generation");
    };
    drop(token);
    assert!(!cell.has_waiter_for_test());
    drop(registration);
    assert!(gate.irq_reclaimed_in_task());
}

fn last_remote_wake(cpus: usize) {
    let cell = Arc::new(IrqWaitCell::new());
    let event = cell.clone();
    let ready = Arc::new(AtomicBool::new(false));
    let armed = ready.clone();
    let worker = ax_std::os::arceos::thread::builder("irq-last-remote-wake".into())
        .affinity(single_cpu_affinity(cpus, 1))
        .spawn(move || {
            let deadline =
                |duration| MonotonicDeadline::from_duration(ax_monotonic_time() + duration);
            let owner = current_thread_handle().unwrap();
            let waiter = IrqWorkerWaiter::new(owner.wake_handle());
            let queue = WaitQueue::new();
            fail_next_park_timer_registration();
            assert_eq!(
                queue.try_wait_until_deadline(deadline(Duration::from_secs(3)), || false),
                Err(TaskError::TimerCapacity)
            );
            assert!(!queue.notify_one(), "failed queue wait retained a waiter");
            fail_next_park_timer_registration();
            assert_eq!(
                waiter.wait_until_deadline(&event, deadline(Duration::from_secs(3))),
                Err(TaskError::TimerCapacity)
            );
            assert!(!event.has_waiter_for_test());
            assert_eq!(
                waiter.wait_until_deadline(&event, deadline(Duration::from_millis(30))),
                Ok(true)
            );
            assert!(!event.has_waiter_for_test());
            let before = owner.park_count_for_test();
            armed.store(true, Ordering::Release);
            assert_eq!(
                waiter.wait_until_deadline(&event, deadline(Duration::from_secs(4))),
                Ok(false)
            );
            assert_eq!(owner.park_count_for_test() - before, 1);
            // The failed direct notification also left one coalesced hint.
            assert_eq!(
                waiter.wait_until_deadline(&event, deadline(Duration::ZERO)),
                Ok(false)
            );
            assert_eq!(
                waiter.wait_until_deadline(&event, deadline(Duration::ZERO)),
                Ok(true)
            );
        })
        .unwrap();
    let started = Instant::now();
    while !ready.load(Ordering::Acquire)
        || !cell.has_waiter_for_test()
        || worker.state() != ThreadState::Blocked
    {
        assert!(started.elapsed() < Duration::from_secs(2));
        thread::yield_now();
    }
    cell.fail_next_wake_for_test();
    let sent = Instant::now();
    assert_eq!(cell.notify(), IrqNotifyResult::Pending);
    assert_eq!(worker.join(), Ok(0));
    assert!(
        sent.elapsed() < Duration::from_secs(2),
        "activation depended on the original timeout"
    );
    std::println!("task_wait_queue_remote_wake: IRQ retry, deadline and quiescence OK");
}
