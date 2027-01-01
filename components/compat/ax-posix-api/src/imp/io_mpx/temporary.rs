//! Temporary multiplexing: rescan the requested fds, not a second watch table.

use alloc::sync::Arc;
use core::{task::Poll, time::Duration};

use ax_runtime::task::executor::{block_on, block_on_timeout};
use ax_time::monotonic_time;
use axpoll::{FileScan, IoEvents};

use super::normal_events;
use crate::{PosixResult, imp::fd_ops::ErasedFile};

pub(super) fn wait(
    deadline: Option<Duration>,
    mut scan: impl FnMut(&mut FileScan<'_, '_, dyn ErasedFile>) -> PosixResult<usize>,
) -> PosixResult<usize> {
    let scan = |files: &mut FileScan<'_, '_, dyn ErasedFile>| match scan(files) {
        Ok(0) => Poll::Pending,
        result => Poll::Ready(result),
    };
    let remaining = deadline.map(|end| end.saturating_sub(monotonic_time()));
    if remaining == Some(Duration::ZERO) {
        return match FileScan::probe(scan).map_err(|_| syscalls::Errno::ENOMEM)? {
            Poll::Ready(result) => result,
            Poll::Pending => Ok(0),
        };
    }
    let future = FileScan::wait(scan);
    let result = match remaining {
        Some(duration) => match block_on_timeout(duration, future) {
            Ok(result) => result,
            Err(_) => return Ok(0),
        },
        None => block_on(future),
    };
    result.map_err(|_| syscalls::Errno::ENOMEM)?
}

pub(super) fn observe(
    files: &mut FileScan<'_, '_, dyn ErasedFile>,
    file: Arc<dyn ErasedFile>,
    mask: IoEvents,
) -> IoEvents {
    normal_events(files.poll_file(file, normal_events(mask))) & mask
}
