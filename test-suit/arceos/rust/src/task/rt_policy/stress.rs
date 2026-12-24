use std::{
    hint,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ax_std::os::arceos::{
    api::{
        task::{self as api, AxCpuMask, AxWaitQueueHandle, ax_set_current_affinity},
        time::ax_monotonic_time,
    },
    task::sched::{RtPriority, SchedulePolicy},
};

const PERIOD: Duration = Duration::from_millis(10);
const WORK: Duration = Duration::from_micros(200);
const SAMPLE_COUNT: usize = 200;
const WATCHDOG: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Default)]
struct Sample {
    wakeup_delay_ns: u64,
    response_time_ns: u64,
    already_due: bool,
}

pub(super) fn run() -> crate::TestResult {
    let Some(tick_ms) = option_env!("AX_SCHEDULER_TICK_MS") else {
        panic!("axbuild must supply the scheduler tick for the stress experiment");
    };
    ax_set_current_affinity(AxCpuMask::one_shot(0)).unwrap();
    let ready = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let start_wait = Arc::new(AxWaitQueueHandle::new());
    let owner = Arc::new(AtomicUsize::new(usize::MAX));
    let progress = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
    let mut competitors = Vec::new();

    for index in 0..2 {
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let stop = Arc::clone(&stop);
        let owner = Arc::clone(&owner);
        let progress = Arc::clone(&progress);
        competitors.push(
            ax_std::thread::Builder::new()
                .name(std::format!("rt-stress-rr-{index}"))
                .policy(
                    SchedulePolicy::round_robin_with_quantum(
                        RtPriority::new(50).unwrap(),
                        10_000_000,
                    )
                    .unwrap(),
                )
                .spawn(move || {
                    ax_set_current_affinity(AxCpuMask::one_shot(1)).unwrap();
                    ready.fetch_or(1 << index, Ordering::Release);
                    // Voluntary yielding is restricted to preparation.
                    let prepared = Instant::now();
                    while !go.load(Ordering::Acquire) {
                        assert!(prepared.elapsed() < WATCHDOG, "stress start stalled");
                        thread::yield_now();
                    }
                    let started = Instant::now();
                    let mut turns = 0_u64;
                    while !stop.load(Ordering::Acquire) && started.elapsed() < WATCHDOG {
                        // These counters publish no other memory. Both peers
                        // stay on CPU1; only a peer can change the last owner.
                        if owner.swap(index, Ordering::Relaxed) != index {
                            turns += 1;
                        }
                        for _ in 0..256 {
                            hint::spin_loop();
                        }
                        progress[index].fetch_add(1, Ordering::Relaxed);
                    }
                    (turns, stop.load(Ordering::Acquire))
                })
                .expect("application Builder must create RR stress peers"),
        );
    }

    let periodic = {
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let stop = Arc::clone(&stop);
        let start_wait = Arc::clone(&start_wait);
        let progress = Arc::clone(&progress);
        ax_std::thread::Builder::new()
            .name("rt-stress-periodic".into())
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
            .spawn(move || {
                ax_set_current_affinity(AxCpuMask::one_shot(1)).unwrap();
                let mut samples = [Sample::default(); SAMPLE_COUNT];
                ready.fetch_or(0b100, Ordering::Release);
                api::ax_wait_queue_wait_until(&start_wait, || go.load(Ordering::Acquire), None);
                let before = progress
                    .each_ref()
                    .map(|value| value.load(Ordering::Relaxed));
                let mut release = ax_monotonic_time() + PERIOD;
                for sample in &mut samples {
                    sample.already_due = ax_monotonic_time() >= release;
                    api::ax_sleep_until(release);
                    let started = ax_monotonic_time();
                    assert!(started >= release, "absolute sleep returned before release");
                    sample.wakeup_delay_ns = nanos(started - release);
                    let finish_work = started + WORK;
                    while ax_monotonic_time() < finish_work {
                        hint::spin_loop();
                    }
                    sample.response_time_ns = nanos(ax_monotonic_time() - release);
                    release += PERIOD;
                }
                let after = progress
                    .each_ref()
                    .map(|value| value.load(Ordering::Relaxed));
                stop.store(true, Ordering::Release);
                (samples, [after[0] - before[0], after[1] - before[1]])
            })
            .expect("application Builder must create periodic FIFO stress task")
    };

    super::wait_until(
        || ready.load(Ordering::Acquire) == 0b111,
        "stress tasks did not become ready",
    );
    // The predicate makes an early notification safe: a task that has not
    // parked yet observes go instead of sleeping. No probe wake is needed.
    go.store(true, Ordering::Release);
    api::ax_wait_queue_wake(&start_wait, 1);
    let (samples, progress) = periodic.join().expect("periodic stress task must exit");
    stop.store(true, Ordering::Release);
    let peers = competitors
        .into_iter()
        .map(|worker| worker.join().expect("RR stress peer must exit"))
        .collect::<Vec<_>>();

    let mut delays = samples.map(|sample| sample.wakeup_delay_ns);
    delays.sort_unstable();
    let percentile = |percent: usize| delays[(SAMPLE_COUNT * percent).div_ceil(100) - 1];
    let misses = samples
        .iter()
        .filter(|sample| sample.response_time_ns > nanos(PERIOD))
        .count();
    let already_due = samples.iter().filter(|sample| sample.already_due).count();
    println!(
        "RT_STRESS_QEMU samples={SAMPLE_COUNT} cpu=1 fifo_priority=80 rr_priority=50 \
         quantum_ns=10000000 period_ns={} work_ns={} tick_ms={} clock_hz={} p50_ns={} p95_ns={} \
         p99_ns={} max_ns={} deadline_misses={misses} already_due={already_due} rr_turns_a={} \
         rr_turns_b={} rr_blocks_a={} rr_blocks_b={}",
        nanos(PERIOD),
        nanos(WORK),
        tick_ms,
        ax_hal::time::nanos_to_ticks(1_000_000_000),
        percentile(50),
        percentile(95),
        percentile(99),
        delays[SAMPLE_COUNT - 1],
        peers[0].0,
        peers[1].0,
        progress[0],
        progress[1]
    );
    // Preserve chronological raw observations for independent recomputation when requested.
    // All serial output and sorting happen after the competitors have exited.
    if matches!(option_env!("RT_STRESS_SAMPLES"), Some("1" | "true")) {
        for (index, sample) in samples.iter().enumerate() {
            println!(
                "RT_STRESS_SAMPLE index={index} delay_ns={} response_ns={} already_due={}",
                sample.wakeup_delay_ns, sample.response_time_ns, sample.already_due
            );
        }
    }
    assert!(
        peers.iter().all(|peer| peer.1),
        "RR stress watchdog expired"
    );
    assert!(
        progress.iter().all(|value| *value > 0),
        "both peers must progress during sampling"
    );
    assert!(
        peers.iter().all(|peer| peer.0 >= 3),
        "RR peers must repeatedly rotate without yielding"
    );
    Ok(())
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).expect("stress interval must fit u64 nanoseconds")
}
