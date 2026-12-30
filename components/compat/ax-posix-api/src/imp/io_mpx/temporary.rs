//! Temporary multiplexing: rescan the requested fds, not a second watch table.

use core::{task::Poll, time::Duration};

use ax_runtime::task::executor::{block_on, block_on_timeout};
use ax_time::monotonic_time;
use axpoll::{IoEvents, Query};

use crate::PosixResult;

pub(super) fn wait(
    deadline: Option<Duration>,
    mut scan: impl FnMut(&mut Query<'_>) -> PosixResult<usize>,
) -> PosixResult<usize> {
    let remaining = deadline.map(|end| end.saturating_sub(monotonic_time()));
    if remaining == Some(Duration::ZERO) {
        return scan(&mut Query::probe(IoEvents::all()));
    }
    let future = axpoll::wait_for_ready(IoEvents::all(), |q| match scan(q) {
        Ok(0) => Poll::Pending,
        result => Poll::Ready(result),
    });
    let result = match remaining {
        Some(duration) => match block_on_timeout(duration, future) {
            Ok(result) => result,
            Err(_) => return Ok(0),
        },
        None => block_on(future),
    };
    result.map_err(|_| syscalls::Errno::ENOMEM)?
}
