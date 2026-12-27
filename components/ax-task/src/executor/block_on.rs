//! Scheduler-backed local future execution.

use core::{
    future::{Future, IntoFuture, poll_fn},
    pin::{Pin, pin},
    task::Poll,
    time::Duration,
};

use super::{ExecutorParkCondition, LocalExecutor};
use crate::{
    thread::{
        TaskError,
        current::{acquire_blocking_permit, current_thread_handle, park::wait_for_direct_wake},
    },
    time::MonotonicDeadline,
};

impl ExecutorParkCondition<'_> {
    /// Sleeps on the executor's direct wake, without a second object queue.
    /// The optional abort check must be non-blocking and must not reenter
    /// the scheduler. Its publisher must also wake the executor thread.
    pub fn park_until(
        &self,
        deadline: Option<MonotonicDeadline>,
        abort: impl Fn() -> bool,
    ) -> Result<(), TaskError> {
        let permit = acquire_blocking_permit()?;
        wait_for_direct_wake(&permit, deadline, || self.should_abort() || abort())?;
        Ok(())
    }
}

/// Error returned when a runtime-local future misses its monotonic deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum BlockOnError {
    /// The requested relative timeout elapsed before the future completed.
    #[error("future polling deadline elapsed")]
    TimedOut,
}

/// Polls a future to completion on the calling runtime scheduler thread.
///
/// The executor is local to this call. Its waker may be invoked from another
/// CPU or hard IRQ, while all future polling and destruction remain on the
/// owner thread.
#[track_caller]
pub fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let thread = current_thread_handle()
        .unwrap_or_else(|error| panic!("future polling requires a scheduler thread: {error}"));
    let executor = LocalExecutor::new(thread.wake_handle())
        .unwrap_or_else(|error| panic!("future executor requires its owner thread: {error}"));
    let output = executor.run(future.into_future(), |condition| {
        condition
            .park_until(None, || false)
            .expect("executor park failed");
    });
    drop(executor);
    output
}

/// Polls a future until completion or a relative monotonic timeout.
#[track_caller]
pub fn block_on_timeout<F: IntoFuture>(
    timeout: Duration,
    future: F,
) -> Result<F::Output, BlockOnError> {
    let thread = current_thread_handle()
        .unwrap_or_else(|error| panic!("future polling requires a scheduler thread: {error}"));
    let executor = LocalExecutor::new(thread.wake_handle())
        .unwrap_or_else(|error| panic!("future executor requires its owner thread: {error}"));
    let deadline = crate::runtime::task_runtime::monotonic_now().deadline_after(timeout);
    let mut future = pin!(future.into_future());
    let timed = poll_fn(|context| poll_until_deadline(future.as_mut(), context, deadline));
    let output = executor.run(timed, |condition| {
        condition
            .park_until(Some(deadline), || false)
            .expect("timed executor park failed");
    });
    drop(executor);
    output
}

fn poll_until_deadline<F: Future>(
    future: Pin<&mut F>,
    context: &mut core::task::Context<'_>,
    deadline: MonotonicDeadline,
) -> Poll<Result<F::Output, BlockOnError>> {
    if let Poll::Ready(output) = Future::poll(future, context) {
        return Poll::Ready(Ok(output));
    }
    if crate::runtime::task_runtime::monotonic_now().reached(deadline) {
        return Poll::Ready(Err(BlockOnError::TimedOut));
    }
    Poll::Pending
}
