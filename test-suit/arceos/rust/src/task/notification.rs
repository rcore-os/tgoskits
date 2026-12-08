use std::{
    cell::Cell,
    hint::spin_loop,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_std::os::arceos::{
    api::{
        task::{AxCpuMask, ax_set_current_affinity},
        time::ax_monotonic_time,
    },
    modules::ax_hal::percpu::this_cpu_id,
    task::{
        runtime::task_runtime,
        sched::{CpuId, CpuSet, RtPriority, SchedulePolicy, cpu_topology_len},
        sync::{
            NotifyAction, NotifyOutcome, NotifySample, NotifyStatus, NotifyWait, NotifyWake,
            TaskNotification, TaskNotificationError, WaitQueueRegistration, WaitQueueWakeOutcome,
            wait_until_registered,
        },
        thread::{
            ThreadState, WakeResult,
            current::{
                CurrentParkDisposition, CurrentParkStart, begin_current_park, current_thread_handle,
            },
        },
        time::{
            MonotonicDeadline,
            hard_timer::{
                HardKernelTimerAction, HardKernelTimerCallback,
                register_hard_restartable_kernel_timer,
            },
            timer::{KernelTimerCancelOutcome, cancel_kernel_timer},
        },
    },
};
use ax_task::diagnostics::ParkWakeGate;

const TEST_LIMIT: Duration = Duration::from_secs(2);

pub fn run() -> crate::TestResult {
    sample_value_and_pending();
    let cpu = this_cpu_id();
    ax_set_current_affinity(AxCpuMask::one_shot(cpu))
        .map_err(|_| "could not pin notification producer")?;
    let mut affinity = CpuSet::empty(cpu_topology_len().unwrap());
    assert!(affinity.insert(CpuId::new(cpu as u32)));
    irq_delivery(affinity.clone(), true);
    irq_delivery(affinity, false);
    old_wake_does_not_notify_next_park();
    cancelled_park_does_not_pass_on_its_notification();
    soft_timeout_does_not_wake_next_park();
    Ok(())
}

fn sample_value_and_pending() {
    let current = current_thread_handle().unwrap();
    let slot = Arc::new(TaskNotification::new());
    let sender = slot.bind(&current).unwrap();
    let poll = |entry, exit| slot.wait(entry, exit, NotifyWait::Poll).unwrap();

    assert_eq!(
        sender.notify(NotifyAction::NoAction).unwrap().status,
        NotifyStatus::Accepted(NotifyWake::NoLocalPreemption)
    );
    assert_eq!(
        sender.notify(NotifyAction::SetIfNotPending(42)),
        Ok(NotifyOutcome {
            previous_value: 0,
            status: NotifyStatus::WouldOverwrite
        })
    );
    assert_eq!(
        poll(0, 0),
        NotifySample {
            pending: true,
            value: 0
        }
    );

    sender.notify(NotifyAction::Overwrite(0x0e)).unwrap();
    assert_eq!(
        poll(0x08, 0x04),
        NotifySample {
            pending: true,
            value: 0x0e
        }
    );
    assert_eq!(
        poll(0x08, 0x02),
        NotifySample {
            pending: false,
            value: 0x0a
        }
    );
    let deadline = MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(4));
    assert_eq!(
        slot.wait(0x08, 0x02, NotifyWait::Until(deadline)),
        Ok(NotifySample {
            pending: false,
            value: 0x02
        })
    );
    assert!(ax_monotonic_time().as_nanos() >= u128::from(deadline.as_nanos()));
    assert_eq!(slot.clear_value(u32::MAX), Ok(0x02));

    sender.notify(NotifyAction::Overwrite(u32::MAX)).unwrap();
    assert_eq!(
        sender
            .notify(NotifyAction::Increment)
            .unwrap()
            .previous_value,
        u32::MAX
    );
    assert_eq!(
        poll(0, 0),
        NotifySample {
            pending: true,
            value: 0
        }
    );
    sender.notify(NotifyAction::Increment).unwrap();
    sender.notify(NotifyAction::Increment).unwrap();
    assert_eq!(slot.take(false, NotifyWait::Poll), Ok(2));
    assert_eq!(
        poll(0, 0),
        NotifySample {
            pending: false,
            value: 1
        }
    );
    assert_eq!(slot.take(true, NotifyWait::Poll), Ok(1));
    assert_eq!(slot.take(true, NotifyWait::Poll), Ok(0));
    slot.close().unwrap();
    assert_eq!(
        sender.notify(NotifyAction::NoAction),
        Err(TaskNotificationError::Closed)
    );
}

