use super::*;

pub(super) fn run() {
    pi_boost_checks_current_priority();
    rt_spin_lock_remains_preemptible();
    rt_lock_preserves_outer_timeout();
    reader_drain_uses_lock_wake();
    nested_migration_defers_remote_affinity();
    local_lock_serializes_preempting_tasks();
    semaphore_grants_and_cancellation();
    semaphore_hard_irq_release();
    dynamic_wait_order();
    donation_reorders_blocked_owner();
    timed_pi_cleanup();
    pi_timeout_preserves_other_donation();
    pi_handoff_wins_over_timeout();
}

fn pi_timeout_preserves_other_donation() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        sync::{PiWaitError, TimedMutexExt},
        task::thread::{ThreadState, current},
    };

    let owner = current::current_thread_handle().unwrap();
    let original_affinity = owner.affinity().unwrap();
    pin_current_to_cpu(0);
    let original_policy = owner.effective_policy();
    let lower = SchedulePolicy::fifo(RtPriority::new(40).unwrap());
    let higher = SchedulePolicy::fifo(RtPriority::new(80).unwrap());
    let first = Arc::new(Mutex::new(()));
    let second = Arc::new(Mutex::new(()));
    let held_first = first.lock();
    let held_second = second.lock();

    // On the owner's CPU neither waiter can spin on a running owner.
    let remaining = {
        let first = Arc::clone(&first);
        ax_std::os::arceos::thread::builder("pi-remaining".into())
            .affinity(cpu_mask(0))
            .policy(lower)
            .spawn(move || drop(first.lock()))
            .unwrap()
    };
    wait_until(
        || remaining.state() == ThreadState::Blocked,
        "the first PI waiter must park",
    );
    assert_eq!(owner.effective_policy(), lower);

    let timed = {
        let second = Arc::clone(&second);
        ax_std::os::arceos::thread::builder("pi-timeout".into())
            .affinity(cpu_mask(0))
            .policy(higher)
            .spawn(move || {
                let deadline = pi_deadline();
                assert_eq!(
                    second.lock_until(deadline).err(),
                    Some(PiWaitError::TimedOut)
                );
                assert!(ax_monotonic_time().as_nanos() >= u128::from(deadline.as_nanos()));
            })
            .unwrap()
    };
    wait_until(
        || timed.state() == ThreadState::Blocked,
        "the second PI waiter must park before timeout",
    );
    assert_eq!(owner.effective_policy(), higher);

    timed.join().unwrap();
    assert_eq!(owner.effective_policy(), lower);
    assert_eq!(remaining.state(), ThreadState::Blocked);
    drop(held_second);
    drop(
        second
            .try_lock()
            .expect("timed-out waiter left the mutex busy"),
    );
    assert_eq!(owner.effective_policy(), lower);
    drop(held_first);
    remaining.join().unwrap();
    assert_eq!(owner.effective_policy(), original_policy);
    current::set_current_thread_affinity(original_affinity).unwrap();
}

fn pi_boost_checks_current_priority() {
    for (priority, expected) in [(80, false), (60, true)] {
        assert_eq!(
            queued_pi_boost_requests_preemption(priority),
            expected,
            "PI boost to FIFO 80 must preempt only a lower-priority current task (FIFO {priority})"
        );
    }
}

