use alloc::sync::Arc;
use core::{
    mem::{offset_of, size_of},
    time::Duration,
};

use axpoll::IoEvents;
use bitflags::bitflags;
use linux_raw_sys::general::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLEXCLUSIVE, EPOLLWAKEUP,
    epoll_event, timespec,
};

use super::{Timeout, read_mask};
use crate::{
    StarryError, StarryResult,
    file::{
        FileLike,
        epoll::{Epoll, EpollEvent, EpollFlags},
        get_file_like,
    },
    mm::{UserConstPtr, UserPtr, check_access, vm_write_slice},
    signal::{SignalSet, Signo},
    task::{
        UserTaskRef,
        future::{UserWaitOutcome, block_on_user_until, monotonic_deadline_from_time},
        with_blocked_signals,
    },
};

const EP_MAX_EVENTS: usize = i32::MAX as usize / size_of::<epoll_event>();
const EPOLLEXCLUSIVE_OK_BITS: u32 = IoEvents::IN.bits()
    | IoEvents::OUT.bits()
    | IoEvents::ERR.bits()
    | IoEvents::HUP.bits()
    | EPOLLWAKEUP
    | EpollFlags::EDGE_TRIGGER.bits()
    | EpollFlags::EXCLUSIVE.bits();

bitflags! {
    /// Flags for the `epoll_create` syscall.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct EpollCreateFlags: u32 {
        const CLOEXEC = EPOLL_CLOEXEC;
    }
}

/// Implements legacy `epoll_create`, validating size before creating an epoll fd without flags.
#[cfg(target_arch = "x86_64")]
pub fn sys_epoll_create(size: i32) -> StarryResult<isize> {
    if size <= 0 {
        return Err(StarryError::InvalidInput);
    }
    sys_epoll_create1(0)
}

pub fn sys_epoll_create1(flags: u32) -> StarryResult<isize> {
    let flags = EpollCreateFlags::from_bits(flags).ok_or(StarryError::InvalidInput)?;
    debug!("sys_epoll_create1 <= flags: {flags:?}");
    Epoll::new()
        .add_to_fd_table(flags.contains(EpollCreateFlags::CLOEXEC))
        .map(|fd| fd as isize)
}

