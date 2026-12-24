//! Reproducible Fair/FIFO policy comparison for the real task runtime.
//!
//! This module is enabled only by the dedicated experiment build.  The normal
//! task-policy case keeps its short semantic stress check, while this module
//! runs the same periodic workload under both policies and records every
//! completed sample for an offline reduction.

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
        task::{self as api, AxCpuMask, AxWaitQueueHandle},
        time::ax_monotonic_time,
    },
    task::sched::{FairMode, Nice, RtPriority, SchedulePolicy},
};

const PERIOD: Duration = Duration::from_millis(10);
const DEADLINE: Duration = PERIOD;
// The loop is the workload contract. It is deliberately independent of the
// selected scheduling policy and of elapsed wall-clock time.
const WORK_ITERS: u64 = 32_768;
const PREPARE_WATCHDOG: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum Policy {
    Fair,
    Fifo,
}

impl Policy {
    fn name(self) -> &'static str {
        match self {
            Self::Fair => "fair",
            Self::Fifo => "fifo",
        }
    }

    fn scheduler_policy(self) -> SchedulePolicy {
        match self {
            Self::Fair => SchedulePolicy::fair(Nice::ZERO, FairMode::Normal),
            Self::Fifo => SchedulePolicy::fifo(RtPriority::new(80).unwrap()),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Sample {
    release_ns: u64,
    wakeup_delay_ns: u64,
    response_time_ns: u64,
    already_due: bool,
}

struct RoundResult {
    policy: Policy,
    load: usize,
    repetition: usize,
    expected: usize,
    timed_out: bool,
    samples: Vec<Sample>,
    background_progress: Vec<u64>,
}

struct RoundState {
    ready: AtomicUsize,
    go: AtomicBool,
    stop: AtomicBool,
    done: AtomicBool,
    background_progress: Vec<AtomicU64>,
}

pub(super) fn run() -> crate::TestResult {
    let samples = configured_usize(option_env!("RT_STRESS_SAMPLES"), 20);
    let repeats = configured_usize(option_env!("RT_STRESS_REPEATS"), 1);
    let loads = configured_loads(option_env!("RT_STRESS_LOADS"));
    assert!(
        !loads.is_empty(),
        "RT_STRESS_LOADS must contain at least one load"
    );
    assert!(
        samples <= 10_000 && repeats <= 10,
        "comparison exceeds its bounded experiment budget"
    );
    assert!(
        loads.iter().all(|load| *load <= 8),
        "comparison supports at most eight peers"
    );

    ax_std::os::arceos::api::task::ax_set_current_affinity(AxCpuMask::one_shot(0))
        .expect("comparison controller must run on CPU0");
    println!(
        "RT_STRESS_COMPARISON_CONFIG samples={samples} repeats={repeats} loads={:?} period_ns={} \
         deadline_ns={} work_iters={} cpu=1 background_policy=fair_nice0",
        loads,
        nanos(PERIOD),
        nanos(DEADLINE),
        WORK_ITERS
    );

    let mut incomplete = false;
    for repetition in 0..repeats {
        // Alternating the policy order removes a fixed first-run advantage
        // without selecting a favourable result after the fact.
        let policies = if repetition % 2 == 0 {
            [Policy::Fair, Policy::Fifo]
        } else {
            [Policy::Fifo, Policy::Fair]
        };
        for &load in &loads {
            for &policy in &policies {
                api_console_flush();
                let result = run_round(policy, load, repetition, samples);
                incomplete |= result.timed_out || result.samples.len() != result.expected;
                print_result(&result);
                assert!(
                    result.background_progress.iter().all(|value| *value > 0),
                    "every Fair background peer must progress during sampling"
                );
            }
        }
    }
    ax_std::os::arceos::api::task::ax_set_current_affinity(AxCpuMask::full())
        .expect("comparison controller must restore affinity");
    if incomplete {
        return Err("one or more Fair/FIFO comparison rounds did not complete");
    }
    Ok(())
}

fn api_console_flush() {
    ax_std::os::arceos::api::stdio::ax_console_flush()
        .expect("comparison must drain serial output before sampling");
}

fn run_round(policy: Policy, load: usize, repetition: usize, expected: usize) -> RoundResult {
    let state = Arc::new(RoundState {
        ready: AtomicUsize::new(0),
        go: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        done: AtomicBool::new(false),
        background_progress: (0..load).map(|_| AtomicU64::new(0)).collect(),
    });
    let start_wait = Arc::new(AxWaitQueueHandle::new());
    let mut background = Vec::with_capacity(load);
    for index in 0..load {
        let state = Arc::clone(&state);
        let start_wait = Arc::clone(&start_wait);
        background.push(
            ax_std::thread::Builder::new()
                .name(std::format!("rt-compare-bg-{index}"))
                .policy(SchedulePolicy::fair(Nice::ZERO, FairMode::Normal))
                .spawn(move || {
                    ax_std::os::arceos::api::task::ax_set_current_affinity(AxCpuMask::one_shot(1))
                        .expect("background task must run on CPU1");
                    state.ready.fetch_or(1 << index, Ordering::Release);
                    api::ax_wait_queue_wait_until(
                        &start_wait,
                        || state.go.load(Ordering::Acquire),
                        None,
                    );
                    while !state.stop.load(Ordering::Acquire) {
                        state.background_progress[index].fetch_add(1, Ordering::Relaxed);
                        for _ in 0..64 {
                            hint::spin_loop();
                        }
                    }
                })
                .expect("comparison background task must spawn"),
        );
    }

    let periodic_state = Arc::clone(&state);
    let periodic_wait = Arc::clone(&start_wait);
    let periodic = ax_std::thread::Builder::new()
        .name(std::format!("rt-compare-{}", policy.name()))
        .policy(policy.scheduler_policy())
        .spawn(move || {
            ax_std::os::arceos::api::task::ax_set_current_affinity(AxCpuMask::one_shot(1))
                .expect("periodic task must run on CPU1");
            periodic_state.ready.fetch_or(1 << load, Ordering::Release);
            api::ax_wait_queue_wait_until(
                &periodic_wait,
                || periodic_state.go.load(Ordering::Acquire),
                None,
            );
            let before = periodic_state
                .background_progress
                .iter()
                .map(|value| value.load(Ordering::Relaxed))
                .collect::<Vec<_>>();
            let mut samples = Vec::with_capacity(expected);
            let mut release = ax_monotonic_time() + PERIOD;
            for _ in 0..expected {
                if periodic_state.stop.load(Ordering::Acquire) {
                    break;
                }
                let before_sleep = ax_monotonic_time();
                let already_due = before_sleep >= release;
                api::ax_sleep_until(release);
                let started = ax_monotonic_time();
                assert!(started >= release, "absolute sleep returned before release");
                let mut checksum = 0_u64;
                for value in 0..WORK_ITERS {
                    checksum = checksum.wrapping_add(value);
                    hint::spin_loop();
                }
                hint::black_box(checksum);
                let finished = ax_monotonic_time();
                samples.push(Sample {
                    release_ns: nanos(release),
                    wakeup_delay_ns: nanos(started - release),
                    response_time_ns: nanos(finished - release),
                    already_due,
                });
                // This is an absolute release sequence. Advancing from the
                // previous release prevents cumulative sleep drift.
                release += PERIOD;
            }
            periodic_state.done.store(true, Ordering::Release);
            let progress = periodic_state
                .background_progress
                .iter()
                .zip(before)
                .map(|(value, before)| value.load(Ordering::Relaxed) - before)
                .collect::<Vec<_>>();
            (samples, progress)
        })
        .expect("comparison periodic task must spawn");

    let required = (1_usize << (load + 1)).saturating_sub(1);
    wait_until(
        || state.ready.load(Ordering::Acquire) == required,
        "comparison tasks did not become ready",
    );
    state.go.store(true, Ordering::Release);
    api::ax_wait_queue_wake(&start_wait, u32::MAX);

    let started = Instant::now();
    let watchdog = PERIOD * u32::try_from(expected).unwrap() + Duration::from_secs(10);
    while !state.done.load(Ordering::Acquire) && started.elapsed() < watchdog {
        thread::sleep(Duration::from_millis(1));
    }
    let timed_out = !state.done.load(Ordering::Acquire);
    if timed_out {
        state.stop.store(true, Ordering::Release);
    }
    let (samples, background_progress) = periodic
        .join()
        .expect("comparison periodic task must exit normally");
    state.stop.store(true, Ordering::Release);
    for worker in background {
        worker
            .join()
            .expect("comparison background task must exit normally");
    }
    RoundResult {
        policy,
        load,
        repetition,
        expected,
        timed_out,
        samples,
        background_progress,
    }
}

fn print_result(result: &RoundResult) {
    let mut delays = result
        .samples
        .iter()
        .map(|sample| sample.wakeup_delay_ns)
        .collect::<Vec<_>>();
    delays.sort_unstable();
    let misses = result
        .samples
        .iter()
        .filter(|sample| sample.response_time_ns > nanos(DEADLINE))
        .count();
    let already_due = result
        .samples
        .iter()
        .filter(|sample| sample.already_due)
        .count();
    let summary = delays
        .first()
        .map(|_| {
            std::format!(
                "p50_ns={} p95_ns={} p99_ns={} max_ns={}",
                percentile(&delays, 50),
                percentile(&delays, 95),
                percentile(&delays, 99),
                delays[delays.len() - 1]
            )
        })
        .unwrap_or_else(|| "p50_ns=NA p95_ns=NA p99_ns=NA max_ns=NA".into());
    println!(
        "RT_STRESS_COMPARISON policy={} load={} repetition={} status={} expected={} completed={} \
         deadline_misses={misses} already_due={already_due} background_progress={:?} {summary}",
        result.policy.name(),
        result.load,
        result.repetition,
        if result.timed_out {
            "timeout"
        } else {
            "complete"
        },
        result.expected,
        result.samples.len(),
        result.background_progress,
    );
    for (index, sample) in result.samples.iter().enumerate() {
        println!(
            "RT_STRESS_COMPARISON_SAMPLE policy={} load={} repetition={} index={} release_ns={} \
             delay_ns={} response_ns={} already_due={}",
            result.policy.name(),
            result.load,
            result.repetition,
            index,
            sample.release_ns,
            sample.wakeup_delay_ns,
            sample.response_time_ns,
            sample.already_due
        );
    }
}

fn percentile(values: &[u64], percent: usize) -> u64 {
    values[(values.len() * percent).div_ceil(100) - 1]
}

fn configured_usize(value: Option<&'static str>, default: usize) -> usize {
    let parsed = value.map_or(default, |raw| {
        raw.parse::<usize>()
            .expect("comparison sample and repetition counts must be integers")
    });
    assert!(
        parsed > 0,
        "comparison sample and repetition counts must be positive"
    );
    parsed
}

fn configured_loads(value: Option<&'static str>) -> Vec<usize> {
    value
        .unwrap_or("0,1,8")
        .split(',')
        .map(|part| {
            part.trim()
                .parse()
                .unwrap_or_else(|_| panic!("RT_STRESS_LOADS contains an invalid load"))
        })
        .collect()
}

fn wait_until(mut condition: impl FnMut() -> bool, message: &'static str) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < PREPARE_WATCHDOG, "{message}");
        thread::yield_now();
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).expect("comparison interval must fit u64 nanoseconds")
}