fn queued_pi_boost_requests_preemption(current_priority: u8) -> bool {
    use ax_std::os::arceos::task::{
        runtime::cpu::current_immediate_preemption_requested,
        sync::RawSpinLock,
        thread::{ThreadState, current},
    };

    let owner = current::current_thread_handle().unwrap();
    let original_affinity = owner.affinity().unwrap();
    pin_current_to_cpu(0);
    let mutex = Arc::new(Mutex::new(()));
    let held = mutex.lock();
    let waiter = {
        let mutex = Arc::clone(&mutex);
        ax_std::os::arceos::thread::builder("pi-equal-waiter".into())
            .affinity(cpu_mask(0))
            .policy(SchedulePolicy::fifo(RtPriority::new(40).unwrap()))
            .spawn(move || drop(mutex.lock()))
            .unwrap()
    };
    wait_until(
        || waiter.state() == ThreadState::Blocked,
        "PI equal-priority waiter must first donate priority 40",
    );
    assert_eq!(
        owner.effective_policy(),
        SchedulePolicy::fifo(RtPriority::new(40).unwrap())
    );

    let update = Arc::new(AtomicBool::new(false));
    let updated = Arc::new(AtomicBool::new(false));
    let observations = Arc::new(AtomicUsize::new(0));
    let controller = {
        let waiter = waiter.clone();
        let update = Arc::clone(&update);
        let updated = Arc::clone(&updated);
        ax_std::os::arceos::thread::builder("pi-equal-controller".into())
            .affinity(cpu_mask(1))
            .spawn(move || {
                wait_until(
                    || update.load(Ordering::Acquire),
                    "PI observer must be running",
                );
                waiter
                    .set_policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
                    .unwrap();
                updated.store(true, Ordering::Release);
            })
            .unwrap()
    };
    let observer = {
        let observations = Arc::clone(&observations);
        ax_std::os::arceos::thread::builder("pi-equal-current".into())
            .affinity(cpu_mask(0))
            .policy(SchedulePolicy::fifo(
                RtPriority::new(current_priority).unwrap(),
            ))
            .spawn(move || {
                // Freeze this CPU's execution while the other CPU performs
                // the real policy/PI transaction. No timer or IPI handler can
                // consume the sticky reschedule publication before we read it.
                let exclusion = RawSpinLock::new(());
                let guard = exclusion.lock_irqsave();
                let before = current_immediate_preemption_requested().unwrap();
                update.store(true, Ordering::Release);
                let started = Instant::now();
                while !updated.load(Ordering::Acquire) {
                    assert!(
                        started.elapsed() < PROGRESS_TIMEOUT,
                        "PI update must finish remotely"
                    );
                    core::hint::spin_loop();
                }
                let after = current_immediate_preemption_requested().unwrap();
                observations.store(
                    4 | usize::from(before) | (usize::from(after) << 1),
                    Ordering::Release,
                );
                drop(guard);
            })
            .unwrap()
    };
    // Keep the owner runnable until the remote PI update has finished. A
    // join here before the observer runs would test an inactive owner instead.
    wait_until(
        || observations.load(Ordering::Acquire) & 4 != 0,
        "PI observer must record the queued-owner update",
    );
    observer.join().unwrap();
    controller.join().unwrap();
    assert_eq!(
        owner.effective_policy(),
        SchedulePolicy::fifo(RtPriority::new(80).unwrap())
    );
    drop(held);
    waiter.join().unwrap();
    current::set_current_thread_affinity(original_affinity).unwrap();
    let observations = observations.load(Ordering::Acquire);
    assert_eq!(
        observations & 1,
        0,
        "observer must start without pending preemption"
    );
    observations & 2 != 0
}

fn rt_spin_lock_remains_preemptible() {
    use ax_std::os::arceos::task::{
        sched::{CpuId, CpuSet},
        sync::{RtSpinLock, WaitQueue},
        thread::ThreadState,
    };
    let current = ax_std::os::arceos::task::thread::current::current_thread_handle().unwrap();
    let original_affinity = current.affinity().unwrap();
    pin_current_to_cpu(0);
    let mut affinity = CpuSet::empty(ax_hal::cpu_num());
    affinity.insert(CpuId::new(0));
    let gate = Arc::new(WaitQueue::new());
    let released = Arc::new(AtomicBool::new(false));
    let ran = Arc::new(AtomicBool::new(false));
    let child_gate = Arc::clone(&gate);
    let child_released = Arc::clone(&released);
    let child_ran = Arc::clone(&ran);
    let worker = ax_std::os::arceos::thread::builder("rt-lock-preempt".into())
        .affinity(affinity)
        .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
        .spawn(move || {
            child_gate.wait_until(|| child_released.load(Ordering::Acquire));
            child_ran.store(true, Ordering::Release);
        })
        .unwrap();
    wait_until(
        || worker.state() == ThreadState::Blocked,
        "RT lock probe must park first",
    );
    let lock = RtSpinLock::new(());
    {
        let _guard = lock.lock();
        assert!(matches!(
            ax_std::os::arceos::task::thread::current::validate_blocking_context(),
            Err(ax_std::os::arceos::task::thread::TaskError::UnsafeContext)
        ));
        let nested = RtSpinLock::new(());
        drop(nested.lock());
        released.store(true, Ordering::Release);
        gate.notify_one();
        assert!(
            ran.load(Ordering::Acquire),
            "Linux RT spinlock must allow higher-priority preemption while held"
        );
    }
    worker.join().unwrap();
    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(original_affinity)
        .unwrap();
}

