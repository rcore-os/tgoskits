use std::{
    cell::Cell,
    hint::spin_loop,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    modules::ax_hal::percpu::this_cpu_id,
    task::{
        sched::{CpuId, CpuSet, SchedulePolicy, cpu_topology_len},
        sync::{WaitQueue, WaitQueueRegistration, WaitQueueWakeOutcome, wait_until_registered},
        thread::{
            ThreadState, WakeResult,
            current::{
                CurrentParkDisposition, CurrentParkStart, begin_current_park, current_thread_handle,
            },
        },
        time::MonotonicDeadline,
    },
};
use ax_task::diagnostics::ParkWakeGate;
const TEST_LIMIT: Duration = Duration::from_secs(2);
pub(super) fn run() {
    cancelled_park_does_not_pass_on_its_notification();
    old_wake_does_not_notify_next_park();
    soft_timeout_does_not_wake_next_park();
}
fn old_wake_does_not_notify_next_park() {
    let receiver = current_thread_handle().unwrap();
    let cpu_count = cpu_topology_len().unwrap();
    assert!(
        cpu_count >= 2,
        "the stale park wake test requires at least two CPUs"
    );
    let producer_cpu = (this_cpu_id() + 1) % cpu_count;
    let mut affinity = CpuSet::empty(cpu_count);
    assert!(affinity.insert(CpuId::new(producer_cpu as u32)));

    let slot = Arc::new(WaitQueue::new());
    let sender = Arc::clone(&slot);
    let gate = Arc::new(ParkWakeGate::for_wait_queue(receiver.id()));
    let producer_gate = Arc::clone(&gate);
    let publisher_returned = Arc::new(AtomicBool::new(false));
    let published = Arc::clone(&publisher_returned);
    let producer = ax_std::os::arceos::thread::builder("stale-notification-wake".into())
        .affinity(affinity)
        .spawn(move || {
            assert_eq!(this_cpu_id(), producer_cpu);
            let wake = receiver.wake_handle();
            spin_until(
                || producer_gate.receiver_registered(),
                "receiver did not prepare G",
            );
            // Prepublish an independent wake for G. It lets the receiver
            // complete on its rq fast path while notify holds the task lock.
            assert_eq!(wake.wake(), WakeResult::Notified);
            assert!(sender.notify_one());
            published.store(true, Ordering::Release);
            // This is the only wake intended for G+1. Wait for proof that
            // G+1 really blocked rather than accepting G's notification.
            spin_until(
                || receiver.state() == ThreadState::Blocked,
                "G+1 never blocked",
            );
            assert_eq!(wake.wake(), WakeResult::Notified);
        })
        .unwrap();

    slot.wait();
    let CurrentParkStart::Prepared(next) = begin_current_park().unwrap() else {
        panic!("receiver could not prepare G+1 before the old publication");
    };
    gate.release_publisher();
    spin_until(
        || publisher_returned.load(Ordering::Acquire),
        "old publisher did not return",
    );
    assert_eq!(
        next.commit().unwrap().disposition(),
        CurrentParkDisposition::BlockedAndResumed,
        "the old wake notified G+1 before it could block"
    );
    assert_eq!(producer.join(), Ok(0));
}

fn cancelled_park_does_not_pass_on_its_notification() {
    let ready = Cell::new(false);
    assert!(wait_until_registered(
        || ready.get(),
        || (),
        |_, token| {
            assert_eq!(token.notify(), WaitQueueWakeOutcome::Delivered);
            ready.set(true);
            WaitQueueRegistration::Retry(())
        },
    ));
    let CurrentParkStart::Prepared(next) = begin_current_park().unwrap() else {
        panic!("cancelled park's exact notification leaked to the next attempt");
    };
    next.cancel().unwrap();
}

fn soft_timeout_does_not_wake_next_park() {
    let cpus = cpu_topology_len().unwrap();
    assert!(
        cpus >= 3,
        "soft park wake probe needs a controller, timer CPU and destination"
    );
    let controller_cpu = this_cpu_id();
    let timer_cpu = (controller_cpu + 1) % cpus;
    let resumed_cpu = (controller_cpu + 2) % cpus;
    let pinned = |cpu| {
        let mut affinity = CpuSet::empty(cpus);
        assert!(affinity.insert(CpuId::new(cpu as u32)));
        affinity
    };

    let next_prepared = Arc::new(AtomicBool::new(false));
    let publisher_returned = Arc::new(AtomicBool::new(false));
    let prepared = Arc::clone(&next_prepared);
    let published = Arc::clone(&publisher_returned);
    let staged = ax_std::os::arceos::thread::builder("late-soft-park-timeout".into())
        .policy(SchedulePolicy::default())
        .affinity(pinned(timer_cpu))
        .prepare(move || {
            assert_eq!(this_cpu_id(), timer_cpu);
            let CurrentParkStart::Prepared(mut first) = begin_current_park().unwrap() else {
                panic!("could not prepare the original timed park");
            };
            first
                .arm_deadline(MonotonicDeadline::from_duration(
                    ax_monotonic_time() + Duration::from_millis(40),
                ))
                .unwrap();
            assert!(first.commit().unwrap().deadline_expired());
            assert_eq!(this_cpu_id(), resumed_cpu);
            let CurrentParkStart::Prepared(next) = begin_current_park().unwrap() else {
                panic!("could not prepare the replacement park after soft timeout completion");
            };
            prepared.store(true, Ordering::Release);
            spin_until(
                || published.load(Ordering::Acquire),
                "old timer wake did not return",
            );
            assert_eq!(
                next.commit().unwrap().disposition(),
                CurrentParkDisposition::BlockedAndResumed,
                "the old soft timeout notified the replacement park"
            );
        })
        .unwrap()
        .stage()
        .unwrap();
    let gate = ParkWakeGate::for_soft_deadline(staged.thread_handle().id());
    let receiver = staged.activate();
    let wake = receiver.wake_handle();

    spin_until(
        || gate.publisher_held(),
        "soft timer worker did not complete the original deadline",
    );
    assert_eq!(receiver.state(), ThreadState::Blocked);
    // The old timer is already unbound. Independently resume its receiver
    // on another CPU so it can publish the replacement park while we hold
    // the old worker at the scheduler call.
    receiver.set_affinity_and_wait(pinned(resumed_cpu)).unwrap();
    assert_eq!(wake.wake(), WakeResult::Notified);
    spin_until(
        || next_prepared.load(Ordering::Acquire),
        "receiver did not prepare the replacement park",
    );
    gate.release_publisher();
    spin_until(
        || gate.timer_publish_completed(),
        "soft timer did not publish its delayed wake",
    );
    publisher_returned.store(true, Ordering::Release);
    spin_until(
        || receiver.state() == ThreadState::Blocked,
        "replacement park did not block",
    );
    assert_eq!(wake.wake(), WakeResult::Notified);
    drop(wake);
    assert_eq!(receiver.join(), Ok(0));
}

fn spin_until(condition: impl Fn() -> bool, message: &str) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TEST_LIMIT, "{message}");
        spin_loop();
    }
}
