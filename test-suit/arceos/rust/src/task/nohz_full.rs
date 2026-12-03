use std::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use ax_std::os::arceos::{
    api::time::ax_monotonic_time,
    diagnostics::active_scheduler_tick_stopped,
    task::{
        sched::{CpuId, CpuSet, RtPriority, SchedulePolicy},
        thread::{ThreadBuilder, current::set_current_thread_affinity},
        time::{
            MonotonicDeadline,
            hard_timer::{
                HardKernelTimerAction, HardKernelTimerCallback,
                register_hard_restartable_kernel_timer,
            },
        },
    },
};

pub fn run() -> crate::TestResult {
    static TIMER_FIRED: AtomicBool = AtomicBool::new(false);
    static FIFO_READY: AtomicBool = AtomicBool::new(false);
    static CHECK_RESTART: AtomicBool = AtomicBool::new(false);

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
        .spawn(|| {
            // Let the secondary's Fair bootstrap task finish retiring even
            // when this higher-priority thread reached the CPU first.
            thread::sleep(Duration::from_millis(20));
            assert!(
                active_scheduler_tick_stopped(),
                "a running FIFO on the configured CPU must stop its periodic tick"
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
            let start = Instant::now();
            while !TIMER_FIRED.load(Ordering::Acquire) {
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "one-shot IRQ was lost"
                );
                spin_loop();
            }
            assert!(active_scheduler_tick_stopped());
            FIFO_READY.store(true, Ordering::Release);
            while !CHECK_RESTART.load(Ordering::Acquire) {
                spin_loop();
            }
            assert!(
                !active_scheduler_tick_stopped(),
                "remote Fair enqueue must restart the tick without preempting FIFO"
            );
        })
        .unwrap();
    let start = Instant::now();
    while !FIFO_READY.load(Ordering::Acquire) {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "FIFO probe did not start"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Fair cannot preempt the FIFO worker. It must still cause an owner kick
    // that reprograms the tick while FIFO keeps running without yielding.
    let fair = ThreadBuilder::new("nohz-fair".into())
        .affinity(target)
        .spawn(|| assert!(!active_scheduler_tick_stopped()))
        .unwrap();
    thread::sleep(Duration::from_millis(40));
    CHECK_RESTART.store(true, Ordering::Release);
    assert_eq!(fifo.join().unwrap(), 0);
    assert_eq!(fair.join().unwrap(), 0);
    set_current_thread_affinity(CpuSet::all(cpu_count)).unwrap();
    Ok(())
}