fn rt_lock_preserves_outer_timeout() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sched::{CpuId, CpuSet},
            sync::RtSpinLock,
            thread::{
                ThreadState,
                current::{self, CurrentParkStart},
            },
            time::MonotonicDeadline,
        },
    };
    let parent = current::current_thread_handle().unwrap();
    let original = parent.affinity().unwrap();
    pin_current_to_cpu(0);
    let lock = Arc::new(RtSpinLock::new(()));
    let held = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let restored = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let on_cpu = |cpu| {
        let mut mask = CpuSet::empty(ax_hal::cpu_num());
        mask.insert(CpuId::new(cpu));
        mask
    };
    let owner = {
        let lock = Arc::clone(&lock);
        let held = Arc::clone(&held);
        let release = Arc::clone(&release);
        ax_std::os::arceos::thread::builder("rt-timeout-owner".into())
            .affinity(on_cpu(1))
            .spawn(move || {
                let _guard = lock.lock();
                held.store(true, Ordering::Release);
                while !release.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
            })
            .unwrap()
    };
    wait_until(
        || held.load(Ordering::Acquire),
        "RT timeout owner must hold lock",
    );
    let helper = {
        let parent = parent.clone();
        let release = Arc::clone(&release);
        let restored = Arc::clone(&restored);
        let finished = Arc::clone(&finished);
        ax_std::os::arceos::thread::builder("rt-timeout-release".into())
            .affinity(on_cpu(1))
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
            .spawn(move || {
                // Preempt the owner so rtmutex owner spinning must stop.
                wait_until(
                    || parent.state() == ThreadState::Blocked,
                    "RT waiter must block",
                );
                thread::sleep(Duration::from_millis(80));
                release.store(true, Ordering::Release);
                pin_current_to_cpu(2);
                wait_until(
                    || restored.load(Ordering::Acquire),
                    "RT waiter must acquire lock",
                );
                // A lost timeout is recovered only to expose the wrong park
                // disposition, rather than letting the regression hang QEMU.
                wait_until(
                    || finished.load(Ordering::Acquire) || parent.state() == ThreadState::Blocked,
                    "outer park must complete or block",
                );
                if !finished.load(Ordering::Acquire) {
                    parent.wake_handle().wake();
                }
            })
            .unwrap()
    };
    let mut park = loop {
        if let CurrentParkStart::Prepared(park) = current::begin_current_park().unwrap() {
            break park;
        }
    };
    park.arm_deadline(MonotonicDeadline::from_duration(
        ax_monotonic_time() + Duration::from_millis(40),
    ))
    .unwrap();
    drop(lock.lock());
    restored.store(true, Ordering::Release);
    let resumed = park.commit().unwrap();
    finished.store(true, Ordering::Release);
    assert!(
        resumed.was_notified_before_block(),
        "outer timeout must survive the RT-lock inner park"
    );
    owner.join().unwrap();
    helper.join().unwrap();
    current::set_current_thread_affinity(original).unwrap();
}

fn cpu_mask(cpu: u32) -> ax_std::os::arceos::task::sched::CpuSet {
    use ax_std::os::arceos::task::sched::{CpuId, CpuSet};
    let mut mask = CpuSet::empty(ax_hal::cpu_num());
    mask.insert(CpuId::new(cpu));
    mask
}

