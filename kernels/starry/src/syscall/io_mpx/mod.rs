mod epoll;
mod poll;
mod select;

use core::{cell::RefCell, task::Poll, time::Duration};

use ax_time::monotonic_time;
use axpoll::{IoEvents, Query};
use linux_raw_sys::general::timespec;

pub use self::{epoll::*, poll::*, select::*};
use crate::{
    StarryError, StarryResult,
    mm::{UserConstPtr, vm_write_slice},
    signal::SignalSet,
    syscall::signal::check_sigset_size,
    task::{
        UserTaskRef,
        future::{UserWaitOutcome, block_on_user_timeout, try_poll_shared},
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
    mut scan: impl FnMut(&mut Query<'_>) -> isize,
) -> StarryResult<isize> {
    let remaining = timeout.remaining();
    if remaining == Some(Duration::ZERO) {
        // Linux poll/select prefer ready descriptors, then interruption, then timeout.
        let count = probe_fds(&mut scan)?;
        if count == 0 && current.take_interrupt() {
            return Err(StarryError::Interrupted);
        }
        return Ok(count);
    }

    // The check and registration callbacks run serially in the same future.
    let scan = RefCell::new(scan);
    let check = || match probe_fds(&mut *scan.borrow_mut()) {
        Ok(0) => Poll::Pending,
        result => Poll::Ready(result),
    };
    let wait = try_poll_shared(check, |q| {
        scan.borrow_mut()(q);
    });
    match block_on_user_timeout(current, remaining, wait) {
        UserWaitOutcome::Ready(result) => result?,
        UserWaitOutcome::TimedOut => Ok(0),
        UserWaitOutcome::Interrupted => Err(StarryError::Interrupted),
    }
}

fn probe_fds(scan: &mut impl FnMut(&mut Query<'_>) -> isize) -> StarryResult<isize> {
    let mut query = Query::probe(IoEvents::all());
    let count = scan(&mut query);
    if count == 0 {
        query.finish().map_err(|_| StarryError::NoMemory)?;
    }
    Ok(count)
}
