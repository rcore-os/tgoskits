use super::*;

pub(super) fn run() {
    pi_boost_checks_current_priority();
    rt_spin_lock_remains_preemptible();
    rt_lock_preserves_outer_timeout();
    reader_drain_uses_lock_wake();
    nested_migration_defers_remote_affinity();
    local_lock_serializes_preempting_tasks();
    semaphore_grants_and_cancellation();
    semaphore_priority_order();
    semaphore_priority_snapshot();
    semaphore_priority_cancellation();
    semaphore_hard_irq_release();
    semaphore_priority_hard_irq_release();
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
    ax_std::os::arceos::task::sync::fail_next_semaphore_timer_registration();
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
        !semaphore.try_down(),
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
        semaphore.try_down(),
        "cancelled waiters must not absorb a later permit"
    );
    assert!(!semaphore.try_down());
}

fn semaphore_priority_order() {
    use ax_std::os::arceos::task::{
        sched::{RtPriority, SchedulePolicy},
        sync::{RawSpinLock, RtSemaphore, RtSemaphoreError, Semaphore},
        thread::ThreadState,
    };
    let parent = ax_std::os::arceos::task::thread::current::current_thread_handle().unwrap();
    let original_affinity = parent.affinity().unwrap();
    pin_current_to_cpu(0);
    let fifo = |priority| SchedulePolicy::fifo(RtPriority::new(priority).unwrap());

    // A PI boost must not let a Fair task bypass the base-policy check.
    let fair = SchedulePolicy::default();
    let original_policy = parent.base_policy();
    parent.set_policy(fair).unwrap();
    let mutex = Arc::new(Mutex::new(()));
    let held = mutex.lock();
    let donated_policy = fifo(80);
    let donor = {
        let mutex = Arc::clone(&mutex);
        ax_std::os::arceos::thread::builder("rt-sem-pi-donor".into())
            .affinity(cpu_mask(0))
            .policy(donated_policy)
            .spawn(move || drop(mutex.lock()))
            .unwrap()
    };
    wait_until(
        || donor.state() == ThreadState::Blocked,
        "FIFO donor must block on the Fair task's mutex",
    );
    assert_eq!(parent.effective_policy(), donated_policy);
    let unsupported = RtSemaphore::new(1);
    let rejected = unsupported.down();
    drop(held);
    donor.join().unwrap();
    parent.set_policy(original_policy).unwrap();
    assert!(
        matches!(rejected, Err(RtSemaphoreError::UnsupportedPolicy(policy)) if policy == fair),
        "inherited FIFO priority must not admit a Fair base policy: {rejected:?}"
    );
    assert!(
        unsupported.try_down(),
        "rejected acquisition must leave the public permit available"
    );
    assert!(!unsupported.try_down());

    // The default instance still hands the permit to the first registrant.
    let default = Arc::new(Semaphore::new(0));
    let winner = Arc::new(AtomicUsize::new(0));
    let default_low = spawn_semaphore_waiter("sem-default-low", fifo(20), &default, &winner, 1);
    wait_until(
        || default_low.state() == ThreadState::Blocked,
        "default low-priority waiter must queue",
    );
    let default_high = spawn_semaphore_waiter("sem-default-high", fifo(80), &default, &winner, 2);
    wait_until(
        || default_high.state() == ThreadState::Blocked,
        "default high-priority waiter must queue",
    );
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        default.up().unwrap();
        assert!(
            !default.try_down(),
            "a FIFO grant reserved for the first waiter cannot be stolen"
        );
    }
    wait_until(
        || winner.load(Ordering::Acquire) == 1,
        "default semaphore must grant the first waiter",
    );
    assert_eq!(default_high.state(), ThreadState::Blocked);
    default.up().unwrap();
    wait_until(
        || winner.load(Ordering::Acquire) == 2,
        "default semaphore must grant the second waiter",
    );
    default_low.join().unwrap();
    default_high.join().unwrap();
    assert!(!default.try_down());

    // The priority instance selects the higher base priority.
    let priority = Arc::new(RtSemaphore::new(0));
    let winner = Arc::new(AtomicUsize::new(0));
    let priority_low = spawn_rt_semaphore_waiter("rt-sem-low", fifo(20), &priority, &winner, 1);
    wait_until(
        || priority_low.state() == ThreadState::Blocked,
        "priority low-priority waiter must queue",
    );
    let priority_high = spawn_rt_semaphore_waiter("rt-sem-high", fifo(80), &priority, &winner, 2);
    wait_until(
        || priority_high.state() == ThreadState::Blocked,
        "priority high-priority waiter must queue",
    );
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        priority.up().unwrap();
        assert!(
            !priority.try_down(),
            "a priority grant reserved for the selected waiter cannot be stolen"
        );
    }
    wait_until(
        || winner.load(Ordering::Acquire) == 2,
        "priority semaphore must grant the high-priority waiter",
    );
    assert_eq!(priority_low.state(), ThreadState::Blocked);
    priority.up().unwrap();
    wait_until(
        || winner.load(Ordering::Acquire) == 1,
        "priority semaphore must grant the remaining waiter",
    );
    priority_low.join().unwrap();
    priority_high.join().unwrap();
    assert!(!priority.try_down());

    // FIFO and RR share one priority domain; equal keys keep arrival order in
    // both registration orders, so a tie-break by policy class cannot pass.
    check_equal_priority_grants(
        "rt-sem-equal-fifo-first",
        "rt-sem-equal-rr-second",
        fifo(50),
        SchedulePolicy::round_robin(RtPriority::new(50).unwrap()),
    );
    check_equal_priority_grants(
        "rt-sem-equal-rr-first",
        "rt-sem-equal-fifo-second",
        SchedulePolicy::round_robin(RtPriority::new(50).unwrap()),
        fifo(50),
    );

    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(original_affinity)
        .unwrap();
}

