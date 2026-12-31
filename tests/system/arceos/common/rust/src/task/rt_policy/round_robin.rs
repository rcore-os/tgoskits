use std::{
    hint,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use ax_std::os::arceos::{
    api::task::{self as api, AxWaitQueueHandle},
    guard::PreemptIrqSaveGuard,
    task::{
        runtime::service::SchedulerTickCpuTime,
        sched::{RtPriority, SchedulePolicy},
        thread::{
            SwitchReason, ThreadExtension, ThreadExtensionOps, ThreadHandle, ThreadId,
            current::{current_thread_id, set_current_thread_affinity},
        },
    },
};

const RR_PRIORITY: u8 = 50;
const PREPARER_PRIORITY: u8 = 60;
const DYNAMIC_OLD_CONSUME_TICKS: u64 = 5;

static CREATION_LATCHED_NS: AtomicU64 = AtomicU64::new(u64::MAX);
static DYNAMIC_WAIT: AxWaitQueueHandle = AxWaitQueueHandle::new();
static DYNAMIC_GO: AtomicBool = AtomicBool::new(false);
static DYNAMIC_PEER_BLOCKED: AtomicBool = AtomicBool::new(false);
static DYNAMIC_STOP: AtomicBool = AtomicBool::new(false);
static DYNAMIC_FAILED: AtomicBool = AtomicBool::new(false);
static DYNAMIC_BASELINE_NS: AtomicU64 = AtomicU64::new(0);
static DYNAMIC_CONSUMED_TICKS: AtomicU64 = AtomicU64::new(0);
static DYNAMIC_WAKE_DELTA_TICKS: AtomicU64 = AtomicU64::new(0);
static DYNAMIC_ADVANCED_NS: AtomicU64 = AtomicU64::new(u64::MAX);

pub(super) fn run() -> crate::TestResult {
    use std::{
        println,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread, time,
        vec::Vec,
    };

    use ax_std::os::arceos::api::task::{AxCpuMask, ax_set_current_affinity};
    ax_set_current_affinity(AxCpuMask::one_shot(0)).unwrap();
    let policy = SchedulePolicy::round_robin_with_quantum(RtPriority::new(50).unwrap(), 10_000_000)
        .expect("application RR quantum must be nonzero");
    let ready = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for index in 0..2 {
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let seen = Arc::clone(&seen);
        let failed = Arc::clone(&failed);
        workers.push(
            ax_std::thread::Builder::new()
                .name(std::format!("rr-gated-{index}"))
                .policy(policy)
                .affinity(AxCpuMask::one_shot(1))
                .spawn(move || {
                    assert!(ax_cpu::interrupt::irqs_enabled());
                    let current = ThreadHandle::lookup(current_thread_id().unwrap()).unwrap();
                    assert_eq!(
                        current.base_policy(),
                        policy,
                        "application RR policy was lost"
                    );
                    ready.fetch_or(1 << index, Ordering::Release);
                    // Voluntary yielding belongs only to test preparation. Both
                    // equal-priority RR tasks must exist before measuring rotation.
                    while !go.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                    seen.fetch_or(1 << index, Ordering::Release);
                    let started = time::Instant::now();
                    while seen.load(Ordering::Acquire) != 3 {
                        if started.elapsed() > time::Duration::from_secs(2) {
                            failed.store(true, Ordering::Release);
                            break;
                        }
                        core::hint::spin_loop();
                    }
                })
                .unwrap(),
        );
    }
    let started = time::Instant::now();
    while ready.load(Ordering::Acquire) != 3 {
        assert!(
            started.elapsed() < time::Duration::from_secs(3),
            "both RR workers must be published and ready"
        );
        thread::yield_now();
    }
    go.store(true, Ordering::Release);
    for worker in workers {
        worker.join().unwrap();
    }
    println!(
        "RR_APP_ROTATION quantum_ns=10000000 cpu=1 RR_GATED_READY={} SEEN={} FAILED={}",
        ready.load(Ordering::Acquire),
        seen.load(Ordering::Acquire),
        failed.load(Ordering::Acquire)
    );
    if failed.load(Ordering::Acquire) {
        return Err("ready RR peer did not run without voluntary yield");
    }

    let tick_ns = scheduler_tick_ns();
    let cpu_count = ax_std::os::arceos::task::sched::cpu_topology_len().unwrap();
    assert!(
        cpu_count >= 3,
        "RR quantum regression requires at least three CPUs"
    );
    creation_quantum_switches(tick_ns, tick_ns / 2, 1, cpu_count)?;
    creation_quantum_switches(tick_ns, 2 * tick_ns + tick_ns / 2, 3, cpu_count)?;
    running_quantum_replacement(tick_ns, cpu_count)?;
    priority_change_preserves_slice(tick_ns, cpu_count, false);
    priority_change_preserves_slice(tick_ns, cpu_count, true);
    Ok(())
}

fn scheduler_tick_ns() -> u64 {
    let Some(configured) = option_env!("AX_SCHEDULER_TICK_MS") else {
        panic!("axbuild must pass the configured scheduler tick to the test build");
    };
    configured
        .parse::<u64>()
        .expect("axbuild must pass a normalized scheduler tick")
        .checked_mul(1_000_000)
        .expect("scheduler tick must fit nanoseconds")
}

fn rr_priority(priority: u8) -> RtPriority {
    RtPriority::new(priority).expect("RR test priority must be valid")
}

/// Creates two equal-priority RR peers while a higher-priority preparer holds
/// the CPU, then lets the leader run its first slice with the peer already
/// queued. The peer latches the leader's tick total in its first IRQ-off
/// switch-in hook, before a pending tick can rotate the peer's own slice.
fn creation_quantum_switches(
    tick_ns: u64,
    quantum_ns: u64,
    expected_ticks: u64,
    cpu_count: usize,
) -> crate::TestResult {
    let expected_ns = expected_ticks
        .checked_mul(tick_ns)
        .expect("expected created quantum must fit nanoseconds");
    CREATION_LATCHED_NS.store(u64::MAX, Ordering::Release);
    let leader_accounting = Arc::new(SchedulerTickCpuTime::new());
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let policy = SchedulePolicy::round_robin_with_quantum(rr_priority(RR_PRIORITY), quantum_ns)
        .expect("created quantum must be nonzero");

    set_current_thread_affinity(super::single_cpu(cpu_count, 1))
        .expect("RR creation preparer must pin to the worker CPU");
    let current =
        ThreadHandle::lookup(current_thread_id().expect("preparer must have an identity"))
            .expect("preparer thread must be published");
    let saved_policy = current.base_policy();
    current
        .set_policy(SchedulePolicy::fifo(rr_priority(PREPARER_PRIORITY)))
        .expect("RR creation preparer must outrank its workers");

    let leader = {
        let stop = Arc::clone(&stop);
        let failed = Arc::clone(&failed);
        ax_std::os::arceos::thread::builder(std::format!("rr-created-leader-{expected_ticks}"))
            .policy(policy)
            .affinity(super::single_cpu(cpu_count, 1))
            .extension(accounting_extension(Arc::clone(&leader_accounting)))
            .spawn(move || {
                let started = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    if started.elapsed() > super::PROGRESS_TIMEOUT {
                        failed.store(true, Ordering::Release);
                        break;
                    }
                    hint::spin_loop();
                }
            })
            .expect("created-quantum RR leader must spawn")
    };
    let peer = {
        let stop = Arc::clone(&stop);
        let failed = Arc::clone(&failed);
        ax_std::os::arceos::thread::builder(std::format!("rr-created-peer-{expected_ticks}"))
            .policy(policy)
            .affinity(super::single_cpu(cpu_count, 1))
            .extension(creation_peer_extension(Arc::clone(&leader_accounting)))
            .spawn(move || {
                let advanced = CREATION_LATCHED_NS.load(Ordering::Acquire);
                if advanced != expected_ns {
                    failed.store(true, Ordering::Release);
                }
                stop.store(true, Ordering::Release);
            })
            .expect("created-quantum RR peer must spawn")
    };
    current
        .set_policy(saved_policy)
        .expect("RR creation preparer must restore its saved policy");
    leader.join().expect("created-quantum RR leader must exit");
    peer.join().expect("created-quantum RR peer must exit");
    set_current_thread_affinity(super::single_cpu(cpu_count, 0))
        .expect("RR creation check must restore CPU 0 affinity");

    let advanced = CREATION_LATCHED_NS.load(Ordering::Acquire);
    println!(
        "RR creation quantum: configured_ns={quantum_ns} tick_ns={tick_ns} \
         expected_ticks={expected_ticks} expected_ns={expected_ns} advanced_ns={advanced} \
         advanced_ticks={}",
        advanced / tick_ns
    );
    if failed.load(Ordering::Acquire) || advanced != expected_ns {
        return Err("created RR thread did not rotate at its configured quantum");
    }
    Ok(())
}

