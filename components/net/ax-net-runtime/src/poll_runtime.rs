//! Scheduling and time budgets for single-owner protocol executors.

use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ax_task::sync::WaitQueue;

use crate::observe::ProtoYieldReason;

/// Bounds consecutive protocol polls across immediately runnable generations.
/// The limits follow Linux's softirq restart/time budget; neither a pending
/// socket nor an expired soft deadline grants unbounded CPU ownership.
pub(super) struct ProtocolPollBudget {
    remaining: usize,
    deadline_nanos: u64,
}

impl ProtocolPollBudget {
    const MAX_POLLS: usize = 10;
    const MAX_NANOS: u64 = 2_000_000;

    pub(super) fn new(now_nanos: u64) -> Self {
        Self {
            remaining: Self::MAX_POLLS,
            deadline_nanos: now_nanos.saturating_add(Self::MAX_NANOS),
        }
    }

    /// Consumes one poll and reports why the budget now asks for a yield.
    ///
    /// The two limits are separate facts, so the caller can report which one
    /// ended the run of polls; a check that reaches both reports that too.
    pub(super) fn consume(&mut self, now_nanos: u64) -> Option<ProtoYieldReason> {
        self.remaining = self.remaining.saturating_sub(1);
        match (self.remaining == 0, now_nanos >= self.deadline_nanos) {
            (false, false) => None,
            (true, false) => Some(ProtoYieldReason::PollCount),
            (false, true) => Some(ProtoYieldReason::Deadline),
            (true, true) => Some(ProtoYieldReason::Both),
        }
    }

    pub(super) fn reset(&mut self, now_nanos: u64) {
        *self = Self::new(now_nanos);
    }
}

pub(crate) struct ProtocolPollRuntime {
    scheduled: AtomicBool,
    stopped: AtomicBool,
    executor_wake: WaitQueue,
}

impl ProtocolPollRuntime {
    pub(crate) const fn new() -> Self {
        Self {
            scheduled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            executor_wake: WaitQueue::new(),
        }
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.executor_wake.notify_one();
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn ready(&self) -> bool {
        self.stopped() || self.scheduled.load(Ordering::Acquire)
    }

    pub(crate) fn request(&self) {
        if !self.scheduled.swap(true, Ordering::Release) {
            self.executor_wake.notify_one();
        }
    }

    /// Acquire all preceding producer publications before inspecting any
    /// queue. Requests after this exchange remain visible to the next wait.
    pub(crate) fn begin_cycle(&self) {
        self.scheduled.swap(false, Ordering::Acquire);
    }

    pub(crate) fn wait(&self, deadline_ms: Option<u64>) {
        if let Some(ms) = deadline_ms {
            let deadline =
                ax_task::time::MonotonicDeadline::from_duration(Duration::from_millis(ms));
            self.executor_wake
                .wait_until_deadline(deadline, || self.ready());
        } else {
            self.executor_wake.wait_until(|| self.ready());
        }
    }
}
