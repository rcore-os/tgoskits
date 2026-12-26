use ax_std::os::arceos::task::thread::current::PreparedCurrentPark;

use crate::task::UserTaskRef;

pub(super) trait WaitObserver {
    /// Called under the publication guard and domain queue lock after the wait
    /// generation is established, before linking the waiter.
    #[inline(always)]
    fn before_publish(&mut self, _park: &PreparedCurrentPark) {}

    /// Called in `Running` state after a park resumed and normal exit checks
    /// missed, right before preparing a repark.
    #[inline(always)]
    fn before_repark(&mut self, _task: &UserTaskRef) {}

    /// Called while the current thread is in `Parking` after repark returned
    /// `Prepared`. Must not block, allocate, or acquire any sleeping mutex.
    #[inline(always)]
    fn repark_prepared(&mut self, _task: &UserTaskRef) {}

    /// Called in `Running` state after confirming a pending interrupt and
    /// cancelling the prepared park, before the wait-generation cancel CAS.
    #[inline(always)]
    fn before_interrupt_cancel(&mut self, _task: &UserTaskRef) {}
}

pub(super) struct NoopObserver;

impl WaitObserver for NoopObserver {}
