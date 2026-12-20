mod event_group;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
    vec::Vec,
};

use ax_std::os::arceos::{
    task as scheduler,
    task::sync::{
        WaitQueue,
        irq::{IrqRegisterResult, IrqWaitCell, IrqWaitRegistration},
    },
};

const NUM_TASKS: usize = 16;
const NUM_TIMES: usize = 32;

fn assert_irq_enabled() {
    assert!(
        ax_cpu::interrupt::irqs_enabled(),
        "Task id = {:?} IRQs should be enabled",
        thread::current().id()
    );
}

fn assert_irq_disabled() {
    assert!(
        !ax_cpu::interrupt::irqs_enabled(),
        "Task id = {:?} IRQs should be disabled",
        thread::current().id()
    );
}

fn assert_irq_enabled_and_disabled() {
    assert_irq_enabled();
    ax_cpu::interrupt::disable_irqs();
    assert_irq_disabled();
    ax_cpu::interrupt::enable_irqs();
}

fn test_first_thread_entry() {
    let observed = Arc::new(AtomicBool::new(false));
    let observed_in_thread = Arc::clone(&observed);
    let worker = thread::spawn(move || {
        assert_irq_enabled();
        observed_in_thread.store(true, Ordering::Release);
        thread::yield_now();
        assert_irq_enabled();
    });

    worker.join().expect("first task entry must return cleanly");
    assert!(observed.load(Ordering::Acquire));
}

fn test_irq_wait_cell() {
    let cell = Arc::new(IrqWaitCell::new());
    let registered_queue = Arc::new(WaitQueue::new());
    let registered = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));

    let worker = {
        let cell = Arc::clone(&cell);
        let registered_queue = Arc::clone(&registered_queue);
        let registered = Arc::clone(&registered);
        let finished = Arc::clone(&finished);
        thread::spawn(move || {
            let current = scheduler::thread::current::current_thread_handle()
                .expect("IRQ wait worker must have a scheduler handle");
            let registration = IrqWaitRegistration::new(current.wake_handle());
            let token = match cell.register(&registration) {
                IrqRegisterResult::Registered(token)
                | IrqRegisterResult::NotificationInFlight(token) => token,
                IrqRegisterResult::ConsumedPending => {
                    panic!("the first IRQ wait must not consume stale pending work")
                }
                IrqRegisterResult::Occupied => {
                    panic!("one IRQ wait cell must have only one registered worker")
                }
            };
            registered.store(true, Ordering::Release);
            registered_queue.notify_one();

            let park = WaitQueue::new();
            park.wait_until(|| !token.is_attached());
            scheduler::sync::irq::quiesce_irq_wait(token)
                .expect("IRQ wait registration must quiesce in task context");
            finished.store(true, Ordering::Release);
        })
    };

    registered_queue.wait_until(|| registered.load(Ordering::Acquire));
    let _result = cell.notify();
    worker.join().expect("IRQ wait worker must resume");
    assert!(finished.load(Ordering::Acquire));
    assert!(!cell.is_pending());

    let _result = cell.notify();
    assert!(cell.is_pending());
    let current = scheduler::thread::current::current_thread_handle()
        .expect("IRQ pending test must run as a scheduler thread");
    let registration = IrqWaitRegistration::new(current.wake_handle());
    assert!(matches!(
        cell.register(&registration),
        IrqRegisterResult::ConsumedPending
    ));
    assert!(!cell.is_pending());
}