pub fn sys_epoll_ctl(
    current: &UserTaskRef,
    epfd: i32,
    op: u32,
    fd: i32,
    event: UserConstPtr<epoll_event>,
) -> StarryResult<isize> {
    // Linux imports the event before looking up either fd, even for unknown ops.
    let input = if op == EPOLL_CTL_DEL {
        None
    } else {
        // SAFETY: both fields are integers; VM copies are byte-granular.
        Some(unsafe { event.read_abi(current)? })
    };
    let owner = get_file_like(epfd)?;
    // Pin the validated target through the operation even if another thread reuses fd.
    let target = get_file_like(fd)?;
    if target.epoll_links().is_none() {
        return Err(StarryError::OperationNotPermitted);
    }
    if Arc::ptr_eq(&owner, &target) {
        return Err(StarryError::InvalidInput);
    }
    let epoll = owner
        .downcast_ref::<Epoll>()
        .ok_or(StarryError::InvalidInput)?;
    if let Some(input) = input {
        let raw = input.events;
        if raw & EPOLLEXCLUSIVE != 0
            && (op != EPOLL_CTL_ADD || raw & !EPOLLEXCLUSIVE_OK_BITS != 0 || target.is::<Epoll>())
        {
            return Err(StarryError::InvalidInput);
        }
        let event = EpollEvent {
            events: IoEvents::from_bits_truncate(raw),
            user_data: input.data,
        };
        // Unknown non-exclusive bits and unsupported EPOLLWAKEUP have no effect.
        let flags = EpollFlags::from_bits_truncate(raw);
        match op {
            EPOLL_CTL_ADD => epoll.add_file(fd, &target, event, flags)?,
            EPOLL_CTL_MOD => epoll.modify_file(fd, &target, event, flags)?,
            _ => return Err(StarryError::InvalidInput),
        }
    } else {
        epoll.delete_file(fd, &target)?;
    }
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_epoll_wait(
    current: &UserTaskRef,
    epfd: i32,
    events: UserPtr<epoll_event>,
    maxevents: i32,
    timeout: i32,
) -> StarryResult<isize> {
    sys_epoll_pwait(current, epfd, events, maxevents, timeout, 0usize.into(), 0)
}

pub fn sys_epoll_pwait(
    current: &UserTaskRef,
    epfd: i32,
    events: UserPtr<epoll_event>,
    maxevents: i32,
    timeout: i32,
    sigmask: UserConstPtr<SignalSet>,
    sigsetsize: usize,
) -> StarryResult<isize> {
    let duration = (timeout >= 0).then(|| Duration::from_millis(timeout as u64));
    do_epoll_wait(
        current,
        epfd,
        events,
        maxevents,
        Timeout::new(duration),
        sigmask,
        sigsetsize,
    )
}

pub fn sys_epoll_pwait2(
    current: &UserTaskRef,
    epfd: i32,
    events: UserPtr<epoll_event>,
    maxevents: i32,
    timeout: UserConstPtr<timespec>,
    sigmask: UserConstPtr<SignalSet>,
    sigsetsize: usize,
) -> StarryResult<isize> {
    let wait = Timeout::read(current, timeout)?;
    do_epoll_wait(current, epfd, events, maxevents, wait, sigmask, sigsetsize)
}

fn do_epoll_wait(
    current: &UserTaskRef,
    epfd: i32,
    events: UserPtr<epoll_event>,
    maxevents: i32,
    timeout: Timeout,
    sigmask: UserConstPtr<SignalSet>,
    sigsetsize: usize,
) -> StarryResult<isize> {
    let mask = read_mask(current, sigmask, sigsetsize)?;
    with_blocked_signals(mask, || {
        let owner = get_file_like(epfd)?;
        if maxevents <= 0 || maxevents as usize > EP_MAX_EVENTS {
            return Err(StarryError::InvalidInput);
        }
        let maxevents = maxevents as usize;
        check_access(
            events.address().as_usize(),
            maxevents * size_of::<epoll_event>(),
        )?;
        let epoll = owner
            .downcast_ref::<Epoll>()
            .ok_or(StarryError::InvalidInput)?;
        let scan = || {
            epoll.wait_events_with(maxevents, |index, event| {
                // Copy fields separately: never read or overwrite ABI padding.
                let slot = events.as_ptr().wrapping_add(index).cast::<u8>();
                vm_write_slice(current, slot.cast(), &[event.events])?;
                let data = slot.wrapping_add(offset_of!(epoll_event, data)).cast();
                vm_write_slice(current, data, &[event.data])?;
                Ok(())
            })
        };
        let deadline = timeout.deadline.map(monotonic_deadline_from_time);
        let mut timed_out = timeout.deadline == Some(Duration::ZERO);
        let mut interrupted = false;
        loop {
            if epoll.has_candidates() {
                // As in ep_send_events, only fatal exit preempts delivery.
                let thread = current.as_thread();
                if thread.has_exit_request()
                    || thread.signal().pending().has(Signo::SIGKILL)
                    || thread.proc_data.signal.group_exit_status().is_some()
                {
                    epoll.wake_next();
                    return Err(StarryError::Interrupted);
                }
                match scan() {
                    Err(err) if err.is_would_block() => {}
                    result => return result.map(|count| count as isize),
                }
            }
            if timed_out {
                return Ok(0);
            }
            if interrupted || current.take_interrupt() {
                return Err(StarryError::Interrupted);
            }

            // Each turn owns a fresh exclusive registration. The atomic
            // withdrawal is the equivalent of ep_poll checking list_empty
            // under ep->lock after schedule_hrtimeout_range returns.
            let mut waiter = epoll.waiter();
            let outcome = block_on_user_until(current, deadline, waiter.wait());
            let selected = waiter.withdraw();
            match outcome {
                UserWaitOutcome::Ready(result) => result.map_err(|_| StarryError::NoMemory)?,
                UserWaitOutcome::TimedOut if !selected => return Ok(0),
                UserWaitOutcome::TimedOut => timed_out = true,
                UserWaitOutcome::Interrupted => interrupted = true,
            }
        }
    })
}
