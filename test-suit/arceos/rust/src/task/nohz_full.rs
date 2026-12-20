use std::{
    hint::spin_loop,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    diagnostics::active_scheduler_tick_stopped,
    task::{
        runtime::service::{SchedulerTickCpuTime, SchedulerTickGate, SchedulerTickWorkDisposition},
        sched::{CpuId, CpuSet, RtPriority, SchedulePolicy},
        thread::{
            SwitchReason, ThreadBuilder, ThreadExtension, ThreadExtensionOps, ThreadId,
            current::set_current_thread_affinity,
        },
        time::{
            MonotonicDeadline,
            hard_timer::{
                HardKernelTimerAction, HardKernelTimerCallback,
                register_hard_restartable_kernel_timer,
            },
        },
    },
};

const PROGRESS_TIMEOUT: Duration = Duration::from_secs(2);

fn wait_until(mut ready: impl FnMut() -> bool, mut backoff: impl FnMut(), failure: &str) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < PROGRESS_TIMEOUT, "{failure}");
        backoff();
    }
}

fn pause_to_allow_scheduling() {
    thread::sleep(Duration::from_millis(1));
}

fn tick_restarted_by_owner() -> bool {
    // Keep the diagnostic's IRQ-save guard nested in a raw IRQ-off scope.
    // Its exit must not service scheduler work on behalf of the remote IPI.
    ax_cpu::interrupt::disable_irqs();
    let restarted = !active_scheduler_tick_stopped();
    ax_cpu::interrupt::enable_irqs();
    restarted
}

pub fn run() -> crate::TestResult {
    static TIMER_FIRED: AtomicBool = AtomicBool::new(false);
    static FIFO_READY: AtomicBool = AtomicBool::new(false);
    static FAIR_ENQUEUED: AtomicBool = AtomicBool::new(false);

    let cpu_count = ax_std::os::arceos::task::sched::cpu_topology_len().unwrap();
    assert!(
        cpu_count >= 2,
        "adaptive tick probe needs two scheduler CPUs"
    );
    let mut observer = CpuSet::empty(cpu_count);
    assert!(observer.insert(CpuId::new(0)));
    set_current_thread_affinity(observer).unwrap();
    assert!(!active_scheduler_tick_stopped());

    let mut target = CpuSet::empty(cpu_count);
    assert!(target.insert(CpuId::new(1)));
    let fifo = ThreadBuilder::new("nohz-fifo".into())
        .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
        .affinity(target.clone())
        .extension(extension())
        .spawn(|| {
            // Let the secondary bootstrap retire if it is still runnable.
            // The local stopped state confirms no Fair task remains in this rq.
            wait_until(
                active_scheduler_tick_stopped,
                pause_to_allow_scheduling,
                "a FIFO with a lifecycle-only extension must stop its periodic tick",
            );
            // SAFETY: this hard callback only publishes one atomic flag.
            let callback = unsafe {
                HardKernelTimerCallback::new(Box::new(|_| {
                    TIMER_FIRED.store(true, Ordering::Release);
                    HardKernelTimerAction::Complete
                }))
            };
            register_hard_restartable_kernel_timer(
                MonotonicDeadline::from_duration(ax_monotonic_time() + Duration::from_millis(25)),
                callback,
            )
            .unwrap();
            wait_until(
                || TIMER_FIRED.load(Ordering::Acquire),
                spin_loop,
                "one-shot IRQ was lost",
            );
            assert!(active_scheduler_tick_stopped());
            FIFO_READY.store(true, Ordering::Release);
            wait_until(
                || FAIR_ENQUEUED.load(Ordering::Acquire) && tick_restarted_by_owner(),
                spin_loop,
                "remote Fair enqueue must restart the tick without preempting FIFO",
            );
        })
        .unwrap();
    wait_until(
        || FIFO_READY.load(Ordering::Acquire),
        pause_to_allow_scheduling,
        "FIFO probe did not start",
    );

    // Fair cannot preempt the FIFO worker. It must still cause an owner kick
    // that reprograms the tick while FIFO keeps running without yielding.
    let fair = ThreadBuilder::new("nohz-fair".into())
        .affinity(target.clone())
        .spawn(|| assert!(!active_scheduler_tick_stopped()))
        .unwrap();
    FAIR_ENQUEUED.store(true, Ordering::Release);
    assert_eq!(fifo.join().unwrap(), 0);
    assert_eq!(fair.join().unwrap(), 0);
    check_tick_services(target);
    set_current_thread_affinity(CpuSet::all(cpu_count)).unwrap();
    Ok(())
}

fn check_tick_services(target: CpuSet) {
    let policy = SchedulePolicy::fifo(RtPriority::new(80).unwrap());
    let accounting = Arc::new(SchedulerTickCpuTime::new());
    let accounting_fifo = ThreadBuilder::new("nohz-tick-accounting".into())
        .policy(policy)
        .affinity(target.clone())
        .extension(extension().with_scheduler_tick_cpu_time(accounting.clone()))
        .spawn(move || {
            assert!(!active_scheduler_tick_stopped());
            let start = Instant::now();
            while accounting.snapshot().system_ns() == 0 {
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "required CPU-time ticks were lost"
                );
                spin_loop();
            }
        })
        .unwrap();
    assert_eq!(accounting_fifo.join().unwrap(), 0);

    let gate = Arc::new(SchedulerTickGate::new());
    // SAFETY: the task-work callback ignores its data and always completes.
    let extension = unsafe { extension().with_scheduler_tick_work(gate.clone(), tick_work) };
    let tick_work_fifo = ThreadBuilder::new("nohz-tick-work".into())
        .policy(policy)
        .affinity(target)
        .extension(extension)
        .spawn(move || {
            // Enabling this gate does not itself notify the CPU to restart a
            // tick, so the registered capability must retain the tick.
            assert!(!active_scheduler_tick_stopped());
            gate.set_enabled(true);
            assert!(!active_scheduler_tick_stopped());
        })
        .unwrap();
    assert_eq!(tick_work_fifo.join().unwrap(), 0);
}

fn extension() -> ThreadExtension {
    static OPS: ThreadExtensionOps = ThreadExtensionOps {
        on_switch_in: switch_in,
        on_switch_out: switch_out,
        on_exit: event,
        on_deadline_overrun: event,
        drop: drop_data,
    };
    // SAFETY: all callbacks ignore their arguments and hold no owned data.
    unsafe { ThreadExtension::new(0, &OPS) }
}

unsafe extern "Rust" fn switch_in(_: usize, _: ThreadId, _: SchedulePolicy, _: u64) {}
unsafe extern "Rust" fn switch_out(_: usize, _: ThreadId, _: SwitchReason) {}
unsafe extern "Rust" fn event(_: usize, _: ThreadId) {}
unsafe extern "Rust" fn drop_data(_: usize) {}
unsafe extern "Rust" fn tick_work(_: usize, _: ThreadId, _: u64) -> SchedulerTickWorkDisposition {
    SchedulerTickWorkDisposition::Complete
}