fn test_irq_completion_handoff() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sched::{RtPriority, SchedulePolicy},
            sync::{Semaphore, SemaphoreError, WaitOrder, irq::IrqWorkerWaiter},
            thread::{ThreadState, current::current_thread_handle},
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

    const TIMEOUT: Duration = Duration::from_secs(2);
    let event = Arc::new(IrqWaitCell::new());
    let records = Arc::new(Semaphore::with_order_bounded(0, 2, WaitOrder::Fifo).unwrap());
    let permits = Arc::new(Semaphore::with_order(0, WaitOrder::Priority));
    let worker = {
        let event = event.clone();
        let records = records.clone();
        let permits = permits.clone();
        builder("irq-completion-worker".into())
            .spawn(move || {
                let waiter = IrqWorkerWaiter::new(current_thread_handle().unwrap().wake_handle());
                assert!(!waiter.wait_timeout(&event, TIMEOUT).unwrap());
                while records.try_down().unwrap() {
                    permits.up().unwrap();
                }
            })
            .unwrap()
    };
    let receiver = {
        let permits = permits.clone();
        builder("irq-rt-receiver".into())
            .policy(SchedulePolicy::fifo(RtPriority::new(60).unwrap()))
            .spawn(move || {
                let deadline = MonotonicDeadline::from_duration(ax_monotonic_time() + TIMEOUT);
                for _ in 0..2 {
                    permits.down_until(deadline).unwrap();
                }
            })
            .unwrap()
    };
    let start = ax_monotonic_time();
    while worker.state() != ThreadState::Blocked || receiver.state() != ThreadState::Blocked {
        assert!(
            ax_monotonic_time() - start < TIMEOUT,
            "IRQ consumers did not park"
        );
        thread::yield_now();
    }

    let full = Arc::new(AtomicBool::new(false));
    let irq_full = full.clone();
    // SAFETY: The callback uses only three bounded FIFO releases, an atomic
    // store and one prebound IRQ notification. The timer service reclaims
    // all captured references in task context.
    let callback = unsafe {
        HardKernelTimerCallback::new(std::boxed::Box::new(move |_| {
            let accepted = scheduler::runtime::task_runtime::in_hard_irq()
                && records.up().is_ok()
                && records.up().is_ok();
            irq_full.store(
                accepted && records.up() == Err(SemaphoreError::CountOverflow),
                Ordering::Release,
            );
            event.notify();
            HardKernelTimerAction::Complete
        }))
    };
    register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
        callback,
    )
    .unwrap();
    assert_eq!(worker.join().unwrap(), 0);
    assert_eq!(receiver.join().unwrap(), 0);
    assert!(
        full.load(Ordering::Acquire),
        "IRQ completion capacity was not enforced"
    );
    assert!(!permits.try_down().unwrap(), "unexpected extra completion");
}

fn test_yielding() {
    let finished = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(NUM_TASKS);
    for _ in 0..NUM_TASKS {
        let finished = Arc::clone(&finished);
        workers.push(thread::spawn(move || {
            assert_irq_enabled();
            for _ in 0..NUM_TIMES {
                assert_irq_enabled();
                thread::yield_now();
                assert_irq_enabled_and_disabled();
            }
            finished.fetch_add(1, Ordering::Release);
        }));
    }

    while finished.load(Ordering::Acquire) < NUM_TASKS {
        thread::yield_now();
        assert_irq_enabled_and_disabled();
    }
    for worker in workers {
        worker.join().expect("yield worker must exit cleanly");
    }
}

fn test_sleep() {
    let finished = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(NUM_TASKS);

    assert_irq_enabled();
    thread::sleep(Duration::from_millis(100));
    assert_irq_enabled_and_disabled();

    for _ in 0..NUM_TASKS {
        let finished = Arc::clone(&finished);
        workers.push(thread::spawn(move || {
            for _ in 0..2 {
                assert_irq_enabled();
                thread::sleep(Duration::from_millis(100));
                assert_irq_enabled_and_disabled();
            }
            finished.fetch_add(1, Ordering::Release);
        }));
    }

    while finished.load(Ordering::Acquire) < NUM_TASKS {
        thread::sleep(Duration::from_millis(10));
    }
    for worker in workers {
        worker.join().expect("sleep worker must exit cleanly");
    }
}

fn test_wait_queue() {
    static WQ1: WaitQueue = WaitQueue::new();
    static WQ2: WaitQueue = WaitQueue::new();
    static WQ3: WaitQueue = WaitQueue::new();
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    static GO: AtomicBool = AtomicBool::new(false);

    COUNTER.store(0, Ordering::Release);
    GO.store(false, Ordering::Release);
    let mut workers = Vec::with_capacity(NUM_TASKS);

    for _ in 0..NUM_TASKS {
        workers.push(thread::spawn(move || {
            assert_irq_enabled();
            assert!(
                WQ3.wait_timeout_until(Duration::from_millis(50), || false),
                "an unsignalled timed wait must expire"
            );
            assert_irq_enabled_and_disabled();
            COUNTER.fetch_add(1, Ordering::Release);
            WQ1.notify_one();
            WQ2.wait_until(|| GO.load(Ordering::Acquire));
            assert_irq_enabled_and_disabled();
            COUNTER.fetch_sub(1, Ordering::Release);
            WQ1.notify_one();
        }));
    }

    WQ1.wait_until(|| COUNTER.load(Ordering::Acquire) == NUM_TASKS);
    assert_irq_enabled_and_disabled();
    GO.store(true, Ordering::Release);
    WQ2.notify_all();
    WQ1.wait_until(|| COUNTER.load(Ordering::Acquire) == 0);
    assert_irq_enabled_and_disabled();
    for worker in workers {
        worker.join().expect("wait-queue worker must exit cleanly");
    }
}

pub fn run() -> crate::TestResult {
    test_first_thread_entry();
    test_irq_wait_cell();
    test_irq_completion_handoff();
    event_group::run();
    test_yielding();
    test_sleep();
    test_wait_queue();
    Ok(())
}
