mod lifecycle;

use std::{
    println,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
    vec::Vec,
};

use ax_std::os::arceos::api::task::{self as api, AxWaitQueueHandle};

const NUM_TASKS: usize = 16;

pub fn run() -> crate::TestResult {
    test_wake_before_admission();
    lifecycle::run();
    test_wait();
    test_deadline_wait();
    test_blocked_deadline_order();
    test_wait_timeout_until();
    test_release_all_runtime_tasks();
    Ok(())
}

fn test_wait() {
    static WQ1: AxWaitQueueHandle = AxWaitQueueHandle::new();
    static WQ2: AxWaitQueueHandle = AxWaitQueueHandle::new();
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    static GO: AtomicBool = AtomicBool::new(false);

    COUNTER.store(0, Ordering::Release);
    GO.store(false, Ordering::Release);
    let mut workers = Vec::with_capacity(NUM_TASKS);

    for _ in 0..NUM_TASKS {
        workers.push(thread::spawn(move || {
            COUNTER.fetch_add(1, Ordering::Release);
            api::ax_wait_queue_wake(&WQ1, 1);
            api::ax_wait_queue_wait_until(&WQ2, || GO.load(Ordering::Acquire), None);
            COUNTER.fetch_sub(1, Ordering::Release);
            api::ax_wait_queue_wake(&WQ1, 1);
        }));
    }

    api::ax_wait_queue_wait_until(&WQ1, || COUNTER.load(Ordering::Acquire) == NUM_TASKS, None);
    GO.store(true, Ordering::Release);
    api::ax_wait_queue_wake(&WQ2, u32::MAX);
    api::ax_wait_queue_wait_until(&WQ1, || COUNTER.load(Ordering::Acquire) == 0, None);
    for worker in workers {
        worker.join().expect("wait/wake worker must exit cleanly");
    }
    assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    println!("task_wait_queue: wait/wake OK");
}

fn test_wait_timeout_until() {
    static WAIT_WQ: AxWaitQueueHandle = AxWaitQueueHandle::new();
    static PROGRESS_WQ: AxWaitQueueHandle = AxWaitQueueHandle::new();
    static STARTED: AtomicUsize = AtomicUsize::new(0);
    static COMPLETED: AtomicUsize = AtomicUsize::new(0);
    static CONDITION: AtomicBool = AtomicBool::new(false);

    STARTED.store(0, Ordering::Release);
    COMPLETED.store(0, Ordering::Release);
    CONDITION.store(false, Ordering::Release);
    let mut notified_workers = Vec::with_capacity(NUM_TASKS);
    for _ in 0..NUM_TASKS {
        notified_workers.push(thread::spawn(move || {
            STARTED.fetch_add(1, Ordering::Release);
            api::ax_wait_queue_wake(&PROGRESS_WQ, 1);
            let timed_out = api::ax_wait_queue_wait_until(
                &WAIT_WQ,
                || CONDITION.load(Ordering::Acquire),
                Some(Duration::from_secs(1)),
            );
            assert!(!timed_out, "a published condition must beat the deadline");
            COMPLETED.fetch_add(1, Ordering::Release);
            api::ax_wait_queue_wake(&PROGRESS_WQ, 1);
        }));
    }
    api::ax_wait_queue_wait_until(
        &PROGRESS_WQ,
        || STARTED.load(Ordering::Acquire) == NUM_TASKS,
        None,
    );
    CONDITION.store(true, Ordering::Release);
    api::ax_wait_queue_wake(&WAIT_WQ, u32::MAX);
    api::ax_wait_queue_wait_until(
        &PROGRESS_WQ,
        || COMPLETED.load(Ordering::Acquire) == NUM_TASKS,
        None,
    );
    for worker in notified_workers {
        worker
            .join()
            .expect("notified wait worker must exit cleanly");
    }

    COMPLETED.store(0, Ordering::Release);
    let mut timeout_workers = Vec::with_capacity(NUM_TASKS);
    for _ in 0..NUM_TASKS {
        timeout_workers.push(thread::spawn(move || {
            let timed_out =
                api::ax_wait_queue_wait_until(&WAIT_WQ, || false, Some(Duration::from_millis(50)));
            assert!(timed_out, "an unsignalled wait must time out");
            COMPLETED.fetch_add(1, Ordering::Release);
            api::ax_wait_queue_wake(&PROGRESS_WQ, 1);
        }));
    }
    api::ax_wait_queue_wait_until(
        &PROGRESS_WQ,
        || COMPLETED.load(Ordering::Acquire) == NUM_TASKS,
        None,
    );
    for worker in timeout_workers {
        worker.join().expect("timed wait worker must exit cleanly");
    }
    println!("task_wait_queue: timeout OK");
}

