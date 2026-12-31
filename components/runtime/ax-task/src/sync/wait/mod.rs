//! Shared task-side waiter publication, indexing and cancellation.
mod index;
mod registration;
#[cfg(feature = "fault-injection")]
pub(super) use registration::ReclaimProbe;
pub(crate) use registration::{DrainOutcome, RetiredWaiters, WaitBinding};
pub(super) use registration::{WaitRegistration, WaitSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Selection order for condition notifications and permit handoffs.
pub enum WaitOrder {
    /// Oldest registration first.
    #[default]
    Fifo,
    /// Effective Deadline, then RT, then Fair. Ties retain arrival order.
    /// A continuous stream of urgent arrivals may starve other waiters.
    Priority,
}
