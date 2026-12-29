//! Linux scheduling attributes coordinated with runtime policy changes.

use ax_std::os::arceos::task::sched::SchedulePolicy;

/// State protected by the thread's sleepable scheduling transaction lock.
///
/// The runtime remains the sole policy owner. Linux policy writers hold this
/// lock through their runtime commit and timer-slack adjustment; `prctl` and
/// clone snapshots use the same lock without duplicating that policy here.
pub(crate) struct ThreadSchedulingState {
    timer_slack_ns: u64,
    default_timer_slack_ns: u64,
}

impl ThreadSchedulingState {
    pub(crate) const fn inherited(timer_slack_ns: u64) -> Self {
        Self {
            timer_slack_ns,
            default_timer_slack_ns: timer_slack_ns,
        }
    }

    pub(crate) fn timer_slack_ns(&self) -> u64 {
        self.timer_slack_ns
    }

    pub(crate) fn set_timer_slack_ns(&mut self, nanoseconds: usize, policy: SchedulePolicy) {
        if is_realtime(policy) {
            return;
        }
        self.timer_slack_ns = if nanoseconds == 0 {
            self.default_timer_slack_ns
        } else {
            nanoseconds as u64
        };
    }

    /// Applies Linux's slack transition only after the runtime accepted policy.
    pub(crate) fn policy_committed(&mut self, policy: SchedulePolicy) {
        if is_realtime(policy) {
            self.timer_slack_ns = 0;
        } else if self.timer_slack_ns == 0 {
            self.timer_slack_ns = self.default_timer_slack_ns;
        }
    }
}

impl Default for ThreadSchedulingState {
    fn default() -> Self {
        // Linux's initial user task starts with a 50-microsecond allowance.
        Self::inherited(50_000)
    }
}

fn is_realtime(policy: SchedulePolicy) -> bool {
    matches!(
        policy,
        SchedulePolicy::Fifo { .. }
            | SchedulePolicy::RoundRobin { .. }
            | SchedulePolicy::Deadline(_)
    )
}