fn test_release_all_runtime_tasks() {
    let started_queue = Arc::new(AxWaitQueueHandle::new());
    let release_queue = Arc::new(AxWaitQueueHandle::new());
    let active = Arc::new(AtomicUsize::new(0));
    let released = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::with_capacity(NUM_TASKS);

    for _ in 0..NUM_TASKS {
        let started_queue = Arc::clone(&started_queue);
        let release_queue = Arc::clone(&release_queue);
        let active = Arc::clone(&active);
        let released = Arc::clone(&released);
        workers.push(thread::spawn(move || {
            active.fetch_add(1, Ordering::Release);
            api::ax_wait_queue_wake(started_queue.as_ref(), 1);
            api::ax_wait_queue_wait_until(
                release_queue.as_ref(),
                || released.load(Ordering::Acquire),
                None,
            );
            active.fetch_sub(1, Ordering::Release);
            api::ax_wait_queue_wake(started_queue.as_ref(), 1);
        }));
    }

    api::ax_wait_queue_wait_until(
        started_queue.as_ref(),
        || active.load(Ordering::Acquire) == NUM_TASKS,
        None,
    );
    released.store(true, Ordering::Release);
    api::ax_wait_queue_wake(release_queue.as_ref(), u32::MAX);
    api::ax_wait_queue_wait_until(
        started_queue.as_ref(),
        || active.load(Ordering::Acquire) == 0,
        None,
    );
    for worker in workers {
        worker
            .join()
            .expect("released wait-queue worker must exit cleanly");
    }
}

fn test_wake_before_admission() {
    use ax_std::os::arceos::{
        guard::PreemptGuard,
        modules::ax_runtime::task::{
            sched::{CpuId, CpuSet},
            thread::{ThreadState, current::CurrentParkStart},
        },
    };

    let owner = ax_std::os::arceos::task::thread::current::current_thread_id().unwrap();
    let old_affinity = ax_std::os::arceos::task::thread::ThreadHandle::lookup(owner)
        .and_then(|thread| thread.affinity())
        .unwrap();
    let mut cpu0 = CpuSet::empty(ax_std::os::arceos::task::sched::cpu_topology_len().unwrap());
    assert!(cpu0.insert(CpuId::new(0)));
    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(cpu0.clone()).unwrap();
    let prepared = ax_std::os::arceos::thread::builder("admission-wake".into())
        .stack_size(ax_std::os::arceos::thread::default_task_stack_size())
        .prepare(|| {
            let CurrentParkStart::Prepared(park) =
                ax_std::os::arceos::task::thread::current::begin_current_park().unwrap()
            else {
                panic!("a New-state wake must not notify the first admitted park");
            };
            park.cancel().unwrap();
            // Admission must clear only earlier wakes: a Running-state wake
            // still interrupts the next park through the public facade.
            ax_std::os::arceos::task::thread::current::current_thread_handle()
                .unwrap()
                .wake_handle()
                .wake();
            assert!(matches!(
                ax_std::os::arceos::task::thread::current::begin_current_park().unwrap(),
                CurrentParkStart::Notified
            ));
        })
        .unwrap();
    let handle = prepared.thread_handle();
    ax_std::os::arceos::task::thread::ThreadHandle::lookup(handle.id())
        .and_then(|thread| thread.request_affinity(cpu0))
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(handle.state(), ThreadState::New);
    handle.wake_handle().wake();
    assert_eq!(handle.state(), ThreadState::New);
    // Pin the probe so the old gate-based implementation cannot consume an
    // early notification before this admission-state assertion.
    let published = {
        let _guard = PreemptGuard::new();
        let staged = prepared.stage().unwrap();
        assert_eq!(
            handle.state(),
            ThreadState::New,
            "staging must not make an unpublished thread runnable"
        );
        handle.wake_handle().wake();
        assert_eq!(handle.state(), ThreadState::New);
        handle.set_policy(handle.base_policy()).unwrap();
        // Activation will consume the updated reservation; do not block under this guard.
        drop(handle.request_affinity(handle.affinity().unwrap()).unwrap());
        assert_eq!(handle.state(), ThreadState::New);
        staged.activate()
    };
    drop(handle);
    assert_eq!(published.join().unwrap(), 0);
    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(old_affinity).unwrap();
    println!("task_wait_queue: pre-admission wake isolation OK");
}