fn reader_drain_uses_lock_wake() {
    use ax_std::os::arceos::task::{
        sync::{RtSpinRwLock, RwSemaphore},
        thread::ThreadState,
    };
    pin_current_to_cpu(2);
    let lock = Arc::new(RtSpinRwLock::new(0));
    let reader = lock.read();
    let writer_lock = Arc::clone(&lock);
    let writer = ax_std::os::arceos::thread::builder("rt-rw-drain".into())
        .affinity(cpu_mask(0))
        .spawn(move || {
            *writer_lock.write() = 1;
        })
        .unwrap();
    wait_until(
        || writer.state() == ThreadState::Blocked,
        "RT writer must drain existing readers",
    );
    writer.wake_handle().wake();
    assert_eq!(
        writer.state(),
        ThreadState::Blocked,
        "ordinary wake must not release RT reader drain"
    );
    assert!(lock.try_write().is_none());
    drop(reader);
    writer.join().unwrap();
    assert_eq!(*lock.read(), 1);

    let semaphore = Arc::new(RwSemaphore::new(0));
    let reader = semaphore.read();
    let writer_lock = Arc::clone(&semaphore);
    let writer = ax_std::os::arceos::thread::builder("rwsem-drain".into())
        .affinity(cpu_mask(0))
        .spawn(move || {
            *writer_lock.write() = 2;
        })
        .unwrap();
    wait_until(
        || writer.state() == ThreadState::Blocked,
        "rwsem writer must drain existing readers",
    );
    drop(reader);
    writer.join().unwrap();
    assert_eq!(*semaphore.read(), 2);
}

fn nested_migration_defers_remote_affinity() {
    use ax_std::os::arceos::task::{sync::MigrationGuard, thread::current};
    pin_current_to_cpu(0);
    let parent = current::current_thread_handle().unwrap();
    let requested = Arc::new(AtomicBool::new(false));
    let first = MigrationGuard::new().unwrap();
    let second = MigrationGuard::new().unwrap();
    let setter = {
        let requested = Arc::clone(&requested);
        let parent = parent.clone();
        ax_std::os::arceos::thread::builder("pinned-affinity-setter".into())
            .affinity(cpu_mask(2))
            .spawn(move || {
                let completion = parent.request_affinity(cpu_mask(1)).unwrap();
                requested.store(true, Ordering::Release);
                completion.wait().unwrap();
            })
            .unwrap()
    };
    wait_until(
        || requested.load(Ordering::Acquire),
        "remote affinity must publish while pinned",
    );
    assert_eq!(parent.affinity().unwrap(), cpu_mask(1));
    assert_eq!(this_cpu_id(), 0);
    drop(first);
    thread::yield_now();
    assert_eq!(
        this_cpu_id(),
        0,
        "one surviving migration pin must retain CPU"
    );
    drop(second);
    wait_until(
        || this_cpu_id() == 1,
        "outermost migration enable must honor remote affinity",
    );
    setter.join().unwrap();
}

fn local_lock_serializes_preempting_tasks() {
    use ax_std::os::arceos::task::{
        sync::{LocalLock, WaitQueue},
        thread::ThreadState,
    };
    pin_current_to_cpu(0);
    let lock = Arc::new(LocalLock::new(|_| 0usize).unwrap());
    let gate = Arc::new(WaitQueue::new());
    let start = Arc::new(AtomicBool::new(false));
    let child = {
        let lock = Arc::clone(&lock);
        let gate = Arc::clone(&gate);
        let start = Arc::clone(&start);
        ax_std::os::arceos::thread::builder("local-lock-preempt".into())
            .affinity(cpu_mask(0))
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
            .spawn(move || {
                gate.wait_until(|| start.load(Ordering::Acquire));
                *lock.lock() += 1;
            })
            .unwrap()
    };
    wait_until(
        || child.state() == ThreadState::Blocked,
        "local lock contender must wait for start",
    );
    {
        let mut owner = lock.lock();
        *owner = 10;
        start.store(true, Ordering::Release);
        gate.notify_one();
        assert_eq!(
            child.state(),
            ThreadState::Blocked,
            "preempting local lock contender must sleep"
        );
        assert_eq!(*owner, 10);
    }
    child.join().unwrap();
    assert_eq!(*lock.lock(), 11);
}