/// Lets a running RR thread consume part of its old quantum, commits a new
/// quantum from its own context under an IRQ-save guard, then wakes a blocked
/// equal-priority peer. The peer's first tick total proves the switch came from
/// a full new budget rather than the old remainder or a policy-update preemption.
fn running_quantum_replacement(tick_ns: u64, cpu_count: usize) -> crate::TestResult {
    let old_quantum_ns = 25 * tick_ns / 2;
    let new_quantum_ns = 19 * tick_ns / 2;
    let old_ticks = old_quantum_ns.div_ceil(tick_ns);
    let new_ticks = new_quantum_ns.div_ceil(tick_ns);
    let expected_ns = new_ticks
        .checked_mul(tick_ns)
        .expect("expected running quantum must fit nanoseconds");
    let new_policy =
        SchedulePolicy::round_robin_with_quantum(rr_priority(RR_PRIORITY), new_quantum_ns)
            .expect("new running quantum must be nonzero");

    DYNAMIC_GO.store(false, Ordering::Release);
    DYNAMIC_PEER_BLOCKED.store(false, Ordering::Release);
    DYNAMIC_STOP.store(false, Ordering::Release);
    DYNAMIC_FAILED.store(false, Ordering::Release);
    DYNAMIC_BASELINE_NS.store(0, Ordering::Release);
    DYNAMIC_CONSUMED_TICKS.store(0, Ordering::Release);
    DYNAMIC_WAKE_DELTA_TICKS.store(0, Ordering::Release);
    DYNAMIC_ADVANCED_NS.store(u64::MAX, Ordering::Release);
    let leader_accounting = Arc::new(SchedulerTickCpuTime::new());

    set_current_thread_affinity(super::single_cpu(cpu_count, 1))
        .expect("RR running-quantum preparer must pin to the worker CPU");
    let current =
        ThreadHandle::lookup(current_thread_id().expect("preparer must have an identity"))
            .expect("preparer thread must be published");
    let saved_policy = current.base_policy();
    current
        .set_policy(SchedulePolicy::fifo(rr_priority(PREPARER_PRIORITY)))
        .expect("RR running-quantum preparer must outrank its workers");

    let peer = {
        let leader_accounting = Arc::clone(&leader_accounting);
        ax_std::os::arceos::thread::builder("rr-running-peer".into())
            .policy(
                SchedulePolicy::round_robin_with_quantum(rr_priority(RR_PRIORITY), old_quantum_ns)
                    .expect("old running quantum must be nonzero"),
            )
            .affinity(super::single_cpu(cpu_count, 1))
            .extension(blocked_extension())
            .spawn(move || {
                // No natural timeout: the leader must wake this peer.
                api::ax_wait_queue_wait_until(
                    &DYNAMIC_WAIT,
                    || DYNAMIC_GO.load(Ordering::Acquire),
                    None,
                );
                let baseline = DYNAMIC_BASELINE_NS.load(Ordering::Acquire);
                let advanced = leader_accounting
                    .snapshot()
                    .system_ns()
                    .saturating_sub(baseline);
                DYNAMIC_ADVANCED_NS.store(advanced, Ordering::Release);
                if advanced != expected_ns {
                    DYNAMIC_FAILED.store(true, Ordering::Release);
                }
                DYNAMIC_STOP.store(true, Ordering::Release);
            })
            .expect("running-quantum RR peer must spawn")
    };
    let leader = {
        let leader_accounting = Arc::clone(&leader_accounting);
        ax_std::os::arceos::thread::builder("rr-running-leader".into())
            .policy(
                SchedulePolicy::round_robin_with_quantum(rr_priority(RR_PRIORITY), old_quantum_ns)
                    .expect("old running quantum must be nonzero"),
            )
            .affinity(super::single_cpu(cpu_count, 1))
            .extension(accounting_extension(Arc::clone(&leader_accounting)))
            .spawn(move || {
                if !DYNAMIC_PEER_BLOCKED.load(Ordering::Acquire) {
                    println!(
                        "RR running quantum: peer did not block before the leader's first slice"
                    );
                    DYNAMIC_FAILED.store(true, Ordering::Release);
                    DYNAMIC_GO.store(true, Ordering::Release);
                    let _ = api::ax_wait_queue_wake(&DYNAMIC_WAIT, 1);
                    DYNAMIC_STOP.store(true, Ordering::Release);
                    return;
                }
                let entered = leader_accounting.snapshot().system_ns();
                let started = Instant::now();
                while leader_accounting.snapshot().system_ns() - entered
                    < DYNAMIC_OLD_CONSUME_TICKS * tick_ns
                {
                    if started.elapsed() > super::PROGRESS_TIMEOUT {
                        println!(
                            "RR running quantum: leader could not consume \
                             {DYNAMIC_OLD_CONSUME_TICKS} old ticks"
                        );
                        DYNAMIC_FAILED.store(true, Ordering::Release);
                        break;
                    }
                    hint::spin_loop();
                }
                // No tick may land between the baseline read and the policy
                // commit, otherwise the measured remainder is unknown. Rate
                // limits, waits, and printing stay outside the guard.
                let (baseline, consumed, commit_result) = {
                    let _irq = PreemptIrqSaveGuard::new();
                    let baseline = leader_accounting.snapshot().system_ns();
                    let consumed = baseline / tick_ns;
                    DYNAMIC_BASELINE_NS.store(baseline, Ordering::Release);
                    DYNAMIC_CONSUMED_TICKS.store(consumed, Ordering::Release);
                    let result = if baseline.is_multiple_of(tick_ns)
                        && consumed >= DYNAMIC_OLD_CONSUME_TICKS
                        && consumed < old_ticks
                    {
                        current_thread_id()
                            .map_err(|_| "leader lost its thread identity")
                            .and_then(|id| {
                                ThreadHandle::lookup(id)
                                    .map_err(|_| "leader thread is not published")
                            })
                            .and_then(|thread| {
                                thread
                                    .set_policy(new_policy)
                                    .map_err(|_| "running RR leader rejected its new quantum")
                            })
                    } else {
                        Err("invalid old-budget consumption")
                    };
                    (baseline, consumed, result)
                };
                let committed = commit_result.is_ok();
                if let Err(reason) = commit_result {
                    println!(
                        "RR running quantum: {reason} baseline_ns={baseline} \
                         consumed_ticks={consumed} \
                         allowed={DYNAMIC_OLD_CONSUME_TICKS}..{old_ticks}"
                    );
                    DYNAMIC_FAILED.store(true, Ordering::Release);
                }
                // The guard exit processed the policy-update reschedule while
                // the peer was still blocked. Wake it only after that point.
                DYNAMIC_GO.store(true, Ordering::Release);
                let woken = api::ax_wait_queue_wake(&DYNAMIC_WAIT, 1);
                let baseline = DYNAMIC_BASELINE_NS.load(Ordering::Acquire);
                let consumed = DYNAMIC_CONSUMED_TICKS.load(Ordering::Acquire);
                let wake_delta = leader_accounting
                    .snapshot()
                    .system_ns()
                    .saturating_sub(baseline)
                    / tick_ns;
                DYNAMIC_WAKE_DELTA_TICKS.store(wake_delta, Ordering::Release);
                if committed && (woken != 1 || wake_delta >= old_ticks - consumed) {
                    println!(
                        "RR running quantum: peer missed the enqueue window woken={woken} \
                         wake_delta_ticks={wake_delta} old_remaining_ticks={}",
                        old_ticks - consumed
                    );
                    DYNAMIC_FAILED.store(true, Ordering::Release);
                }
                let started = Instant::now();
                while !DYNAMIC_STOP.load(Ordering::Acquire) {
                    if started.elapsed() > super::PROGRESS_TIMEOUT {
                        println!(
                            "RR running quantum: peer never ran after the leader's budget expired"
                        );
                        DYNAMIC_FAILED.store(true, Ordering::Release);
                        let _ = api::ax_wait_queue_wake(&DYNAMIC_WAIT, 1);
                        break;
                    }
                    hint::spin_loop();
                }
            })
            .expect("running-quantum RR leader must spawn")
    };
    current
        .set_policy(saved_policy)
        .expect("RR running-quantum preparer must restore its saved policy");
    peer.join().expect("running-quantum RR peer must exit");
    leader.join().expect("running-quantum RR leader must exit");
    set_current_thread_affinity(super::single_cpu(cpu_count, 0))
        .expect("RR running-quantum check must restore CPU 0 affinity");

    let advanced = DYNAMIC_ADVANCED_NS.load(Ordering::Acquire);
    println!(
        "RR running quantum: old_ns={old_quantum_ns} new_ns={new_quantum_ns} tick_ns={tick_ns} \
         old_ticks={old_ticks} new_ticks={new_ticks} expected_ns={expected_ns} consumed_ticks={} \
         wake_delta_ticks={} peer_blocked={} advanced_ns={advanced} advanced_ticks={}",
        DYNAMIC_CONSUMED_TICKS.load(Ordering::Acquire),
        DYNAMIC_WAKE_DELTA_TICKS.load(Ordering::Acquire),
        DYNAMIC_PEER_BLOCKED.load(Ordering::Acquire),
        advanced / tick_ns
    );
    if DYNAMIC_FAILED.load(Ordering::Acquire) || advanced != expected_ns {
        return Err("running RR set_policy did not start a full configured quantum");
    }
    Ok(())
}