fn test_deadline_wait() {
    use std::time::Instant;

    use ax_std::os::arceos::{
        modules::ax_hal::percpu::this_cpu_id,
        task::{
            sched::{CpuSet, DeadlineFlags, DeadlinePolicy, SchedulePolicy, active_cpu_set},
            thread::{
                ThreadState,
                current::{current_thread_handle, set_current_thread_affinity},
            },
        },
    };

    let original_affinity = current_thread_handle().unwrap().affinity().unwrap();
    let (first, remote_publisher) = {
        let online = active_cpu_set().unwrap();
        let mut cpus = online.iter();
        (cpus.next().expect("test has an online CPU"), cpus.next())
    };
    let cpu_count = original_affinity.topology_len();
    let one_cpu = |cpu| {
        let mut affinity = CpuSet::empty(cpu_count);
        assert!(affinity.insert(cpu));
        affinity
    };
    set_current_thread_affinity(one_cpu(first)).unwrap();

    let queue = Arc::new(AxWaitQueueHandle::new());
    let granted = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let worker_queue = Arc::clone(&queue);
    let worker_granted = Arc::clone(&granted);
    let worker_completed = Arc::clone(&completed);
    let policy = SchedulePolicy::deadline(
        DeadlinePolicy::new(20_000_000, 100_000_000, 100_000_000, DeadlineFlags::NONE)
            .expect("Deadline wait budget must be admissible"),
    );
    let worker = ax_std::os::arceos::thread::builder("deadline-wait".into())
        .stack_size(ax_std::os::arceos::thread::default_task_stack_size())
        .policy(policy)
        .prepare(move || {
            assert_eq!(
                this_cpu_id(),
                first.as_usize(),
                "first Deadline dispatch ran on the wrong CPU"
            );
            for generation in 1..=2 {
                let timed_out = api::ax_wait_queue_wait_until(
                    worker_queue.as_ref(),
                    || worker_granted.load(Ordering::Acquire) >= generation,
                    None,
                );
                assert!(
                    !timed_out,
                    "an untimed Deadline wait must resume from its grant"
                );
                worker_completed.store(generation, Ordering::Release);
            }
        })
        .expect("Deadline waiter must be prepared")
        .stage()
        .expect("Deadline waiter must have an initial runqueue reservation");
    if let Some(publisher) = remote_publisher {
        // Publish from a different CPU after staging reserved the first rq.
        // The remote delivery must initialize CBS just like a local first wake.
        set_current_thread_affinity(one_cpu(publisher)).unwrap();
        assert_eq!(this_cpu_id(), publisher.as_usize());
        println!("task_wait_queue: publishing a staged Deadline thread across CPUs");
    }
    let worker = worker.activate();

    for generation in 1..=2 {
        let limit = Instant::now() + Duration::from_secs(5);
        while worker.state() != ThreadState::Blocked
            || completed.load(Ordering::Acquire) != generation - 1
        {
            assert!(Instant::now() < limit, "Deadline waiter did not block");
            thread::yield_now();
        }
        granted.store(generation, Ordering::Release);
        assert_eq!(api::ax_wait_queue_wake(queue.as_ref(), 1), 1);
        while completed.load(Ordering::Acquire) != generation {
            assert!(Instant::now() < limit, "Deadline waiter did not resume");
            thread::yield_now();
        }
    }
    assert_eq!(worker.wait().expect("Deadline waiter must exit"), 0);
    let limit = Instant::now() + Duration::from_secs(5);
    while !worker.execution_reclaimed() {
        assert!(
            Instant::now() < limit,
            "Deadline execution was not reclaimed"
        );
        thread::yield_now();
    }
    assert_eq!(worker.join().expect("Deadline waiter must be reaped"), 0);
    assert_eq!(api::ax_wait_queue_wake(queue.as_ref(), u32::MAX), 0);
    set_current_thread_affinity(original_affinity).unwrap();
    println!("task_wait_queue: Deadline admission/block/wake/reclaim OK");
}

fn test_blocked_deadline_order() {
    use ax_task::{
        sched::{DeadlineFlags, DeadlinePolicy, SchedulePolicy},
        sync::{WaitOrder, WaitQueue},
        thread::ThreadState,
    };

    let queue = Arc::new(WaitQueue::with_order(WaitOrder::Priority));
    let ready = Arc::new(AtomicUsize::new(0));
    let winner = Arc::new(AtomicUsize::new(0));
    let spawn = |id| {
        let queue = queue.clone();
        let ready = ready.clone();
        let winner = winner.clone();
        let worker = ax_std::os::arceos::thread::builder("deadline-order".into())
            .spawn(move || {
                queue.wait_until(|| ready.load(Ordering::Acquire) != 0);
                let _ = winner.compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire);
            })
            .unwrap();
        let limit = std::time::Instant::now() + Duration::from_secs(5);
        while worker.state() != ThreadState::Blocked {
            assert!(std::time::Instant::now() < limit, "waiter did not register");
            thread::yield_now();
        }
        worker
    };
    let first = spawn(1);
    let second = spawn(2);
    for (worker, end) in [(&first, 5_000_000_000), (&second, 100_000_000)] {
        worker
            .set_policy(SchedulePolicy::deadline(
                DeadlinePolicy::new(1_000_000, end, end, DeadlineFlags::NONE).unwrap(),
            ))
            .unwrap();
    }
    ready.store(1, Ordering::Release);
    assert!(queue.notify_one());
    let limit = std::time::Instant::now() + Duration::from_secs(5);
    while winner.load(Ordering::Acquire) == 0 {
        assert!(
            std::time::Instant::now() < limit,
            "selected waiter did not resume"
        );
        thread::yield_now();
    }
    assert_eq!(winner.load(Ordering::Acquire), 2);
    queue.notify_all();
    first.join().unwrap();
    second.join().unwrap();
}