fn semaphore_priority_snapshot() {
    use ax_std::os::arceos::task::{
        sched::{RtPriority, SchedulePolicy},
        sync::{RawSpinLock, RtSemaphore, WaitQueue},
        thread::ThreadState,
    };
    let parent = ax_std::os::arceos::task::thread::current::current_thread_handle().unwrap();
    let original_affinity = parent.affinity().unwrap();
    pin_current_to_cpu(0);
    let fifo = |priority| SchedulePolicy::fifo(RtPriority::new(priority).unwrap());
    let semaphore = Arc::new(RtSemaphore::new(0));
    let first_winner = Arc::new(AtomicUsize::new(0));
    let first_done = Arc::new(AtomicBool::new(false));
    let second_start = Arc::new(AtomicBool::new(false));
    let second_winner = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(WaitQueue::new());

    let low = {
        let semaphore = Arc::clone(&semaphore);
        let first_winner = Arc::clone(&first_winner);
        let first_done = Arc::clone(&first_done);
        let second_start = Arc::clone(&second_start);
        let second_winner = Arc::clone(&second_winner);
        let gate = Arc::clone(&gate);
        ax_std::os::arceos::thread::builder("rt-sem-snapshot-low".into())
            .affinity(cpu_mask(0))
            .policy(fifo(20))
            .spawn(move || {
                semaphore.down().unwrap();
                first_winner.store(1, Ordering::Release);
                first_done.store(true, Ordering::Release);
                gate.wait_until(|| second_start.load(Ordering::Acquire));
                semaphore.down().unwrap();
                second_winner.store(1, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(
        || low.state() == ThreadState::Blocked,
        "snapshot low-priority waiter must queue",
    );
    let high = spawn_rt_semaphore_waiter(
        "rt-sem-snapshot-high",
        fifo(80),
        &semaphore,
        &first_winner,
        2,
    );
    wait_until(
        || high.state() == ThreadState::Blocked,
        "snapshot high-priority waiter must queue",
    );

    // Reordering the blocked thread must not rewrite its registration key.
    low.set_policy(fifo(90)).unwrap();
    assert_eq!(low.base_policy(), fifo(90));
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        semaphore.up().unwrap();
        assert!(!semaphore.try_down());
    }
    wait_until(
        || first_winner.load(Ordering::Acquire) == 2,
        "the pre-change high-priority waiter must win the first grant",
    );
    assert_eq!(low.state(), ThreadState::Blocked);
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        semaphore.up().unwrap();
        assert!(!semaphore.try_down());
    }
    wait_until(
        || first_done.load(Ordering::Acquire),
        "the re-prioritized waiter must consume its reserved permit",
    );
    assert_eq!(second_winner.load(Ordering::Acquire), 0);

    // Enqueue the mid-priority waiter first. The low waiter's next
    // registration must use the updated priority 90; keeping the old key 20 or
    // falling back to FIFO would grant the mid-priority waiter instead.
    let mid = spawn_rt_semaphore_waiter(
        "rt-sem-snapshot-mid",
        fifo(70),
        &semaphore,
        &second_winner,
        2,
    );
    wait_until(
        || mid.state() == ThreadState::Blocked,
        "snapshot mid-priority waiter must queue",
    );
    second_start.store(true, Ordering::Release);
    gate.notify_one();
    wait_until(
        || low.state() == ThreadState::Blocked,
        "the re-prioritized waiter must queue its second wait",
    );
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        semaphore.up().unwrap();
        assert!(!semaphore.try_down());
    }
    wait_until(
        || second_winner.load(Ordering::Acquire) == 1,
        "the new registration must use the updated priority",
    );
    assert_eq!(mid.state(), ThreadState::Blocked);
    semaphore.up().unwrap();
    wait_until(
        || second_winner.load(Ordering::Acquire) == 2,
        "the mid-priority waiter must receive the last permit",
    );
    low.join().unwrap();
    high.join().unwrap();
    mid.join().unwrap();
    assert!(!semaphore.try_down());

    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(original_affinity)
        .unwrap();
}

fn semaphore_priority_cancellation() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sched::{RtPriority, SchedulePolicy},
            sync::{RawSpinLock, RtSemaphore, RtSemaphoreError, SemaphoreError},
            thread::{TaskError, ThreadState},
            time::MonotonicDeadline,
        },
    };
    let parent = ax_std::os::arceos::task::thread::current::current_thread_handle().unwrap();
    let original_affinity = parent.affinity().unwrap();
    pin_current_to_cpu(0);
    let fifo = |priority| SchedulePolicy::fifo(RtPriority::new(priority).unwrap());

    // Both waiters queue before interruption is published. The high-priority
    // waiter must return Interrupted without absorbing the later permit.
    let interrupt_semaphore = Arc::new(RtSemaphore::new(0));
    let interrupted = Arc::new(AtomicBool::new(false));
    let interruption_done = Arc::new(AtomicBool::new(false));
    let winner = Arc::new(AtomicUsize::new(0));
    let low = spawn_rt_semaphore_waiter(
        "rt-sem-interrupt-low",
        fifo(20),
        &interrupt_semaphore,
        &winner,
        1,
    );
    wait_until(
        || low.state() == ThreadState::Blocked,
        "low-priority waiter must queue before interruption",
    );
    let high = {
        let semaphore = Arc::clone(&interrupt_semaphore);
        let interrupted = Arc::clone(&interrupted);
        let interruption_done = Arc::clone(&interruption_done);
        ax_std::os::arceos::thread::builder("rt-sem-interrupt-high".into())
            .affinity(cpu_mask(0))
            .policy(fifo(80))
            .spawn(move || {
                assert!(matches!(
                    semaphore.down_interruptible(|| interrupted.load(Ordering::Acquire)),
                    Err(RtSemaphoreError::Wait(SemaphoreError::Interrupted))
                ));
                interruption_done.store(true, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(
        || high.state() == ThreadState::Blocked,
        "high-priority waiter must queue before interruption",
    );
    interrupted.store(true, Ordering::Release);
    high.wake_handle().wake();
    wait_until(
        || interruption_done.load(Ordering::Acquire),
        "high-priority waiter must observe interruption",
    );
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        interrupt_semaphore.up().unwrap();
        assert!(
            !interrupt_semaphore.try_down(),
            "the interrupted high-priority waiter must not swallow the grant"
        );
    }
    wait_until(
        || winner.load(Ordering::Acquire) == 1,
        "the remaining waiter must receive the grant",
    );
    high.join().unwrap();
    low.join().unwrap();
    assert!(!interrupt_semaphore.try_down());

    // Timeout maps through the typed priority error even without contention.
    let timed_semaphore = Arc::new(RtSemaphore::new(0));
    let timeout_done = Arc::new(AtomicBool::new(false));
    let timeout_probe = {
        let semaphore = Arc::clone(&timed_semaphore);
        let timeout_done = Arc::clone(&timeout_done);
        ax_std::os::arceos::thread::builder("rt-sem-timeout".into())
            .affinity(cpu_mask(0))
            .policy(fifo(30))
            .spawn(move || {
                let deadline = MonotonicDeadline::from_duration(
                    ax_monotonic_time() + Duration::from_millis(20),
                );
                assert!(matches!(
                    semaphore.down_until(deadline),
                    Err(RtSemaphoreError::Wait(SemaphoreError::TimedOut))
                ));
                timeout_done.store(true, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(
        || timeout_done.load(Ordering::Acquire),
        "priority waiter must observe its timeout",
    );
    timeout_probe.join().unwrap();
    assert!(!timed_semaphore.try_down());

    // Timer-registration failure on a priority wait leaves no queued state.
    let faulty = Arc::new(RtSemaphore::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let fault_probe = {
        let faulty = Arc::clone(&faulty);
        let failed = Arc::clone(&failed);
        ax_std::os::arceos::thread::builder("rt-sem-timer-fault".into())
            .affinity(cpu_mask(0))
            .policy(fifo(30))
            .spawn(move || {
                ax_std::os::arceos::task::sync::fail_next_semaphore_timer_registration();
                let deadline =
                    MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_secs(1));
                assert!(matches!(
                    faulty.down_until(deadline),
                    Err(RtSemaphoreError::Wait(SemaphoreError::Task(
                        TaskError::TimerCapacity
                    )))
                ));
                failed.store(true, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(
        || failed.load(Ordering::Acquire),
        "timer-registration failure must return to the priority caller",
    );
    fault_probe.join().unwrap();
    faulty.up().unwrap();
    assert!(
        faulty.try_down(),
        "timer-registration failure must not leave a waiter that absorbs a later permit"
    );
    assert!(!faulty.try_down());

    // A reserved but unconsumed grant must be returned exactly once.
    let reserved = Arc::new(RtSemaphore::new(0));
    let returned = Arc::new(AtomicBool::new(false));
    let winner = Arc::new(AtomicUsize::new(0));
    let failing = {
        let reserved = Arc::clone(&reserved);
        let returned = Arc::clone(&returned);
        ax_std::os::arceos::thread::builder("rt-sem-reserved".into())
            .affinity(cpu_mask(0))
            .policy(fifo(80))
            .spawn(move || {
                ax_std::os::arceos::task::sync::fail_next_semaphore_granted_acquisition();
                assert!(matches!(
                    reserved.down(),
                    Err(RtSemaphoreError::Wait(SemaphoreError::Task(
                        TaskError::TimerCapacity
                    )))
                ));
                returned.store(true, Ordering::Release);
            })
            .unwrap()
    };
    wait_until(
        || failing.state() == ThreadState::Blocked,
        "granted-failure waiter must queue",
    );
    let next = spawn_rt_semaphore_waiter("rt-sem-reserved-next", fifo(20), &reserved, &winner, 2);
    wait_until(
        || next.state() == ThreadState::Blocked,
        "second reserved-permit waiter must queue",
    );
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        reserved.up().unwrap();
        assert!(
            !reserved.try_down(),
            "a reserved grant cannot be stolen while its waiter exits"
        );
    }
    wait_until(
        || returned.load(Ordering::Acquire),
        "the failing waiter must return its reserved grant",
    );
    wait_until(
        || winner.load(Ordering::Acquire) == 2,
        "the returned grant must go to the next waiter exactly once",
    );
    failing.join().unwrap();
    next.join().unwrap();
    assert!(!reserved.try_down());

    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(original_affinity)
        .unwrap();
}

fn spawn_semaphore_waiter(
    name: &'static str,
    policy: ax_std::os::arceos::task::sched::SchedulePolicy,
    semaphore: &Arc<ax_std::os::arceos::task::sync::Semaphore>,
    winner: &Arc<AtomicUsize>,
    id: usize,
) -> ax_std::os::arceos::task::thread::ThreadHandle {
    let semaphore = Arc::clone(semaphore);
    let winner = Arc::clone(winner);
    ax_std::os::arceos::thread::builder(name.into())
        .affinity(cpu_mask(0))
        .policy(policy)
        .spawn(move || {
            semaphore.down().unwrap();
            winner.store(id, Ordering::Release);
        })
        .unwrap()
}

fn spawn_rt_semaphore_waiter(
    name: &'static str,
    policy: ax_std::os::arceos::task::sched::SchedulePolicy,
    semaphore: &Arc<ax_std::os::arceos::task::sync::RtSemaphore>,
    winner: &Arc<AtomicUsize>,
    id: usize,
) -> ax_std::os::arceos::task::thread::ThreadHandle {
    let semaphore = Arc::clone(semaphore);
    let winner = Arc::clone(winner);
    ax_std::os::arceos::thread::builder(name.into())
        .affinity(cpu_mask(0))
        .policy(policy)
        .spawn(move || {
            semaphore.down().unwrap();
            winner.store(id, Ordering::Release);
        })
        .unwrap()
}

/// Verifies equal FIFO/RR priorities keep registration order for one policy
/// order. The caller must have pinned the test runner to CPU 0.
fn check_equal_priority_grants(
    first_name: &'static str,
    second_name: &'static str,
    first_policy: ax_std::os::arceos::task::sched::SchedulePolicy,
    second_policy: ax_std::os::arceos::task::sched::SchedulePolicy,
) {
    use ax_std::os::arceos::task::{
        sync::{RawSpinLock, RtSemaphore},
        thread::ThreadState,
    };
    let semaphore = Arc::new(RtSemaphore::new(0));
    let winner = Arc::new(AtomicUsize::new(0));
    let first = spawn_rt_semaphore_waiter(first_name, first_policy, &semaphore, &winner, 1);
    wait_until(
        || first.state() == ThreadState::Blocked,
        "equal-priority first waiter must queue",
    );
    let second = spawn_rt_semaphore_waiter(second_name, second_policy, &semaphore, &winner, 2);
    wait_until(
        || second.state() == ThreadState::Blocked,
        "equal-priority second waiter must queue",
    );
    {
        let exclusion = RawSpinLock::new(());
        let _guard = exclusion.lock_irqsave();
        semaphore.up().unwrap();
        assert!(
            !semaphore.try_down(),
            "an equal-priority grant reserved for the first registrant cannot be stolen"
        );
    }
    wait_until(
        || winner.load(Ordering::Acquire) == 1,
        "equal priorities must keep registration order",
    );
    assert_eq!(second.state(), ThreadState::Blocked);
    semaphore.up().unwrap();
    wait_until(
        || winner.load(Ordering::Acquire) == 2,
        "equal priorities must grant the second registrant next",
    );
    first.join().unwrap();
    second.join().unwrap();
    assert!(!semaphore.try_down());
}

fn semaphore_priority_hard_irq_release() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sched::{RtPriority, SchedulePolicy},
            sync::RtSemaphore,
            thread::ThreadState,
            time::{
                MonotonicDeadline,
                hard_timer::{
                    HardKernelTimerAction, HardKernelTimerCallback,
                    register_hard_restartable_kernel_timer,
                },
            },
        },
    };
    let parent = ax_std::os::arceos::task::thread::current::current_thread_handle().unwrap();
    let original_affinity = parent.affinity().unwrap();
    pin_current_to_cpu(0);
    let fifo = |priority| SchedulePolicy::fifo(RtPriority::new(priority).unwrap());
    let semaphore = Arc::new(RtSemaphore::new(0));
    let winner = Arc::new(AtomicUsize::new(0));
    let low = spawn_rt_semaphore_waiter("rt-sem-irq-low", fifo(20), &semaphore, &winner, 1);
    wait_until(
        || low.state() == ThreadState::Blocked,
        "hard IRQ low-priority waiter must queue",
    );
    let high = spawn_rt_semaphore_waiter("rt-sem-irq-high", fifo(80), &semaphore, &winner, 2);
    wait_until(
        || high.state() == ThreadState::Blocked,
        "hard IRQ high-priority waiter must queue",
    );

    let fired = Arc::new(AtomicBool::new(false));
    let target = Arc::clone(&semaphore);
    let callback_fired = Arc::clone(&fired);
    let callback = unsafe {
        // SAFETY: `RtSemaphore::up` uses raw IRQ-safe state. Its semaphore-side
        // work only selects the queue head; it does not re-read the target's
        // policy or scan waiters. The queue Arc decrement is non-final because
        // the receiver's registration keeps another reference until
        // `handoff_complete`, so final destruction stays in task context; that
        // owner may release immediately after the decrement. The subsequent
        // scheduler wake reads the target's published scheduling policy and
        // runqueue state and clones the core into a runqueue entry; the
        // runqueue's existing ownership protocol releases that clone, not this
        // callback. The callback allocates nothing and performs no final drop.
        HardKernelTimerCallback::new(std::boxed::Box::new(move |_| {
            target.up().unwrap();
            callback_fired.store(true, Ordering::Release);
            HardKernelTimerAction::Complete
        }))
    };
    register_hard_restartable_kernel_timer(
        MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(5)),
        callback,
    )
    .unwrap();
    wait_until(
        || fired.load(Ordering::Acquire),
        "hard timer callback must run",
    );
    wait_until(
        || winner.load(Ordering::Acquire) == 2,
        "hard IRQ grant must select the high-priority waiter",
    );
    assert_eq!(low.state(), ThreadState::Blocked);
    semaphore.up().unwrap();
    wait_until(
        || winner.load(Ordering::Acquire) == 1,
        "the remaining hard IRQ waiter must receive the second grant",
    );
    low.join().unwrap();
    high.join().unwrap();
    assert!(!semaphore.try_down());

    ax_std::os::arceos::task::thread::current::set_current_thread_affinity(original_affinity)
        .unwrap();
}

fn semaphore_hard_irq_release() {
    use ax_std::os::arceos::{
        api::time::ax_monotonic_time,
        task::{
            sync::{RtSpinLock, Semaphore},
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
    let target = Arc::clone(&semaphore);
    let callback = unsafe {
        // SAFETY: `Semaphore::up` uses raw IRQ-safe state. Its semaphore-side
        // work only selects the queue head; it does not re-read the target's
        // policy or scan waiters. The queue Arc decrement is non-final because
        // the waiter's registration keeps another reference until
        // `handoff_complete`, so final destruction stays in task context and
        // may follow immediately. The subsequent scheduler wake reads the
        // target's published scheduling policy and runqueue state and clones
        // the core into a runqueue entry; the runqueue's existing ownership
        // protocol releases that clone, not this callback. The callback also
        // probes nonblocking locks; allocation reclamation belongs to the task
        // timer service.
        HardKernelTimerCallback::new(std::boxed::Box::new(move |_| {
            assert!(RtSpinLock::new(()).try_lock().is_none());
            assert!(
                Mutex::new(()).try_lock().is_none(),
                "sleeping mutex trylock must reject hard IRQ"
            );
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
    assert!(!semaphore.try_down());
}
