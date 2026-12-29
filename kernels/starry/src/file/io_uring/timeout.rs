//! Timer callbacks only wake the submitting task. Expiry, cancellation and
//! socket completion compete under the ring lock, never in timer context.
use alloc::boxed::Box;
use core::{task::Waker, time::Duration};

use ax_task::time::{
    MonotonicDeadline,
    timer::{KernelTimerHandle, cancel_kernel_timer, register_kernel_timer},
};
use ax_time::monotonic_time_nanos;

use super::{IoUringCqe, IoUringSqe};
use crate::{
    Errno, StarryError, StarryResult,
    mm::VmPtr,
    task::{UserTaskRef, WeakUserTaskRef},
};

pub(super) const TIMEOUT: u8 = 11;
pub(super) const TIMEOUT_REMOVE: u8 = 12;
pub(super) const LINK_TIMEOUT: u8 = 15;
const ABS: u32 = 1;
const ETIME_SUCCESS: u32 = 32;
const IMMEDIATE: u32 = 128;

pub(super) struct Timer {
    pub owner: WeakUserTaskRef,
    pub tag: u64,
    pub opcode: u8,
    pub remaining: Option<u32>,
    deadline: u64,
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
            || s.rw_flags & !(ABS | ETIME_SUCCESS | IMMEDIATE) != 0
            || (s.opcode == LINK_TIMEOUT && s.off != 0)
        {
            return Err(StarryError::InvalidInput);
        }
        let deadline = Self::deadline(current, s.addr, s.rw_flags)?;
        Self::arm(
            current.downgrade(),
            s.user_data,
            s.opcode,
            s.off as u32,
            deadline,
            waker,
        )
    }

    fn deadline(current: &UserTaskRef, arg: u64, flags: u32) -> StarryResult<u64> {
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
        Ok(if flags & ABS != 0 {
            nanos
        } else {
            monotonic_time_nanos().saturating_add(nanos)
        })
    }

    fn arm(
        owner: WeakUserTaskRef,
        tag: u64,
        opcode: u8,
        count: u32,
        deadline: u64,
        waker: Waker,
    ) -> StarryResult<Self> {
        let notify = waker.clone();
        let handle = register_kernel_timer(
            MonotonicDeadline::from_duration(Duration::from_nanos(deadline)),
            Box::new(move |_| notify.wake()),
        )
        .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            owner,
            tag,
            opcode,
            remaining: (count != 0).then_some(count),
            deadline,
            handle,
            waker,
        })
    }

    pub fn update<'a>(
        current: &UserTaskRef,
        s: IoUringSqe,
        timers: impl Iterator<Item = &'a mut Self>,
    ) -> StarryResult<()> {
        const UPDATE: u32 = 2;
        const UPDATE_LINK: u32 = 16;
        if s.flags != 0
            || s.buf_index != 0
            || s.len != 0
            || s.splice_fd_in != 0
            || s.addr3 != 0
            || s.pad2 != 0
            || s.rw_flags & !(UPDATE | UPDATE_LINK | ABS | IMMEDIATE) != 0
        {
            return Err(StarryError::InvalidInput);
        }
        let opcode = if s.rw_flags & UPDATE_LINK != 0 {
            LINK_TIMEOUT
        } else {
            TIMEOUT
        };
        let deadline = Self::deadline(current, s.off, s.rw_flags)?;
        let mut timers = timers;
        let old = timers
            .find(|t| t.tag == s.addr && t.opcode == opcode)
            .ok_or(Errno::ENOENT)?;
        // Arm the replacement before releasing the previous registration.
        // A late callback only requests a recheck under the ring lock.
        *old = Self::arm(
            old.owner,
            old.tag,
            old.opcode,
            0,
            deadline,
            old.waker.clone(),
        )?;
        Ok(())
    }

    pub fn expired(&self) -> bool {
        monotonic_time_nanos() >= self.deadline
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
