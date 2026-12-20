use std::{
    println,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    task::{
        sync::{
            NotificationError, NotifyAction, TaskNotification, fail_next_park_timer_registration,
        },
        thread::ThreadState,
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

fn deadline_after(duration: Duration) -> MonotonicDeadline {
    MonotonicDeadline::from_duration(ax_monotonic_time() + duration)
}

fn wait_until(condition: impl Fn() -> bool, message: &str) {
    let started = ax_monotonic_time();
    while !condition() {
        assert!(ax_monotonic_time() - started < TEST_TIMEOUT, "{message}");
        thread::yield_now();
    }
}

pub fn run() {
    test_zero_value_pending_and_actions();
    test_counting_and_binary_take();
    test_waiter_busy_interruption_and_timer_failure_cleanup();
    test_hard_irq_notification_delivery();
    println!("task_wait_queue_remote_wake: task notification OK");
}

fn test_zero_value_pending_and_actions() {
    let notif = Arc::new(TaskNotification::new());
    assert!(!notif.is_pending());
    assert_eq!(notif.try_wait(0, 0), Ok(None));

    // Pending zero value must succeed with Ok(0), never TimedOut.
    assert_eq!(
        notif.notify(NotifyAction::SetValueWithOverwrite(0)),
        Ok(false)
    );
    assert!(notif.is_pending());
    assert_eq!(
        notif.notify(NotifyAction::SetValueWithoutOverwrite(7)),
        Err(NotificationError::AlreadyPending)
    );
    assert_eq!(
        notif.wait_until(u32::MAX, 0, deadline_after(Duration::from_millis(10))),
        Ok(0)
    );
    assert!(!notif.is_pending());

    // Timeout leaves stored bits intact (does not apply bits_to_clear_on_exit).
    assert_eq!(notif.notify(NotifyAction::SetBits(0b1100)), Ok(false));
    assert!(notif.clear_pending());
    assert_eq!(
        notif.wait_until(0b0100, 0b1000, deadline_after(Duration::from_millis(10))),
        Err(NotificationError::TimedOut)
    );
    // Entry clear cleared bit 2, while bit 3 survived because exit clear did not run on timeout.
    assert_eq!(notif.peek_value(), 0b1000);

    // Cross-thread wake with SetBits merges with preserved bit 3 and applies exit clear.
    let receiver_notif = Arc::clone(&notif);
    let receiver = builder("tn-bits-recv".into())
        .spawn(move || {
            let observed = receiver_notif
                .wait_until(0, 0b1001, deadline_after(TEST_TIMEOUT))
                .unwrap();
            assert_eq!(observed, 0b1011);
        })
        .unwrap();
    wait_until(
        || receiver.state() == ThreadState::Blocked,
        "notification receiver did not block",
    );
    assert_eq!(notif.notify(NotifyAction::SetBits(0b0011)), Ok(true));
    assert_eq!(receiver.join().unwrap(), 0);
    assert_eq!(notif.peek_value(), 0b0010);
    assert!(!notif.is_pending());
}

fn test_counting_and_binary_take() {
    let notif = Arc::new(TaskNotification::new());
    assert_eq!(notif.try_take(false), Ok(None));

    // NoAction with value 0 must not unblock a counting take.
    let taker_notif = Arc::clone(&notif);
    let taker = builder("tn-take".into())
        .spawn(move || {
            let first = taker_notif
                .take_until(false, deadline_after(TEST_TIMEOUT))
                .unwrap();
            assert_eq!(first, 1);
            assert_eq!(
                taker_notif.take_until(false, deadline_after(Duration::from_millis(10))),
                Err(NotificationError::TimedOut)
            );
        })
        .unwrap();
    wait_until(
        || taker.state() == ThreadState::Blocked,
        "counting take waiter did not block",
    );
    assert_eq!(notif.notify(NotifyAction::NoAction), Ok(true));
    thread::sleep(Duration::from_millis(5));
    assert_eq!(taker.state(), ThreadState::Blocked);
    assert_eq!(notif.notify(NotifyAction::Increment), Ok(true));
    assert_eq!(taker.join().unwrap(), 0);

    // Three increments: counting decrement then binary reset.
    for _ in 0..3 {
        assert_eq!(notif.notify(NotifyAction::Increment), Ok(false));
    }
    assert_eq!(notif.try_take(false), Ok(Some(3)));
    assert!(notif.is_pending());
    assert_eq!(notif.try_take(true), Ok(Some(2)));
    assert!(!notif.is_pending());
    assert_eq!(notif.peek_value(), 0);
}

fn test_waiter_busy_interruption_and_timer_failure_cleanup() {
    let notif = Arc::new(TaskNotification::new());
    let interrupted = Arc::new(AtomicBool::new(false));

    let first_notif = Arc::clone(&notif);
    let first_flag = Arc::clone(&interrupted);
    let first = builder("tn-first-waiter".into())
        .spawn(move || {
            assert_eq!(
                first_notif.wait_interruptible(0, 0, || first_flag.load(Ordering::Acquire)),
                Err(NotificationError::Interrupted)
            );
        })
        .unwrap();
    wait_until(
        || first.state() == ThreadState::Blocked,
        "first notification waiter did not block",
    );

    // Single-receiver invariant rejects a concurrent second waiter.
    assert_eq!(
        notif.wait_until(0, 0, deadline_after(Duration::from_millis(50))),
        Err(NotificationError::WaiterBusy)
    );

    interrupted.store(true, Ordering::Release);
    first.wake_handle().wake();
    assert_eq!(first.join().unwrap(), 0);

    // Park timer registration failure cleans up waiter_busy and queued registration.
    fail_next_park_timer_registration();
    let timer_err = notif.wait_until(0, 0, deadline_after(TEST_TIMEOUT));
    assert!(
        matches!(timer_err, Err(NotificationError::Task(_))),
        "injected timer failure must return Task error, got {timer_err:?}"
    );

    // Subsequent wait works cleanly after timer failure rollback.
    assert_eq!(
        notif.notify(NotifyAction::SetValueWithoutOverwrite(55)),
        Ok(false)
    );
    assert_eq!(notif.wait(0, 0), Ok(55));
}

fn test_hard_irq_notification_delivery() {
    use ax_std::os::arceos::task::{
        sched::{CpuId, CpuSet, cpu_topology_len},
        thread::current,
    };
    let original_affinity = current::current_thread_handle()
        .unwrap()
        .affinity()
        .unwrap();
    let mut cpu0 = CpuSet::empty(cpu_topology_len().unwrap());
    assert!(cpu0.insert(CpuId::new(0)));
    current::set_current_thread_affinity(cpu0.clone()).unwrap();

    let notif = Arc::new(TaskNotification::new());
    let receiver_notif = Arc::clone(&notif);
    let receiver = builder("tn-irq-recv".into())
        .affinity(cpu0)
        .spawn(move || {
            let value = receiver_notif
                .wait_until(0, u32::MAX, deadline_after(TEST_TIMEOUT))
                .unwrap();
            assert_eq!(value, 0xA5);
        })
        .unwrap();
    wait_until(
        || receiver.state() == ThreadState::Blocked,
        "IRQ notification receiver did not block",
    );

    let irq_ok = Arc::new(AtomicBool::new(false));
    let cb_ok = Arc::clone(&irq_ok);
    let cb_notif = Arc::clone(&notif);

    // SAFETY: TaskNotification::notify performs zero heap allocations, uses raw
    // IRQ-safe locking, and defers producer Arc reclamation via RetiredWaiters.
    let callback = unsafe {
        HardKernelTimerCallback::new(std::boxed::Box::new(move |_| {
            let woke = cb_notif.notify(NotifyAction::SetBits(0xA5)) == Ok(true);
            let rejected = cb_notif.notify(NotifyAction::SetValueWithoutOverwrite(1))
                == Err(NotificationError::AlreadyPending);
            cb_ok.store(woke && rejected, Ordering::Release);
            HardKernelTimerAction::Complete
        }))
    };

    register_hard_restartable_kernel_timer(deadline_after(Duration::from_millis(5)), callback)
        .unwrap();
    assert_eq!(receiver.join().unwrap(), 0);
    current::set_current_thread_affinity(original_affinity).unwrap();
    assert!(
        irq_ok.load(Ordering::Acquire),
        "hard-IRQ TaskNotification wake contract failed"
    );
    assert_eq!(notif.peek_value(), 0);
    assert!(!notif.is_pending());
}