/// The first switch to a same-priority peer must occur at the original
/// tick boundary. Under PI the peer is already a peer before the change.
fn priority_change_preserves_slice(tick_ns: u64, cpu_count: usize, inherit: bool) {
    use ax_std::os::arceos::{sync::Mutex, thread::builder};

    let quantum = 20 * tick_ns;
    let rr = move |p| SchedulePolicy::round_robin_with_quantum(rr_priority(p), quantum).unwrap();
    let accounting = Arc::new(SchedulerTickCpuTime::new());
    CREATION_LATCHED_NS.store(u64::MAX, Ordering::Release);
    static COMMITS: AtomicU64 = AtomicU64::new(0);
    COMMITS.store(0, Ordering::Relaxed);
    // SAFETY: the callback ignores the extension data and only increments a
    // static counter. Each leader exits before the next case uses the counter.
    let extension = unsafe {
        accounting_extension(Arc::clone(&accounting)).with_running_policy_applied_hook(
            |_, _, _, _| {
                COMMITS.fetch_add(1, Ordering::Relaxed);
            },
        )
    };
    let leader = builder("rr-priority".into())
        .affinity(super::single_cpu(cpu_count, 1))
        .policy(rr(if inherit { 20 } else { 60 }))
        .extension(extension)
        .spawn(move || {
            let current = super::current_thread_handle().unwrap();
            let mutex = Arc::new(Mutex::new(()));
            let guard = mutex.lock();
            let donor = inherit.then(|| {
                let mutex = Arc::clone(&mutex);
                let waiter = builder("rr-donor".into())
                    .affinity(super::single_cpu(cpu_count, 1))
                    .policy(SchedulePolicy::fifo(rr_priority(50)))
                    .spawn(move || drop(mutex.lock()))
                    .unwrap();
                assert!(super::wait_for_preemption(
                    || current.effective_policy() == rr(50)
                ));
                waiter
            });
            let peer = builder("rr-priority-peer".into())
                .affinity(super::single_cpu(cpu_count, 1))
                .policy(rr(50))
                .extension(creation_peer_extension(Arc::clone(&accounting)))
                .spawn(|| {})
                .unwrap();

            assert!(super::wait_for_preemption(|| accounting
                .snapshot()
                .system_ns()
                >= 5 * tick_ns));
            let priority = if inherit { 30 } else { 50 };
            {
                let _irq = PreemptIrqSaveGuard::new();
                assert!(accounting.snapshot().system_ns() < quantum);
                ax_std::thread::set_current_priority(priority).unwrap();
                ax_std::thread::set_current_priority(priority).unwrap();
                current.set_policy(current.base_policy()).unwrap();
                assert_eq!(COMMITS.load(Ordering::Relaxed), 1);
                assert_eq!(current.effective_policy(), rr(50));
            }
            assert!(super::wait_for_preemption(|| CREATION_LATCHED_NS
                .load(Ordering::Acquire)
                != u64::MAX));
            assert_eq!(CREATION_LATCHED_NS.load(Ordering::Acquire), quantum);
            peer.join().unwrap();
            if inherit {
                current.set_priority(70).unwrap();
                assert_eq!(current.effective_policy(), rr(70));
                current.set_priority(30).unwrap();
                assert_eq!(current.effective_policy(), rr(50));
            }
            drop(guard);
            if let Some(waiter) = donor {
                waiter.join().unwrap();
                assert_eq!(current.effective_policy(), rr(30));
            }
        })
        .unwrap();
    leader.join().unwrap();
    println!("RR priority change: inherited={inherit} first_peer_ns={quantum}");
}

