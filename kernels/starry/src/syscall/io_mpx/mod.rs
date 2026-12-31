mod epoll;
mod poll;
mod select;

use core::{task::Poll, time::Duration};

use ax_time::monotonic_time;
use axpoll::{FileScan, IoEvents};
use linux_raw_sys::general::{O_PATH, timespec};

pub use self::{epoll::*, poll::*, select::*};
use crate::{
    StarryError, StarryResult,
    file::{FileLike, get_file_like},
    mm::{UserConstPtr, vm_write_slice},
    signal::SignalSet,
    syscall::signal::check_sigset_size,
    task::{
        UserTaskRef,
        future::{UserWaitOutcome, block_on_user_until, monotonic_deadline_from_time},
    },
    time::TimeValueLike,
};

/// Relative waits start before importing the mask and descriptor arrays.
#[derive(Clone, Copy)]
struct Timeout {
    deadline: Option<Duration>,
}

impl Timeout {
    fn read(current: &UserTaskRef, ptr: UserConstPtr<timespec>) -> StarryResult<Self> {
        let duration = if ptr.is_null() {
            None
        } else {
            // SAFETY: timespec contains only integers.
            Some(unsafe { ptr.read_abi(current)? }.try_into_time_value()?)
        };
        Ok(Self::new(duration))
    }

    fn new(duration: Option<Duration>) -> Self {
        Self {
            deadline: duration.map(|d| {
                if d.is_zero() {
                    Duration::ZERO
                } else {
                    monotonic_time().saturating_add(d)
                }
            }),
        }
    }

    fn remaining(self) -> Option<Duration> {
        match self.deadline {
            Some(Duration::ZERO) => Some(Duration::ZERO),
            end => end.map(|end| end.saturating_sub(monotonic_time())),
        }
    }

    // Linux skips zero timeouts and preserves the syscall result on copy failure.
    fn finish(self, current: &UserTaskRef, addr: usize, timeval: bool) {
        if let Some(end) = self.deadline.filter(|end| !end.is_zero()) {
            let left = end.saturating_sub(monotonic_time());
            let fraction = if timeval {
                left.subsec_micros()
            } else {
                left.subsec_nanos()
            };
            let fields = [left.as_secs(), u64::from(fraction)];
            let _ = vm_write_slice(current, addr as *mut u64, &fields);
        }
    }
}

fn read_mask(
    current: &UserTaskRef,
    ptr: UserConstPtr<SignalSet>,
    size: usize,
) -> StarryResult<Option<SignalSet>> {
    if ptr.is_null() {
        return Ok(None);
    }
    check_sigset_size(size)?;
    // SAFETY: SignalSet is a transparent bit mask.
    Ok(Some(unsafe { ptr.read_abi(current)? }))
}

fn wait_for_fds(
    current: &UserTaskRef,
    timeout: Timeout,
    mut scan: impl FnMut(&mut FileScan<'_, '_, dyn FileLike>) -> isize,
) -> StarryResult<isize> {
    let scan = |files: &mut FileScan<'_, '_, dyn FileLike>| match scan(files) {
        0 => Poll::Pending,
        count => Poll::Ready(count),
    };
    if timeout.remaining() == Some(Duration::ZERO) {
        // Linux poll/select prefer ready descriptors, then interruption, then timeout.
        return match FileScan::probe(scan).map_err(|_| StarryError::NoMemory)? {
            Poll::Ready(count) => Ok(count),
            Poll::Pending if current.take_interrupt() => Err(StarryError::Interrupted),
            Poll::Pending => Ok(0),
        };
    }

    let deadline = timeout.deadline.map(monotonic_deadline_from_time);
    match block_on_user_until(current, deadline, FileScan::wait(scan)) {
        UserWaitOutcome::Ready(result) => result.map_err(|_| StarryError::NoMemory),
        UserWaitOutcome::TimedOut => Ok(0),
        UserWaitOutcome::Interrupted => Err(StarryError::Interrupted),
    }
}

fn poll_fd(files: &mut FileScan<'_, '_, dyn FileLike>, fd: i32, interest: IoEvents) -> Option<IoEvents> {
    let file = get_file_like(fd).ok()?;
    if file.open_flags() & O_PATH != 0 {
        return None;
    }
    Some(files.poll_file(file, interest))
}
