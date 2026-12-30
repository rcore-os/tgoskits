//! Timer callbacks only wake the submitting task. Expiry, cancellation and
//! socket completion compete under the ring lock, never in timer context.
use alloc::{boxed::Box, collections::VecDeque};
use core::{task::Waker, time::Duration};

use ax_task::time::{
    MonotonicDeadline,
    timer::{KernelTimerHandle, cancel_kernel_timer, register_kernel_timer},
};

use super::{IoUringCqe, IoUringSqe};
use crate::{
    Errno, StarryError, StarryResult,
    mm::VmPtr,
    task::{UserTaskRef, WeakUserTaskRef, future::WallClockWaiter},
    time::{ClockDeadline, ClockSnapshot},
};

pub(super) const TIMEOUT: u8 = 11;
pub(super) const TIMEOUT_REMOVE: u8 = 12;
pub(super) const LINK_TIMEOUT: u8 = 15;
const ABS: u32 = 1;
const BOOTTIME: u32 = 4;
const REALTIME: u32 = 8;
const MULTISHOT: u32 = 64;
const CLOCKS: u32 = BOOTTIME | REALTIME;
const ETIME_SUCCESS: u32 = 32;
const IMMEDIATE: u32 = 128;

pub(super) struct Timer {
    pub owner: WeakUserTaskRef,
    pub tag: u64,
    pub opcode: u8,
    pub remaining: Option<u32>,
    realtime: bool,
    deadline: ClockDeadline,
    wall: Option<WallClockWaiter>,
    repeat: Option<(Duration, u32)>,
    handle: KernelTimerHandle,
    waker: Waker,
}

impl Timer {
    pub fn new(current: &UserTaskRef, s: IoUringSqe, waker: Waker) -> StarryResult<Self> {
        if s.len != 1
            || s.flags != 0
            || s.buf_index != 0
            || s.splice_fd_in != 0
            || s.addr3 != 0
            || s.pad2 != 0
            || s.rw_flags & !(ABS | ETIME_SUCCESS | IMMEDIATE | CLOCKS | MULTISHOT) != 0
            || s.rw_flags & CLOCKS == CLOCKS
            || s.rw_flags & (ABS | MULTISHOT) == ABS | MULTISHOT
            || (s.opcode == LINK_TIMEOUT && s.off != 0)
        {
            return Err(StarryError::InvalidInput);
        }
        let duration = Self::duration(current, s.addr, s.rw_flags)?;
        let repeat = (s.rw_flags & MULTISHOT != 0 && s.opcode == TIMEOUT)
            .then_some((duration, s.off as u32));
        let remaining = (repeat.is_none() && s.off as u32 != 0).then_some(s.off as u32);
        let deadline = Self::deadline(duration, s.rw_flags);
        let wall = deadline
            .is_realtime()
            .then(|| WallClockWaiter::with_waker(waker.clone()));
        let handle = Self::arm(deadline, &waker)?;
        Ok(Self {
            owner: current.downgrade(),
            tag: s.user_data,
            opcode: s.opcode,
            remaining,
            deadline,
            realtime: s.rw_flags & REALTIME != 0,
            wall,
            repeat,
            handle,
            waker,
        })
    }

    fn duration(current: &UserTaskRef, arg: u64, flags: u32) -> StarryResult<Duration> {
        let nanos = if flags & IMMEDIATE != 0 {
            if arg > i64::MAX as u64 {
                return Err(StarryError::InvalidInput);
            }
            arg
        } else {
            let [secs, ns] = (arg as *const [i64; 2]).vm_read(current)?;
            if secs < 0 || ns < 0 {
                return Err(StarryError::InvalidInput);
            }
            (secs as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ns as u64)
        };
        Ok(Duration::from_nanos(nanos))
    }

    fn deadline(duration: Duration, flags: u32) -> ClockDeadline {
        // Relative realtime waits measure elapsed time. Starry has no
        // suspend interval, so boottime shares the monotonic timebase.
        if flags & ABS == 0 {
            ClockDeadline::Monotonic(ax_time::monotonic_time().saturating_add(duration))
        } else if flags & REALTIME != 0 {
            ClockDeadline::Realtime(duration)
        } else {
            ClockDeadline::Monotonic(duration)
        }
    }

