//! Local scheduler waits with an arm-before-recheck barrier.

#[cfg(any(
    feature = "pipe",
    feature = "eventfd",
    feature = "select",
    feature = "poll"
))]
use core::task::Poll;
use core::time::Duration;

use ax_runtime::task::executor::{block_on, block_on_timeout};
use ax_time::monotonic_time;
#[cfg(any(
    feature = "pipe",
    feature = "eventfd",
    feature = "select",
    feature = "poll"
))]
use axpoll::{IoEvents, Query};

use crate::PosixResult;

/// A pending attempt must not consume input. Do not enter the executor for
/// nonblocking I/O or expired deadlines.
#[cfg(any(
    feature = "pipe",
    feature = "eventfd",
    feature = "select",
    feature = "poll"
))]
pub(super) fn until(
    deadline: Option<Duration>,
    interests: IoEvents,
    arm: impl Fn(&mut Query<'_>),
    mut attempt: impl FnMut() -> PosixResult<Option<usize>>,
) -> PosixResult<usize> {
    if let Some(n) = attempt()? {
        return Ok(n);
    }
    let remaining = deadline.map(|end| end.saturating_sub(monotonic_time()));
    if remaining == Some(Duration::ZERO) {
        return Ok(0);
    }

    let future = axpoll::wait_for(
        interests,
        || match attempt() {
            Ok(Some(n)) => Poll::Ready(Ok(n)),
            Ok(None) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error)),
        },
        arm,
    );
    match remaining {
        Some(timeout) => block_on_timeout(timeout, future).unwrap_or(Ok(Ok(0))),
        None => block_on(future),
    }
    .map_err(|_| syscalls::Errno::ENOMEM)?
}

/// Wait on a single epoll instance, retiring each exclusive lease before
/// delivery. A timeout only wins if it beat selection of this exact waiter.
#[cfg(feature = "epoll")]
pub(super) fn candidates(
    queue: &axpoll::mux::ReadyQueue,
    deadline: Option<Duration>,
    mut scan: impl FnMut() -> usize,
) -> PosixResult<usize> {
    let mut timed_out = false;
    loop {
        if !queue.is_empty() {
            let count = scan();
            queue.wake_next();
            if count != 0 {
                return Ok(count);
            }
        }
        let remaining = deadline.map(|end| end.saturating_sub(monotonic_time()));
        if timed_out || remaining == Some(Duration::ZERO) {
            return Ok(0);
        }
        let mut waiter = queue.waiter();
        let result = match remaining {
            Some(timeout) => block_on_timeout(timeout, waiter.wait()).ok(),
            None => Some(block_on(waiter.wait())),
        };
        let selected = waiter.withdraw();
        match result {
            Some(result) => result.map_err(|_| syscalls::Errno::ENOMEM)?,
            None if !selected => return Ok(0),
            None => timed_out = true,
        }
    }
}
