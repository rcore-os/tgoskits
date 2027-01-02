// SPDX-License-Identifier: MIT
//! One-shot completion shared by all observers of a display commit.

use core::sync::atomic::{AtomicU8, Ordering};
#[cfg(any(not(test), axtest))]
use core::time::Duration;

#[cfg(any(not(test), axtest))]
use ax_task::sync::WaitQueue;

use crate::compat::drm::runtime::{
    clock,
    config::{CONFIG_HZ, ERESTARTSYS, MAX_SCHEDULE_TIMEOUT},
    signal,
};
#[cfg(all(test, not(axtest)))]
use crate::compat::drm::test_support::{host_wait_timeout_until, host_wake_all};

const PENDING: u8 = 0;
const WAITING: u8 = 1;
const DONE: u8 = 2;
const NS_PER_TICK: u64 = 1_000_000_000 / CONFIG_HZ as u64;

pub struct Completion {
    state: AtomicU8,
    /// Waiters belong to this completion, not to the DRM subsystem.
    #[cfg(any(not(test), axtest))]
    waiters: WaitQueue,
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
        let ticks = u64::try_from(jiffies).unwrap_or(0);
        Budget::Ns(ticks.saturating_mul(NS_PER_TICK))
    }

    /// Whole jiffies left after a successful wait that took `elapsed_ns`.
    /// Rounds up and never reports less than one.
    fn remaining_jiffies(self, elapsed_ns: u64) -> i64 {
        match self {
            Budget::Unbounded => MAX_SCHEDULE_TIMEOUT as i64,
            Budget::Ns(total) => {
                let left = total.saturating_sub(elapsed_ns);
                (left.div_ceil(NS_PER_TICK) as i64).max(1)
            }
        }
    }

    fn remaining_ns(self, elapsed_ns: u64) -> Option<u64> {
        match self {
            Budget::Unbounded => None,
            Budget::Ns(total) => Some(total.saturating_sub(elapsed_ns)),
        }
    }
}

impl Default for Completion {
    fn default() -> Self {
        Self::new()
    }
}

impl Completion {
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(PENDING),
            #[cfg(any(not(test), axtest))]
            waiters: WaitQueue::new(),
        }
    }

    pub fn complete_all(&self) {
        // Most commits finish before anyone waits. Avoid broadcasting to
        // unrelated DRM waiters unless an observer registered interest.
        if self.state.swap(DONE, Ordering::Release) == WAITING {
            #[cfg(any(not(test), axtest))]
            self.waiters.notify_all();
            #[cfg(all(test, not(axtest)))]
            host_wake_all();
        }
    }

    pub fn is_done(&self) -> bool {
        self.state.load(Ordering::Acquire) == DONE
    }

    /// Blocks for at most `timeout_jiffies`. Returns the jiffies left (at
    /// least one) if complete, or zero if the time ran out.
    pub fn wait_timeout(&self, timeout_jiffies: i64) -> i64 {
        self.wait_for(timeout_jiffies, false)
    }

    /// Blocks until completion or a signal arrives. Returns zero on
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
        let interrupted = || interruptible && signal::signal_pending_current();
        loop {
            let elapsed = clock::now_ns().saturating_sub(started);
            if self.is_done() {
                return budget.remaining_jiffies(elapsed);
            }
            if interrupted() {
                return -(ERESTARTSYS as i64);
            }
            let remaining = budget.remaining_ns(elapsed);
            if remaining == Some(0) {
                return 0;
            }
            // The transition races only with DONE. The queue rechecks DONE
            // after sampling its notification generation, covering both orders.
            // WAITING may stay set after a timeout until this one-shot completes.
            let _ =
                self.state
                    .compare_exchange(PENDING, WAITING, Ordering::Relaxed, Ordering::Relaxed);
            // Task signals do not notify the DRM queue. Recheck them at
            // least once per tick without extending the original deadline.
            let timeout = if interruptible {
                Some(remaining.map_or(NS_PER_TICK, |ns| ns.min(NS_PER_TICK)))
            } else {
                remaining
            };
            let ready = || self.is_done() || interrupted();
            #[cfg(any(not(test), axtest))]
            {
                if let Some(timeout) = timeout {
                    self.waiters
                        .wait_timeout_until(Duration::from_nanos(timeout), ready);
                } else {
                    self.waiters.wait_until(ready);
                }
            }
            #[cfg(all(test, not(axtest)))]
            host_wait_timeout_until(timeout, &ready);
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn timed_wait_reports_zero_when_nothing_completes() {
        let _clock = crate::compat::drm::test_support::advance_on_timeout();
        let completion = Completion::new();
        assert_eq!(completion.wait_timeout(1), 0);
        assert_eq!(completion.wait_interruptible_timeout(1), 0);
    }

    #[test]
    fn unbounded_wait_returns_after_complete_all_from_another_thread() {
        let completion = Arc::new(Completion::new());
        let signaller = Arc::clone(&completion);
        let waiting = crate::compat::drm::test_support::observe_next_wait();
        let handle = std::thread::spawn(move || {
            waiting
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            signaller.complete_all();
        });
        assert_eq!(completion.wait_interruptible(), 0);
        handle.join().unwrap();
        assert!(completion.is_done());
        assert_eq!(completion.wait_timeout(0), 1);
    }
}
