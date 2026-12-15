// SPDX-License-Identifier: MIT
//! One-shot completion shared by all observers of a display commit.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::compat::drm::runtime::{
    clock,
    config::{CONFIG_HZ, ERESTARTSYS, MAX_SCHEDULE_TIMEOUT},
};

#[derive(Default)]
pub struct Completion {
    done: AtomicBool,
}

/// How long a wait may last, in nanoseconds of the monotonic clock.
#[derive(Clone, Copy)]
enum Budget {
    Unbounded,
    Ns(u64),
}

impl Budget {
    fn from_jiffies(jiffies: i64) -> Self {
        if jiffies >= MAX_SCHEDULE_TIMEOUT as i64 {
            return Budget::Unbounded;
        }
        let ns_per_tick = 1_000_000_000 / u64::from(CONFIG_HZ);
        let ticks = u64::try_from(jiffies).unwrap_or(0);
        Budget::Ns(ticks.saturating_mul(ns_per_tick))
    }

    /// Whole jiffies left after a successful wait that took `elapsed_ns`.
    /// Rounds up and never reports less than one.
    fn remaining_jiffies(self, elapsed_ns: u64) -> i64 {
        match self {
            Budget::Unbounded => MAX_SCHEDULE_TIMEOUT as i64,
            Budget::Ns(total) => {
                let ns_per_tick = 1_000_000_000 / u64::from(CONFIG_HZ);
                let left = total.saturating_sub(elapsed_ns);
                (left.div_ceil(ns_per_tick) as i64).max(1)
            }
        }
    }

    fn is_exhausted(self, elapsed_ns: u64) -> bool {
        match self {
            Budget::Unbounded => false,
            Budget::Ns(total) => elapsed_ns >= total,
        }
    }
}

impl Completion {
    pub const fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
        }
    }

    pub fn complete_all(&self) {
        self.done.store(true, Ordering::Release);
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Blocks for at most `timeout_jiffies`. Returns the jiffies left (at
    /// least one) if the credit was taken, or zero if the time ran out.
    pub fn wait_timeout(&self, timeout_jiffies: i64) -> i64 {
        self.wait_for(timeout_jiffies, false)
    }

    /// Blocks until credit is available or a signal arrives. Returns zero on
    /// success or `-ERESTARTSYS` when interrupted.
    pub fn wait_interruptible(&self) -> i32 {
        if self.wait_for(MAX_SCHEDULE_TIMEOUT as i64, true) == -(ERESTARTSYS as i64) {
            -ERESTARTSYS
        } else {
            0
        }
    }

    /// Like [`Completion::wait_timeout`], but also returns early with
    /// `-ERESTARTSYS` when a signal is pending.
    pub fn wait_interruptible_timeout(&self, timeout_jiffies: i64) -> i64 {
        self.wait_for(timeout_jiffies, true)
    }

    // A published completion takes precedence over a simultaneous signal or timeout.
    fn wait_for(&self, timeout_jiffies: i64, interruptible: bool) -> i64 {
        let budget = Budget::from_jiffies(timeout_jiffies);
        let started = clock::now_ns();
        loop {
            if self.is_done() {
                let elapsed = clock::now_ns().saturating_sub(started);
                return budget.remaining_jiffies(elapsed);
            }
            let elapsed = clock::now_ns().saturating_sub(started);
            if interruptible && crate::compat::drm::runtime::signal::signal_pending_current() {
                return -(ERESTARTSYS as i64);
            }
            if budget.is_exhausted(elapsed) {
                return 0;
            }
            clock::relax();
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn timed_wait_reports_zero_when_nothing_completes() {
        let completion = Completion::new();
        assert_eq!(completion.wait_timeout(1), 0);
        assert_eq!(completion.wait_interruptible_timeout(1), 0);
    }

    #[test]
    fn unbounded_wait_returns_after_complete_all_from_another_thread() {
        let completion = Arc::new(Completion::new());
        let signaller = Arc::clone(&completion);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            signaller.complete_all();
        });
        assert_eq!(completion.wait_interruptible(), 0);
        handle.join().unwrap();
        assert!(completion.is_done());
        assert_eq!(completion.wait_timeout(0), 1);
    }
}
