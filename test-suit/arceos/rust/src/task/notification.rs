use std::{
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
            TaskNotification, TaskNotificationError,
        },
        thread::{ThreadState, current::current_thread_handle},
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
