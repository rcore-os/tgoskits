use core::num::NonZeroU32;

use ax_std::{
    os::arceos::{
        api::time::ax_monotonic_time,
        task::thread::{ThreadHandle, ThreadId, ThreadState, current::current_thread_handle},
    },
    sync::{
        Arc, EventGroup, EventGroupError, EventMatch, MonotonicDeadline, Mutex, TaskNotification,
    },
    thread::{self, DeadlineFlags, DeadlinePolicy, JoinHandle, RtPriority, SchedulePolicy},
    time::Duration,
};

fn limit() -> MonotonicDeadline {
    MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_secs(2))
}

fn wait_until_blocked<T>(handle: &JoinHandle<T>) {
    let raw = handle.thread().id().as_u64().get();
    let worker =
        ThreadHandle::lookup(ThreadId::from_parts(raw as u32, (raw >> 32) as u32)).unwrap();
    let end = limit();
    while worker.state() != ThreadState::Blocked {
        assert!(ax_monotonic_time().as_nanos() < u128::from(end.as_nanos()));
        thread::yield_now();
    }
}

fn application_policy_changes() {
    thread::spawn(|| {
        let current = current_thread_handle().unwrap();
        let rr = SchedulePolicy::round_robin_with_quantum(RtPriority::new(42).unwrap(), 1_000_000)
            .unwrap();
        thread::set_current_policy(rr).unwrap();
        assert_eq!(current.base_policy(), rr);

        let deadline = SchedulePolicy::deadline(
            DeadlinePolicy::new(2_000_000, 10_000_000, 20_000_000, DeadlineFlags::NONE).unwrap(),
        );
        thread::set_current_policy(deadline).unwrap();
        assert_eq!(current.base_policy(), deadline);
    })
    .join()
    .unwrap();
}

fn expired_event_waiter_cannot_clear_bits() {
    use ax_std::os::arceos::{
        api::task::{AxCpuMask, ax_set_current_affinity},
        task::thread::current::current_thread_handle,
    };

    let current = current_thread_handle().unwrap();
    let original_affinity = current.affinity().unwrap();
    let original_policy = current.base_policy();
    ax_set_current_affinity(AxCpuMask::one_shot(0)).unwrap();

    let events = Arc::new(EventGroup::new(0));
    let target = events.clone();
    let mask = NonZeroU32::new(1).unwrap();
    let expiration = ax_monotonic_time() + Duration::from_millis(150);
    let deadline = MonotonicDeadline::from_duration(expiration);
    let worker = thread::spawn(move || {
        ax_set_current_affinity(AxCpuMask::one_shot(0)).unwrap();
        target.wait_bits(mask, EventMatch::Any, true, Some(deadline))
    });
    wait_until_blocked(&worker);

    // Let the deadline pass while this higher-priority task owns the only CPU
    // on which the waiter can run. Its timeout cleanup must still be pending.
    thread::set_current_policy(SchedulePolicy::fifo(RtPriority::new(99).unwrap())).unwrap();
    assert!(ax_monotonic_time() < expiration);
    while ax_monotonic_time() < expiration {
        core::hint::spin_loop();
    }
    events.set_bits(mask.get());

    assert!(matches!(
        worker.join().unwrap(),
        Err(EventGroupError::TimedOut)
    ));
    assert_eq!(
        events.clear_bits(mask.get()),
        mask.get(),
        "an expired waiter cannot clear the event"
    );
    thread::set_current_policy(original_policy).unwrap();
    current.set_affinity_and_wait(original_affinity).unwrap();
}

fn event_broadcast_and_clear() {
    let group = Arc::new(EventGroup::new(0));
    let mask = NonZeroU32::new(3).unwrap();
    let start = |mode| {
        let group = group.clone();
        let worker =
            thread::spawn(move || group.wait_bits(mask, mode, true, Some(limit())).unwrap());
        wait_until_blocked(&worker);
        worker
    };
    let all = start(EventMatch::All);
    let any = start(EventMatch::Any);
    group.set_bits(7);
    assert_eq!(all.join().unwrap(), 7);
    assert_eq!(any.join().unwrap(), 7);
    assert_eq!(group.clear_bits(u32::MAX), 4);
    assert!(matches!(
        group.wait_bits(
            mask,
            EventMatch::Any,
            false,
            Some(MonotonicDeadline::ORIGIN)
        ),
        Err(EventGroupError::TimedOut)
    ));
}

fn task_notifications() {
    let sender_slot = Arc::new(Mutex::new(None));
    let child_slot = sender_slot.clone();
    let child = thread::spawn(move || {
        let (mut receiver, sender) = TaskNotification::for_current().unwrap();
        // Both posts precede the first wait. They must coalesce, so the
        // second wait has to block until the parent sends again.
        sender.notify();
        sender.notify();
        *child_slot.lock() = Some(sender);
        receiver.wait().unwrap();
        receiver.wait().unwrap();
    });
    wait_until_blocked(&child);
    let sender = sender_slot.lock().take().unwrap();
    sender.notify();
    child.join().unwrap();
}

pub(super) fn run() {
    application_policy_changes();
    event_broadcast_and_clear();
    expired_event_waiter_cannot_clear_bits();
    task_notifications();
}
