//! `/proc/loadavg` — 1/5/15-minute runnable-task load averages.
//!
//! A detached sampler thread reweights fixed-point averages every five
//! seconds; the read path only renders the current snapshot. The values
//! follow Linux semantics (an exponentially decayed runnable count), and
//! the math stays integer-only because kernel context must not touch the
//! floating-point unit.

use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ax_lazyinit::LazyInit;
use ax_std::os::arceos::task::thread::ThreadState;
use ax_std::thread;
use ax_time::monotonic_time;

use crate::sync::Mutex;
use crate::task::tasks;

/// Seconds between samples, matching Linux's five-second load clock.
const SAMPLE_SECS: u64 = 5;
/// Per-sample weight for each window: `round((1 - exp(-5 / window)) * SCALE)`
/// for the 60s, 300s and 900s windows, in Q12.
const WEIGHT: [u64; 3] = [329, 68, 23];
/// Q12 scale of [`WEIGHT`].
const WEIGHT_SCALE: u64 = 1 << 12;
/// Loads are stored in Q24 so the Q12 weights cannot truncate a decaying
/// value to zero before it actually reaches zero (Q12 storage would strand
/// the 300s window at a residue of `4096 / 68`).
const LOAD_SCALE: u64 = 1 << 24;
/// Cap on the elapsed-time multiplier so a stalled sampler still reports a
/// believable decay instead of snapping straight to the instantaneous count.
const MAX_ELAPSED_SECS: u64 = 300;

static SAMPLER_STARTED: AtomicBool = AtomicBool::new(false);
static STATE: LazyInit<Mutex<LoadAvg>> = LazyInit::new();

struct LoadAvg {
    /// Monotonic seconds of the most recent sample.
    last: u64,
    /// Q12 averages for the 1/5/15-minute windows.
    loads: [u64; 3],
}

/// One decay step toward the instantaneous runnable count `n`, scaled by
/// `elapsed` seconds so scheduling jitter does not skew the windows.
fn step(loads: [u64; 3], n: u64, elapsed: u64) -> [u64; 3] {
    let target = (n * LOAD_SCALE) as i64;
    let elapsed = elapsed.clamp(1, MAX_ELAPSED_SECS);
    let mut out = [0u64; 3];
    for (i, &weight) in WEIGHT.iter().enumerate() {
        let weight = (weight * elapsed / SAMPLE_SECS).min(WEIGHT_SCALE);
        // Arithmetic `>>` floors negative deltas so a decaying load keeps
        // moving down instead of stalling on integer truncation.
        let delta = ((target - loads[i] as i64) * weight as i64) >> 12;
        out[i] = (loads[i] as i64 + delta) as u64;
    }
    out
}

/// Splits a Q24 average into the integer and hundredths parts Linux prints.
fn split(value: u64) -> (u64, u64) {
    let frac_mask = LOAD_SCALE - 1;
    (value >> 24, ((value & frac_mask) * 100) >> 24)
}

fn runnable_count() -> u64 {
    tasks()
        .iter()
        .filter(|task| {
            matches!(
                task.state(),
                ThreadState::New | ThreadState::Running | ThreadState::Waking
            )
        })
        .count() as u64
}

fn state() -> &'static Mutex<LoadAvg> {
    STATE.get_or_init(|| {
        Mutex::new(LoadAvg {
            last: monotonic_time().as_secs(),
            loads: [0; 3],
        })
    })
}

/// Spawns the five-second sampler at most once; later calls are no-ops.
fn ensure_sampler() {
    if SAMPLER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _handle = thread::spawn(|| loop {
        thread::sleep(Duration::from_secs(SAMPLE_SECS));
        let now = monotonic_time().as_secs();
        let n = runnable_count();
        let mut guard = state().lock();
        let elapsed = now.saturating_sub(guard.last);
        guard.loads = step(guard.loads, n, elapsed);
        guard.last = now;
    });
    // Dropping the handle detaches the sampler.
}

/// Renders `/proc/loadavg` as `av1 av5 av15 running/total 1`.
pub(super) fn render(running: u64, total: u64) -> alloc::string::String {
    ensure_sampler();
    let guard = state().lock();
    let (a1, f1) = split(guard.loads[0]);
    let (a5, f5) = split(guard.loads[1]);
    let (a15, f15) = split(guard.loads[2]);
    alloc::format!("{a1}.{f1:02} {a5}.{f5:02} {a15}.{f15:02} {running}/{total} 1\n")
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn converges_to_the_instantaneous_count() {
        let mut loads = [0u64; 3];
        for _ in 0..2000 {
            loads = step(loads, 3, SAMPLE_SECS);
        }
        for (i, &load) in loads.iter().enumerate() {
            let (int, frac) = split(load);
            let value = int * 100 + frac;
            assert!(
                (290..=310).contains(&value),
                "window {i} should sit near 3.00, got {value}"
            );
        }
    }

    #[test]
    fn decays_back_to_zero_when_idle() {
        let mut loads = [LOAD_SCALE * 7; 3];
        for _ in 0..4000 {
            loads = step(loads, 0, SAMPLE_SECS);
        }
        for (i, &load) in loads.iter().enumerate() {
            assert!(
                load < LOAD_SCALE / 100,
                "window {i} should drain below the printed resolution, got {load}"
            );
        }
    }

    #[test]
    fn the_longest_window_moves_slowest() {
        let loads = step([0; 3], 10, SAMPLE_SECS);
        assert!(loads[0] > loads[1] && loads[1] > loads[2]);
    }

    #[test]
    fn split_reports_hundredths() {
        assert_eq!(split(LOAD_SCALE * 2 + LOAD_SCALE / 4), (2, 25));
        assert_eq!(split(0), (0, 0));
    }
}