fn semaphore_grants_and_cancellation() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sync::{Semaphore, SemaphoreError},
            thread::ThreadState,
            time::MonotonicDeadline,
        },
    };
    let semaphore = Arc::new(Semaphore::new(0));
    ax_std::os::arceos::task::sync::fail_next_park_timer_registration();
    let failure_deadline =
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_secs(1));
    assert!(matches!(
        semaphore.down_until(failure_deadline),
        Err(SemaphoreError::Task(
            ax_std::os::arceos::task::thread::TaskError::TimerCapacity
        ))
    ));
    assert_eq!(
        ax_std::os::arceos::task::thread::current::current_thread_handle()
            .unwrap()
            .state(),
        ThreadState::Running
    );

    let completed = Arc::new(AtomicUsize::new(0));
    let first = {
        let semaphore = Arc::clone(&semaphore);
        let completed = Arc::clone(&completed);
        ax_std::os::arceos::thread::builder("semaphore-fifo-first".into())
            .affinity(cpu_mask(0))
            .spawn(move || {
                semaphore.down().unwrap();
                assert_eq!(completed.fetch_add(1, Ordering::AcqRel), 0);
            })
            .unwrap()
    };
    wait_until(
        || first.state() == ThreadState::Blocked,
        "first semaphore waiter must queue",
    );
    let second = {
        let semaphore = Arc::clone(&semaphore);
        let completed = Arc::clone(&completed);
        ax_std::os::arceos::thread::builder("semaphore-fifo-second".into())
            .affinity(cpu_mask(0))
            .spawn(move || {
                semaphore.down().unwrap();
                assert_eq!(completed.fetch_add(1, Ordering::AcqRel), 1);
            })
            .unwrap()
    };
    wait_until(
        || second.state() == ThreadState::Blocked,
        "second semaphore waiter must queue",
    );
    semaphore.up().unwrap();
    assert!(
        !semaphore.try_down().unwrap(),
        "a selected FIFO grant cannot be stolen"
    );
    first.join().unwrap();
    assert_eq!(second.state(), ThreadState::Blocked);
    semaphore.up().unwrap();
    second.join().unwrap();
    assert!(matches!(
        semaphore.down_interruptible(|| true),
        Err(SemaphoreError::Interrupted)
    ));
    let deadline = MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5));
    assert!(matches!(
        semaphore.down_until(deadline),
        Err(SemaphoreError::TimedOut)
    ));
    semaphore.up().unwrap();
    assert!(
        semaphore.try_down().unwrap(),
        "cancelled waiters must not absorb a later permit"
    );
    assert!(!semaphore.try_down().unwrap());
}

fn semaphore_hard_irq_release() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sync::{RtSpinLock, Semaphore, SemaphoreError, WaitOrder},
            time::{
                MonotonicDeadline,
                hard_timer::{
                    HardKernelTimerAction, HardKernelTimerCallback,
                    register_hard_restartable_kernel_timer,
                },
            },
        },
    };
    let semaphore = Arc::new(Semaphore::new(0));
    let priority = Arc::new(Semaphore::with_order(1, WaitOrder::Priority));
    let irq_priority = priority.clone();
    let target = Arc::clone(&semaphore);
    let callback = unsafe {
        // SAFETY: Semaphore::up uses raw IRQ-safe state and a borrowed wake
        // capability. The callback only performs nonblocking context probes;
        // callback allocation reclamation belongs to the task timer service.
        HardKernelTimerCallback::new(std::boxed::Box::new(move |_| {
            assert!(RtSpinLock::new(()).try_lock().is_none());
            assert!(
                Mutex::new(()).try_lock().is_none(),
                "sleeping mutex trylock must reject hard IRQ"
            );
            let invalid = SemaphoreError::Task(ax_task::thread::TaskError::UnsafeContext);
            assert_eq!(irq_priority.try_down(), Err(invalid));
            assert_eq!(irq_priority.up(), Err(invalid));
            target.up().unwrap();
            HardKernelTimerAction::Complete
        }))
    };
    register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
        callback,
    )
    .unwrap();
    semaphore.down().unwrap();
    assert!(!semaphore.try_down().unwrap());
    assert!(priority.try_down().unwrap());
    assert!(!priority.try_down().unwrap());
}