fn irq_delivery(affinity: CpuSet, higher_priority: bool) {
    // Both participants are pinned to the producer CPU. An equal-priority wake
    // must not produce the strict-priority hint even when Fair requests a switch.
    let parent = current_thread_handle().unwrap();
    let original_policy = parent.base_policy();
    parent.set_policy(SchedulePolicy::default()).unwrap();
    let policy = if higher_priority {
        SchedulePolicy::fifo(RtPriority::new(20).unwrap())
    } else {
        SchedulePolicy::default()
    };
    let slot = Arc::new(TaskNotification::new());
    let ran = Arc::new(AtomicBool::new(false));
    let child_slot = Arc::clone(&slot);
    let child_ran = Arc::clone(&ran);
    let staged = ax_std::os::arceos::thread::builder("value-notify-irq".into())
        .policy(policy)
        .affinity(affinity)
        .prepare(move || {
            if higher_priority {
                // A real wake with a zero count must terminate the operation.
                assert_eq!(child_slot.take(true, NotifyWait::Forever), Ok(0));
            } else {
                // The IRQ clears pending before returning. The wait must still
                // complete this generation without reporting pending or reparking.
                assert_eq!(
                    child_slot.wait(0, 0, NotifyWait::Forever),
                    Ok(NotifySample {
                        pending: false,
                        value: 42
                    })
                );
            }
            child_slot.close().unwrap();
            child_ran.store(true, Ordering::Release);
        })
        .unwrap()
        .stage()
        .unwrap();
    let sender = Arc::new(slot.bind(&staged.thread_handle()).unwrap());
    let receiver = staged.activate();

    let start = Instant::now();
    while receiver.state() != ThreadState::Blocked {
        assert!(start.elapsed() < TEST_LIMIT, "receiver did not park");
        thread::yield_now();
    }

    const EXPECTED: u8 = 0b111;
    let flags = Arc::new(AtomicU8::new(0));
    let irq_flags = Arc::clone(&flags);
    let irq_sender = Arc::clone(&sender);
    // SAFETY: the callback only borrows preallocated state and uses IRQ-save
    // slot transactions and a scheduler-owned wake. Disarm retains its owned
    // references; the timer is cancelled in task context before they are freed.
    let callback = unsafe {
        HardKernelTimerCallback::new(Box::new(move |_| {
            let mut seen = u8::from(task_runtime::in_hard_irq());
            let action = if higher_priority {
                NotifyAction::NoAction
            } else {
                NotifyAction::Overwrite(42)
            };
            let expected_wake = if higher_priority {
                NotifyWake::HigherLocalPriority
            } else {
                NotifyWake::NoLocalPreemption
            };
            if irq_sender.notify(action)
                == Ok(NotifyOutcome {
                    previous_value: 0,
                    status: NotifyStatus::Accepted(expected_wake),
                })
            {
                seen |= 0b010;
            }
            let expected_value = if higher_priority { 0 } else { 42 };
            if irq_sender.notify(NotifyAction::NoAction)
                == Ok(NotifyOutcome {
                    previous_value: expected_value,
                    status: NotifyStatus::Accepted(NotifyWake::NoLocalPreemption),
                })
                && (higher_priority || slot.clear_state() == Ok(true))
            {
                seen |= 0b100;
            }
            irq_flags.store(seen, Ordering::Release);
            HardKernelTimerAction::Disarm
        }))
    };
    let timer = register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(2)),
        callback,
    )
    .unwrap();

    let start = Instant::now();
    while !ran.load(Ordering::Acquire) {
        assert!(
            start.elapsed() < TEST_LIMIT,
            "IRQ did not resume the receiver"
        );
        if higher_priority {
            spin_loop();
        } else {
            thread::yield_now();
        }
    }
    assert_eq!(flags.load(Ordering::Acquire), EXPECTED);
    assert_eq!(
        cancel_kernel_timer(timer.into()),
        Ok(KernelTimerCancelOutcome::Cancelled)
    );
    assert_eq!(receiver.join(), Ok(0));
    assert_eq!(
        sender.notify(NotifyAction::Increment),
        Err(TaskNotificationError::Closed)
    );
    parent.set_policy(original_policy).unwrap();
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

    let slot = Arc::new(TaskNotification::new());
    let sender = slot.bind(&receiver).unwrap();
    let gate = Arc::new(ParkWakeGate::for_notification(receiver.id()));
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
            assert_eq!(
                sender.notify(NotifyAction::Overwrite(42)).unwrap().status,
                NotifyStatus::Accepted(NotifyWake::NoLocalPreemption)
            );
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

    assert_eq!(
        slot.wait(0, 0, NotifyWait::Forever),
        Ok(NotifySample {
            value: 42,
            pending: true
        })
    );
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
    slot.close().unwrap();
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
