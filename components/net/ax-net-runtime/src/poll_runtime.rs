//! Generation-based single ownership for network protocol executors.

use core::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PollGeneration(u64);

pub(crate) struct ProtocolPollRuntime {
    requested: AtomicU64,
    completed: AtomicU64,
    scheduled: AtomicBool,
    stopped: AtomicBool,
    executor_wake: WaitQueue,
}

impl ProtocolPollRuntime {
    pub(crate) const fn new() -> Self {
        Self {
            requested: AtomicU64::new(0),
            completed: AtomicU64::new(0),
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

    pub(crate) fn request(&self) -> PollGeneration {
        let generation = PollGeneration(
            self.requested
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1),
        );
        self.schedule();
        generation
    }

    pub(crate) fn schedule(&self) {
        if !self.scheduled.swap(true, Ordering::AcqRel) {
            self.executor_wake.notify_one();
        }
    }

    pub(crate) fn requested_generation(&self) -> PollGeneration {
        PollGeneration(self.requested.load(Ordering::Acquire))
    }

    pub(crate) fn wait(&self) {
        self.executor_wake.wait_until(|| self.ready());
    }

    pub(crate) fn wait_timeout(&self, duration: Duration) -> bool {
        self.executor_wake
            .wait_timeout_until(duration, || self.ready())
    }

    pub(crate) fn complete(&self, generation: PollGeneration) {
        self.completed.store(generation.0, Ordering::Release);
    }

    pub(crate) fn finish_cycle(&self, external_pending: impl FnOnce() -> bool) -> bool {
        // Every producer performs a release RMW on scheduled, including
        // already-scheduled requests. Acquire that publication before reading
        // requested/external work; a release store alone can lose the producer
        // that observed scheduled=true and therefore sent no wakeup.
        self.scheduled.swap(false, Ordering::AcqRel);
        if self.requested.load(Ordering::Acquire) != self.completed.load(Ordering::Acquire)
            || external_pending()
        {
            // Keep the RMW chain intact when another producer races this
            // rearm. Overwriting its release with a plain store would hide its
            // generation from the following cycle's acquire-clear.
            self.scheduled.swap(true, Ordering::AcqRel);
            true
        } else {
            false
        }
    }
}