    fn arm(deadline: ClockDeadline, waker: &Waker) -> StarryResult<KernelTimerHandle> {
        let notify = waker.clone();
        register_kernel_timer(
            MonotonicDeadline::from_duration(deadline.resolve_monotonic(ClockSnapshot::capture())),
            Box::new(move |_| notify.wake()),
        )
        .map_err(|_| StarryError::NoMemory)
    }

    fn reset(&mut self, deadline: ClockDeadline) -> StarryResult<()> {
        let handle = Self::arm(deadline, &self.waker)?;
        let _ = cancel_kernel_timer(core::mem::replace(&mut self.handle, handle));
        self.deadline = deadline;
        Ok(())
    }

    /// Removal returns the cancelled timer's completion. A successful update
    /// only completes the modifying request and keeps the original timer live.
    pub fn remove_or_update<'a>(
        current: &UserTaskRef,
        s: IoUringSqe,
        timers: &mut VecDeque<Self>,
        mut linked: impl Iterator<Item = &'a mut Self>,
    ) -> StarryResult<Option<IoUringCqe>> {
        const UPDATE: u32 = 2;
        const UPDATE_LINK: u32 = 16;
        const UPDATE_MASK: u32 = UPDATE | UPDATE_LINK;
        if s.flags != 0
            || s.buf_index != 0
            || s.len != 0
            || s.splice_fd_in != 0
            || s.addr3 != 0
            || s.pad2 != 0
            || s.rw_flags & !(UPDATE_MASK | ABS | IMMEDIATE) != 0
        {
            return Err(StarryError::InvalidInput);
        }
        // Linux validates addr2 with either update bit, but selects the
        // update operation only with UPDATE. A bare link selector still
        // removes from the standalone timer list.
        let duration = if s.rw_flags & UPDATE_MASK != 0 {
            Self::duration(current, s.off, s.rw_flags)?
        } else if s.rw_flags != 0 {
            return Err(StarryError::InvalidInput);
        } else {
            Duration::ZERO
        };
        if s.rw_flags & UPDATE == 0 {
            let timer = timers
                .iter()
                .position(|t| t.tag == s.addr)
                .and_then(|pos| timers.remove(pos))
                .ok_or(Errno::ENOENT)?;
            return Ok(Some(timer.completion(Errno::ECANCELED)));
        }
        let old = if s.rw_flags & UPDATE_LINK != 0 {
            linked.find(|t| t.tag == s.addr)
        } else {
            timers.iter_mut().find(|t| t.tag == s.addr)
        }
        .ok_or(Errno::ENOENT)?;
        if old.repeat.is_some() && s.rw_flags & ABS != 0 {
            return Err(StarryError::InvalidInput);
        }
        let flags = (s.rw_flags & ABS) | if old.realtime { REALTIME } else { 0 };
        let deadline = Self::deadline(duration, flags);
        let wall = deadline
            .is_realtime()
            .then(|| WallClockWaiter::with_waker(old.waker.clone()));
        old.reset(deadline)?;
        old.wall = wall;
        old.remaining = None;
        if let Some((interval, _)) = &mut old.repeat {
            *interval = duration;
        }
        Ok(None)
    }

    pub fn expiry(&mut self, room: bool) -> Option<IoUringCqe> {
        let changed = self.wall.as_mut().is_some_and(WallClockWaiter::refresh);
        if self.deadline.lag().is_none() {
            if changed && self.reset(self.deadline).is_err() {
                return Some(self.completion(Errno::ENOMEM));
            }
            return None;
        }
        let mut cqe = self.completion(Errno::ETIME);
        if room
            && let Some((interval, count)) = self.repeat
            && count != 1
            && self.reset(Self::deadline(interval, 0)).is_ok()
        {
            self.repeat = Some((interval, count.saturating_sub(1)));
            cqe.flags = super::network::MORE;
        }
        Some(cqe)
    }

    pub fn completion(&self, err: Errno) -> IoUringCqe {
        IoUringCqe {
            user_data: self.tag,
            res: -err.into_raw(),
            flags: 0,
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let _ = cancel_kernel_timer(self.handle);
    }
}
