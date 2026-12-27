use super::*;

/// One not-yet-applied base-policy transaction.
///
/// Policy parameters and their Deadline admission reservation are published as
/// one value. The owner rq either consumes the complete transaction or leaves
/// it pending; no independently mutable requested-policy or desired-bandwidth
/// truth exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::sched::system) struct PendingPolicyUpdate {
    pub(in crate::sched::system) policy: SchedulePolicy,
    /// Checked before admission changes. Used only if the owner finds a sleeping task.
    pub(in crate::sched::system) wait_deadline_ns: Option<u64>,
    pub(in crate::sched::system) reservation_scaled: u64,
    pub(in crate::sched::system) generation: u64,
}

/// Owner-applied base policy plus at most one remote update transaction.
#[derive(Debug)]
pub(in crate::sched::system) struct ThreadPolicyState {
    pub(in crate::sched::system) base: SchedulePolicy,
    update_generation: u64,
    pending: Option<PendingPolicyUpdate>,
    pub(in crate::sched::system) dispatch_generation: u64,
}

impl ThreadPolicyState {
    pub(super) const fn new(policy: SchedulePolicy) -> Self {
        Self {
            base: policy,
            update_generation: 1,
            pending: None,
            dispatch_generation: 1,
        }
    }

    pub(in crate::sched::system) fn requested_policy(&self) -> SchedulePolicy {
        self.pending.map_or(self.base, |pending| pending.policy)
    }

    pub(in crate::sched::system) const fn update_generation(&self) -> u64 {
        self.update_generation
    }

    pub(in crate::sched::system) const fn pending_update(&self) -> Option<PendingPolicyUpdate> {
        self.pending
    }

    pub(in crate::sched::system) fn prepare_update(
        &self,
        policy: SchedulePolicy,
        reservation_scaled: u64,
    ) -> Result<PendingPolicyUpdate, TaskError> {
        let generation = self
            .update_generation
            .checked_add(1)
            .ok_or(TaskError::InvalidConfiguration)?;
        let wait_deadline_ns = match policy {
            SchedulePolicy::Deadline(dl) => Some(
                crate::runtime::task_runtime::rq_clock_sample()
                    .clock()
                    .as_nanos()
                    .checked_add(dl.deadline_ns())
                    .ok_or(TaskError::InvalidConfiguration)?,
            ),
            _ => None,
        };
        Ok(PendingPolicyUpdate {
            wait_deadline_ns,
            policy,
            reservation_scaled,
            generation,
        })
    }

    pub(in crate::sched::system) fn publish_update(&mut self, pending: PendingPolicyUpdate) {
        assert_eq!(
            pending.generation,
            self.update_generation
                .checked_add(1)
                .expect("validated policy generation cannot overflow")
        );
        self.update_generation = pending.generation;
        self.pending = Some(pending);
    }

    pub(in crate::sched::system) fn commit_pending_update(&mut self) -> PendingPolicyUpdate {
        let pending = self
            .pending
            .take()
            .expect("owner policy transaction must retain one pending value");
        self.base = pending.policy;
        pending
    }

    pub(in crate::sched::system) fn discard_pending_update(&mut self) {
        self.pending = None;
    }
}