fn accounting_extension(accounting: Arc<SchedulerTickCpuTime>) -> ThreadExtension {
    // SAFETY: callbacks ignore the opaque value and own no allocation. The
    // capability retains its own Arc lifetime.
    unsafe { ThreadExtension::new(0, &ACCOUNTING_OPS) }.with_scheduler_tick_cpu_time(accounting)
}

fn blocked_extension() -> ThreadExtension {
    // SAFETY: the switch callback only publishes one atomic flag; it cannot
    // block, allocate, or re-enter the scheduler.
    unsafe { ThreadExtension::new(0, &BLOCKED_OPS) }
}

fn creation_peer_extension(accounting: Arc<SchedulerTickCpuTime>) -> ThreadExtension {
    let data = Box::into_raw(Box::new(accounting)) as usize;
    // SAFETY: CREATION_PEER_OPS reads the boxed Arc in switch-in context and
    // releases exactly this allocation in its drop callback.
    unsafe { ThreadExtension::new(data, &CREATION_PEER_OPS) }
}

/// # Safety
/// No additional preconditions; this callback ignores all arguments.
unsafe extern "Rust" fn noop_switch_in(_: usize, _: ThreadId, _: SchedulePolicy, _: u64) {}

/// # Safety
/// `data` must be the `Box<Arc<SchedulerTickCpuTime>>` owned by this extension.
unsafe extern "Rust" fn creation_peer_switch_in(
    data: usize,
    _: ThreadId,
    _: SchedulePolicy,
    _: u64,
) {
    // SAFETY: the extension retains the boxed Arc until its drop callback.
    let accounting = unsafe { &*(data as *const Arc<SchedulerTickCpuTime>) };
    let advanced = accounting.snapshot().system_ns();
    // Latch only the first dispatch: a pending tick may rotate the peer away
    // before its entry runs, and a later dispatch must not re-sample the leader.
    let _ = CREATION_LATCHED_NS.compare_exchange(
        u64::MAX,
        advanced,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

/// # Safety
/// `data` must be the box allocated by [`creation_peer_extension`].
unsafe extern "Rust" fn creation_peer_drop(data: usize) {
    // SAFETY: this extension uniquely owns the boxed Arc.
    drop(unsafe { Box::from_raw(data as *mut Arc<SchedulerTickCpuTime>) });
}

/// # Safety
/// No additional preconditions; this callback ignores all arguments.
unsafe extern "Rust" fn noop_switch_out(_: usize, _: ThreadId, _: SwitchReason) {}

/// # Safety
/// No additional preconditions; this callback only publishes an atomic flag.
unsafe extern "Rust" fn blocked_switch_out(_: usize, _: ThreadId, reason: SwitchReason) {
    if reason == SwitchReason::Blocked {
        DYNAMIC_PEER_BLOCKED.store(true, Ordering::Release);
    }
}

/// # Safety
/// No additional preconditions; this callback ignores all arguments.
unsafe extern "Rust" fn noop_event(_: usize, _: ThreadId) {}

/// # Safety
/// No additional preconditions; no opaque allocation is owned.
unsafe extern "Rust" fn noop_drop(_: usize) {}

static ACCOUNTING_OPS: ThreadExtensionOps = ThreadExtensionOps {
    on_switch_in: noop_switch_in,
    on_switch_out: noop_switch_out,
    on_exit: noop_event,
    on_deadline_overrun: noop_event,
    drop: noop_drop,
};

static BLOCKED_OPS: ThreadExtensionOps = ThreadExtensionOps {
    on_switch_in: noop_switch_in,
    on_switch_out: blocked_switch_out,
    on_exit: noop_event,
    on_deadline_overrun: noop_event,
    drop: noop_drop,
};

static CREATION_PEER_OPS: ThreadExtensionOps = ThreadExtensionOps {
    on_switch_in: creation_peer_switch_in,
    on_switch_out: noop_switch_out,
    on_exit: noop_event,
    on_deadline_overrun: noop_event,
    drop: creation_peer_drop,
};