fn dynamic_wait_order() {
    use ax_task::{
        sync::{PreemptGuard, Semaphore, SemaphoreError, WaitOrder},
        thread::ThreadState,
    };
    pin_current_to_cpu(0);
    for (order, rekey, expected) in [
        (WaitOrder::Fifo, 0, 0),
        (WaitOrder::Priority, 0, 1),
        (WaitOrder::Priority, 80, 0),
        (WaitOrder::Priority, 60, 0),
        (WaitOrder::Priority, 20, 1),
    ] {
        let gate = Arc::new(Semaphore::with_order_bounded(0, 1, order).unwrap());
        let winner = Arc::new(AtomicUsize::new(usize::MAX));
        let spawn = |id, policy| {
            let gate = gate.clone();
            let winner = winner.clone();
            let task = ax_std::os::arceos::thread::builder("ordered-wait".into())
                .affinity(cpu_mask(0))
                .policy(policy)
                .spawn(move || {
                    gate.down().unwrap();
                    let _ = winner.compare_exchange(
                        usize::MAX,
                        id,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                })
                .unwrap();
            wait_until(
                || task.state() == ThreadState::Blocked,
                "waiter did not park",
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
        {
            let _guard = PreemptGuard::new();
            gate.up().unwrap();
            assert_eq!(gate.up(), Err(SemaphoreError::CountOverflow));
            assert!(!gate.try_down().unwrap());
        }
        wait_until(
            || winner.load(Ordering::Acquire) != usize::MAX,
            "no grant consumed",
        );
        assert_eq!(winner.load(Ordering::Acquire), expected);
        gate.up().unwrap();
        first.join().unwrap();
        second.join().unwrap();
    }
}

fn pi_deadline() -> ax_task::time::MonotonicDeadline {
    use ax_std::os::arceos::api::time::ax_monotonic_time;
    let until = ax_monotonic_time() + Duration::from_millis(100);
    ax_task::time::MonotonicDeadline::from_nanos(until.as_nanos().try_into().unwrap()).unwrap()
}

fn timed_pi_cleanup() {
    use ax_task::{
        sync::{Mutex, PiWaitError, TimedMutexExt, fail_next_park_timer_registration},
        thread::{TaskError, current::current_thread_handle},
        time::MonotonicDeadline,
    };
    let owner = current_thread_handle().unwrap();
    let original = owner.effective_policy();
    let mutex = Arc::new(Mutex::new(()));
    let held = mutex.lock_until(MonotonicDeadline::ORIGIN).unwrap();
    let other = mutex.clone();
    let waiter = ax_std::os::arceos::thread::builder("timed-pi".into())
        .affinity(cpu_mask(1))
        .policy(SchedulePolicy::fifo(RtPriority::new(70).unwrap()))
        .spawn(move || {
            // An expired wait must not consume the next timer registration.
            fail_next_park_timer_registration();
            assert_eq!(
                other.lock_until(MonotonicDeadline::ORIGIN).err(),
                Some(PiWaitError::TimedOut)
            );
            assert_eq!(
                other.lock_until(pi_deadline()).err(),
                Some(PiWaitError::Task(TaskError::TimerCapacity))
            );
            assert_eq!(
                other.lock_until(pi_deadline()).err(),
                Some(PiWaitError::TimedOut)
            );
        })
        .unwrap();
    waiter.join().unwrap();
    assert_eq!(owner.effective_policy(), original);
    drop(held);
    assert!(mutex.try_lock().is_some());
}

fn pi_handoff_wins_over_timeout() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        sync::TimedMutexExt,
        task::thread::{ThreadState, current},
    };

    let owner = current::current_thread_handle().unwrap();
    let affinity = owner.affinity().unwrap();
    let policy = owner.base_policy();
    pin_current_to_cpu(0);
    let mutex = Arc::new(Mutex::new(0));
    let mut held = mutex.lock();
    let other = Arc::clone(&mutex);
    let deadline_ns = Arc::new(AtomicU64::new(0));
    let published = Arc::clone(&deadline_ns);
    let waiter = ax_std::os::arceos::thread::builder("pi-handoff".into())
        .affinity(cpu_mask(0))
        .policy(SchedulePolicy::fifo(RtPriority::new(60).unwrap()))
        .spawn(move || {
            let deadline = pi_deadline();
            published.store(deadline.as_nanos(), Ordering::Release);
            let mut value = other.lock_until(deadline).unwrap();
            assert_eq!(*value, 1);
            *value = 2;
        })
        .unwrap();
    wait_until(
        || waiter.state() == ThreadState::Blocked,
        "the timed PI waiter must park before handoff",
    );

    // Keep the woken waiter off this CPU until the handoff is published.
    owner
        .set_policy(SchedulePolicy::fifo(RtPriority::new(90).unwrap()))
        .unwrap();
    let deadline = u128::from(deadline_ns.load(Ordering::Acquire));
    assert_ne!(deadline, 0);
    wait_until(
        || ax_monotonic_time().as_nanos() >= deadline && waiter.state() == ThreadState::Running,
        "the timer must wake the queued waiter",
    );
    *held = 1;
    drop(held);
    owner.set_policy(policy).unwrap();
    waiter.join().unwrap();
    assert_eq!(*mutex.lock(), 2);
    assert_eq!(owner.effective_policy(), policy);
    current::set_current_thread_affinity(affinity).unwrap();
}

// An owner can be blocked on a resource with no owner of its own. Donation
// must change its selection key, without propagating PI into the semaphore.
fn donation_reorders_blocked_owner() {
    use ax_task::{
        sync::{InterruptibleMutexExt, Mutex, PiWaitError, Semaphore, WaitOrder},
        thread::ThreadState,
    };

    pin_current_to_cpu(0);
    for revoke in [false, true] {
        let lock = Arc::new(Mutex::new(()));
        let gate = Arc::new(Semaphore::with_order(0, WaitOrder::Priority));
        let winner = Arc::new(AtomicUsize::new(0));
        let queue = |id, policy| {
            let gate = gate.clone();
            let lock = lock.clone();
            let winner = winner.clone();
            let task = ax_std::os::arceos::thread::builder("pi-gate".into())
                .affinity(cpu_mask(0))
                .policy(policy)
                .spawn(move || {
                    let _held = (id == 1).then(|| lock.lock());
                    gate.down().unwrap();
                    let _ = winner.compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire);
                })
                .unwrap();
            wait_until(
                || task.state() == ThreadState::Blocked,
                "gate did not block",
            );
            task
        };
        let owner = queue(1, SchedulePolicy::default());
        let peer = queue(2, SchedulePolicy::fifo(RtPriority::new(50).unwrap()));
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupted = cancel.clone();
        let donor = ax_std::os::arceos::thread::builder("pi-gate-donor".into())
            .affinity(cpu_mask(1))
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
            .spawn(move || {
                let result = lock.lock_interruptible(|| interrupted.load(Ordering::Acquire));
                assert_eq!(result.err(), revoke.then_some(PiWaitError::Interrupted));
            })
            .unwrap();
        wait_until(
            || donor.state() == ThreadState::Blocked,
            "donor did not park",
        );
        if revoke {
            cancel.store(true, Ordering::Release);
            donor.wake_handle().wake();
            assert_eq!(donor.wait().unwrap(), 0);
        }
        gate.up().unwrap();
        wait_until(
            || winner.load(Ordering::Acquire) != 0,
            "lost grant after PI update",
        );
        assert_eq!(winner.load(Ordering::Acquire), if revoke { 2 } else { 1 });
        gate.up().unwrap();
        for task in [owner, peer, donor] {
            assert_eq!(task.join().unwrap(), 0);
        }
    }
}
