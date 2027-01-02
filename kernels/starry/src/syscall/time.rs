use alloc::sync::Arc;
use core::mem::{offset_of, size_of};

use ax_time::{NANOS_PER_SEC, TimeValue, monotonic_time, set_wall_time, wall_time};
use linux_raw_sys::general::{
    __kernel_clockid_t, __kernel_itimerspec, __kernel_timer_t, __kernel_timespec, CLOCK_BOOTTIME,
    CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW, CLOCK_PROCESS_CPUTIME_ID,
    CLOCK_REALTIME, CLOCK_REALTIME_COARSE, CLOCK_THREAD_CPUTIME_ID, SIGEV_SIGNAL, SIGEV_THREAD_ID,
    itimerval, sigevent, timespec, timeval,
};

use crate::{
    StarryError,
    mm::{UserPtr, VmMutPtr, VmPtr},
    task::{
        ITimerType, PidView, TidNumber,
        posix_timer::{TimerEvent, TimerSpec, validate_timer_clock},
    },
    time::TimeValueLike,
};

// Linux reserves 30 years for future uptime (`TIME_SETTOD_SEC_MAX`).
const TIME_UPTIME_SEC_MAX: u64 = 30 * 365 * 24 * 60 * 60;
const TIME_SETTOD_SEC_MAX: u64 = i64::MAX as u64 / NANOS_PER_SEC - TIME_UPTIME_SEC_MAX;

pub fn sys_clock_settime(
    current: &crate::task::UserTaskRef,
    clock_id: __kernel_clockid_t,
    ts: *const timespec,
) -> crate::StarryResult<isize> {
    if clock_id as u32 != CLOCK_REALTIME {
        return Err(StarryError::InvalidInput);
    }
    // SAFETY: every bit pattern is a valid timespec; field ranges are checked
    // before publication, and the copy uses the current task's pinned MM.
    let requested = unsafe { ts.vm_read_uninit(current)?.assume_init() }.try_into_time_value()?;
    if requested.as_secs() >= TIME_SETTOD_SEC_MAX {
        return Err(StarryError::InvalidInput);
    }
    if !current.as_thread().cred().has_cap_sys_time() {
        return Err(StarryError::OperationNotPermitted);
    }
    set_wall_time(requested).map_err(|_| StarryError::InvalidInput)?;
    crate::file::timerfd::notify_realtime_clock_changed();
    crate::task::notify_realtime_clock_changed();
    crate::task::future::notify_wall_clock_changed();
    Ok(0)
}

pub(crate) fn write_timespec(
    current: &crate::task::UserTaskRef,
    user: *mut timespec,
    value: timespec,
) -> crate::StarryResult<()> {
    let user = UserPtr::from(user);
    let mut bytes = [0_u8; size_of::<timespec>()];
    user.write_abi_fields(current, &mut bytes, |fields| {
        fields.put_field(offset_of!(timespec, tv_sec), &value.tv_sec)?;
        fields.put_field(offset_of!(timespec, tv_nsec), &value.tv_nsec)
    })
}

fn write_timeval(
    current: &crate::task::UserTaskRef,
    user: *mut timeval,
    value: timeval,
) -> crate::StarryResult<()> {
    let user = UserPtr::from(user);
    user.write_field(current, offset_of!(timeval, tv_sec), value.tv_sec)?;
    user.write_field(current, offset_of!(timeval, tv_usec), value.tv_usec)
}

fn write_itimerval(
    current: &crate::task::UserTaskRef,
    user: *mut itimerval,
    value: itimerval,
) -> crate::StarryResult<()> {
    let user = UserPtr::from(user);
    let interval = offset_of!(itimerval, it_interval);
    user.write_field(
        current,
        interval + offset_of!(timeval, tv_sec),
        value.it_interval.tv_sec,
    )?;
    user.write_field(
        current,
        interval + offset_of!(timeval, tv_usec),
        value.it_interval.tv_usec,
    )?;
    let current_offset = offset_of!(itimerval, it_value);
    user.write_field(
        current,
        current_offset + offset_of!(timeval, tv_sec),
        value.it_value.tv_sec,
    )?;
    user.write_field(
        current,
        current_offset + offset_of!(timeval, tv_usec),
        value.it_value.tv_usec,
    )
}

#[cfg(any(target_arch = "aarch64", target_arch = "loongarch64"))]
pub(crate) fn write_kernel_timespec(
    current: &crate::task::UserTaskRef,
    user: *mut __kernel_timespec,
    value: __kernel_timespec,
) -> crate::StarryResult<()> {
    let user = UserPtr::from(user);
    user.write_field(current, offset_of!(__kernel_timespec, tv_sec), value.tv_sec)?;
    user.write_field(
        current,
        offset_of!(__kernel_timespec, tv_nsec),
        value.tv_nsec,
    )
}

pub(crate) fn write_kernel_itimerspec(
    current: &crate::task::UserTaskRef,
    user: *mut __kernel_itimerspec,
    value: __kernel_itimerspec,
) -> crate::StarryResult<()> {
    let user = UserPtr::from(user);
    let interval = offset_of!(__kernel_itimerspec, it_interval);
    user.write_field(
        current,
        interval + offset_of!(__kernel_timespec, tv_sec),
        value.it_interval.tv_sec,
    )?;
    user.write_field(
        current,
        interval + offset_of!(__kernel_timespec, tv_nsec),
        value.it_interval.tv_nsec,
    )?;
    let current_offset = offset_of!(__kernel_itimerspec, it_value);
    user.write_field(
        current,
        current_offset + offset_of!(__kernel_timespec, tv_sec),
        value.it_value.tv_sec,
    )?;
    user.write_field(
        current,
        current_offset + offset_of!(__kernel_timespec, tv_nsec),
        value.it_value.tv_nsec,
    )
}

// Reported resolution of the coarse clocks (their quantization granularity).
const COARSE_RES_NANOS: u64 = 4_000_000;
// Reported resolution of the fine clocks.
const FINE_RES_NANOS: u64 = 1;

// Floor the sub-second part to the coarse granularity; whole seconds are
// untouched, so far-future timestamps cannot wrap.
fn quantize_coarse(now: TimeValue, coarse: bool) -> TimeValue {
    if !coarse {
        return now;
    }
    let nanos = u64::from(now.subsec_nanos()) / COARSE_RES_NANOS * COARSE_RES_NANOS;
    TimeValue::new(now.as_secs(), nanos as u32)
}

pub fn sys_clock_gettime(
    current: &crate::task::UserTaskRef,
    clock_id: __kernel_clockid_t,
    ts: *mut timespec,
) -> crate::StarryResult<isize> {
    let now = match clock_id as u32 {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => {
            quantize_coarse(wall_time(), clock_id as u32 == CLOCK_REALTIME_COARSE)
        }
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_MONOTONIC_COARSE | CLOCK_BOOTTIME => {
            quantize_coarse(monotonic_time(), clock_id as u32 == CLOCK_MONOTONIC_COARSE)
        }
        CLOCK_PROCESS_CPUTIME_ID => {
            let (utime, stime) = current.as_thread().proc_data.cpu_time();
            utime + stime
        }
        CLOCK_THREAD_CPUTIME_ID => {
            let (utime, stime) = current.as_thread().cpu_time_output();
            utime + stime
        }
        _ => {
            return Err(StarryError::InvalidInput);
        }
    };
    write_timespec(current, ts, timespec::from_time_value(now))?;
    Ok(0)
}

#[derive(Clone, Copy, Default, bytemuck::NoUninit)]
#[repr(C)]
pub struct Timezone {
    tz_minuteswest: i32,
    tz_dsttime: i32,
}

pub fn sys_gettimeofday(
    current: &crate::task::UserTaskRef,
    ts: *mut timeval,
    tz: *mut Timezone,
) -> crate::StarryResult<isize> {
    if let Some(ts) = ts.nullable() {
        write_timeval(current, ts, timeval::from_time_value(wall_time()))?;
    }
    if let Some(tz) = tz.nullable() {
        tz.vm_write(current, Timezone::default())?;
    }
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_time(
    current: &crate::task::UserTaskRef,
    tloc: *mut usize,
) -> crate::StarryResult<isize> {
    let secs = wall_time().as_secs() as isize;
    if let Some(tloc) = tloc.nullable() {
        tloc.vm_write(current, secs as usize)?;
    }
    Ok(secs)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_alarm(current: &crate::task::UserTaskRef, seconds: u32) -> crate::StarryResult<isize> {
    let proc_data = &current.as_thread().proc_data;
    let outcome = proc_data.set_interval_timer(
        ITimerType::Real,
        TimeValue::ZERO,
        TimeValue::from_secs(u64::from(seconds)),
    );
    let (_, old_remaining) = outcome.apply(crate::task::AlarmTarget::Process(
        alloc::sync::Arc::downgrade(&proc_data.identity()),
    ));

    Ok(alarm_remaining_seconds(old_remaining) as isize)
}

#[cfg(target_arch = "x86_64")]
fn alarm_remaining_seconds(old_remaining: TimeValue) -> u64 {
    let mut old_seconds = old_remaining.as_secs();
    let fraction = old_remaining.subsec_nanos();
    // Linux rounds at half a second, but never reports a pending alarm as zero.
    if (old_seconds == 0 && fraction != 0) || fraction >= 500_000_000 {
        old_seconds = old_seconds.saturating_add(1);
    }
    old_seconds
}

pub fn sys_clock_getres(
    current: &crate::task::UserTaskRef,
    clock_id: __kernel_clockid_t,
    res: *mut timespec,
) -> crate::StarryResult<isize> {
    let resolution = match clock_id as u32 {
        CLOCK_REALTIME
        | CLOCK_MONOTONIC
        | CLOCK_MONOTONIC_RAW
        | CLOCK_BOOTTIME
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID => TimeValue::from_nanos(FINE_RES_NANOS),
        CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE => TimeValue::from_nanos(COARSE_RES_NANOS),
        _ => return Err(StarryError::InvalidInput),
    };
    if let Some(res) = res.nullable() {
        write_timespec(current, res, timespec::from_time_value(resolution))?;
    }
    Ok(0)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern, bytemuck::NoUninit)]
pub struct Tms {
    /// user time
    tms_utime: usize,
    /// system time
    tms_stime: usize,
    /// user time of children
    tms_cutime: usize,
    /// system time of children
    tms_cstime: usize,
}

pub fn sys_times(current: &crate::task::UserTaskRef, tms: *mut Tms) -> crate::StarryResult<isize> {
    let curr = current;
    let proc_data = &curr.as_thread().proc_data;
    let (utime, stime) = proc_data.cpu_time();
    let (cutime, cstime) = proc_data.children_cpu_time();
    // Linux times(2) reports every field and the return value in USER_HZ clock
    // ticks (glibc/musl hardcode _SC_CLK_TCK = 100, so one tick is 10 ms), the
    // same jiffies unit as the /proc/[pid]/stat writer in task::stat.
    let ticks = |d: TimeValue| (d.as_millis() / 10) as usize;
    // Linux skips the copy entirely when tbuf is NULL and still reports the
    // tick count; only a non-NULL pointer must pass the user-range check.
    if let Some(tms) = tms.nullable() {
        tms.vm_write(
            current,
            Tms {
                tms_utime: ticks(utime),
                tms_stime: ticks(stime),
                tms_cutime: ticks(cutime),
                tms_cstime: ticks(cstime),
            },
        )?;
    }
    Ok((monotonic_time().as_millis() / 10) as _)
}

pub fn sys_getitimer(
    current: &crate::task::UserTaskRef,
    which: i32,
    value: *mut itimerval,
) -> crate::StarryResult<isize> {
    let ty = ITimerType::from_repr(which).ok_or(crate::StarryError::InvalidInput)?;
    let curr = current;
    let (it_interval, it_value) = curr.as_thread().proc_data.get_interval_timer(ty);

    write_itimerval(
        current,
        value,
        itimerval {
            it_interval: timeval::from_time_value(it_interval),
            it_value: timeval::from_time_value(it_value),
        },
    )?;
    Ok(0)
}

pub fn sys_setitimer(
    current: &crate::task::UserTaskRef,
    which: i32,
    new_value: *const itimerval,
    old_value: *mut itimerval,
) -> crate::StarryResult<isize> {
    let ty = ITimerType::from_repr(which).ok_or(crate::StarryError::InvalidInput)?;
    let curr = current;

    let (interval, remained) = match new_value.nullable() {
        Some(new_value) => {
            // FIXME: AnyBitPattern
            let new_value = unsafe { new_value.vm_read_uninit(current)?.assume_init() };
            (
                new_value.it_interval.try_into_time_value()?,
                new_value.it_value.try_into_time_value()?,
            )
        }
        None => (TimeValue::ZERO, TimeValue::ZERO),
    };

    debug!("sys_setitimer <= type: {ty:?}, interval: {interval:?}, remained: {remained:?}");

    let proc_data = &curr.as_thread().proc_data;
    let outcome = proc_data.set_interval_timer(ty, interval, remained);
    let old = outcome.apply(crate::task::AlarmTarget::Process(
        alloc::sync::Arc::downgrade(&proc_data.identity()),
    ));

    if let Some(old_value) = old_value.nullable() {
        write_itimerval(
            current,
            old_value,
            itimerval {
                it_interval: timeval::from_time_value(old.0),
                it_value: timeval::from_time_value(old.1),
            },
        )?;
    }
    Ok(0)
}

// ---- POSIX timer syscalls ----

pub fn sys_timer_create(
    current: &crate::task::UserTaskRef,
    clock_id: u32,
    sevp: *const sigevent,
    timerid: *mut __kernel_timer_t,
) -> crate::StarryResult<isize> {
    let curr = current;
    let thr = curr.as_thread();

    // Parse sigevent
    let (notify, signo, sival, tid) = if let Some(sevp) = sevp.nullable() {
        // SAFETY: the ABI struct consists of integer fields and unions with
        // integer-array members, so all copied bit patterns are valid. The
        // user-memory API pins the current address space during the copy.
        let sev = unsafe { sevp.vm_read_uninit(current)?.assume_init() };
        // sigev_value is a union sigval { sival_int: i32, sival_ptr: *mut void }
        // On Linux, the kernel stores it as a pointer-sized field.
        // SAFETY: these union members are pointer-sized or integer ABI values.
        // Neither pointer is dereferenced and the TID is validated below.
        let (val, tid) = unsafe { (sev.sigev_value.sival_ptr as i64, sev._sigev_un._tid) };
        (sev.sigev_notify as u32, sev.sigev_signo, val, tid)
    } else {
        // NULL sevp defaults to SIGEV_SIGNAL with SIGALRM
        (SIGEV_SIGNAL, 14, 0i64, 0) // SIGALRM = 14
    };

    validate_timer_clock(clock_id)?;
    let thread_target = if notify == SIGEV_THREAD_ID {
        let invalid_target = || StarryError::InvalidInput;
        let tid = TidNumber::try_from(tid as u32).map_err(|_| invalid_target())?;
        let identity = PidView::new(thr.active_pid_namespace())
            .resolve_thread(tid)
            .map_err(|_| invalid_target())?;
        let task = identity.live_task().ok_or_else(invalid_target)?;
        if !Arc::ptr_eq(
            &task.as_thread().proc_data.identity(),
            &thr.proc_data.identity(),
        ) {
            return Err(invalid_target());
        }
        Some(identity)
    } else {
        None
    };

    let id = thr.proc_data.posix_timers().create(
        clock_id,
        TimerEvent {
            notify,
            signo,
            value: sival,
            thread_target,
        },
    )?;

    if let Err(e) = timerid.vm_write(current, id) {
        thr.proc_data.posix_timers().delete(id);
        return Err(e.into());
    }
    Ok(0)
}

pub fn sys_timer_settime(
    current: &crate::task::UserTaskRef,
    timerid: __kernel_timer_t,
    flags: i32,
    new_value: *const __kernel_itimerspec,
    old_value: *mut __kernel_itimerspec,
) -> crate::StarryResult<isize> {
    let curr = current;
    let thr = curr.as_thread();

    let new = unsafe { new_value.vm_read_uninit(current)?.assume_init() };

    let (old_interval, old_remaining) = thr
        .proc_data
        .posix_timers()
        .settime(
            crate::task::AlarmTarget::Process(alloc::sync::Arc::downgrade(
                &thr.proc_data.identity(),
            )),
            timerid,
            flags,
            TimerSpec {
                value_sec: new.it_value.tv_sec,
                value_nsec: new.it_value.tv_nsec,
                interval_sec: new.it_interval.tv_sec,
                interval_nsec: new.it_interval.tv_nsec,
            },
        )
        .map_err(|_| StarryError::InvalidInput)?;

    if let Some(old_value) = old_value.nullable() {
        let old_iv_sec = (old_interval / NANOS_PER_SEC) as i64;
        let old_iv_nsec = (old_interval % NANOS_PER_SEC) as i64;
        let old_rem_sec = (old_remaining / NANOS_PER_SEC) as i64;
        let old_rem_nsec = (old_remaining % NANOS_PER_SEC) as i64;
        write_kernel_itimerspec(
            current,
            old_value,
            __kernel_itimerspec {
                it_interval: __kernel_timespec {
                    tv_sec: old_iv_sec,
                    tv_nsec: old_iv_nsec,
                },
                it_value: __kernel_timespec {
                    tv_sec: old_rem_sec,
                    tv_nsec: old_rem_nsec,
                },
            },
        )?;
    }

    Ok(0)
}

pub fn sys_timer_gettime(
    current: &crate::task::UserTaskRef,
    timerid: __kernel_timer_t,
    curr_value: *mut __kernel_itimerspec,
) -> crate::StarryResult<isize> {
    let curr = current;
    let thr = curr.as_thread();

    let (interval, remaining) = thr
        .proc_data
        .posix_timers()
        .gettime(timerid)
        .map_err(|_| StarryError::InvalidInput)?;

    let iv_sec = (interval / NANOS_PER_SEC) as i64;
    let iv_nsec = (interval % NANOS_PER_SEC) as i64;
    let rem_sec = (remaining / NANOS_PER_SEC) as i64;
    let rem_nsec = (remaining % NANOS_PER_SEC) as i64;

    write_kernel_itimerspec(
        current,
        curr_value,
        __kernel_itimerspec {
            it_interval: __kernel_timespec {
                tv_sec: iv_sec,
                tv_nsec: iv_nsec,
            },
            it_value: __kernel_timespec {
                tv_sec: rem_sec,
                tv_nsec: rem_nsec,
            },
        },
    )?;

    Ok(0)
}

pub fn sys_timer_delete(
    current: &crate::task::UserTaskRef,
    timerid: __kernel_timer_t,
) -> crate::StarryResult<isize> {
    let curr = current;
    let thr = curr.as_thread();

    if thr.proc_data.posix_timers().delete(timerid) {
        Ok(0)
    } else {
        Err(StarryError::InvalidInput)
    }
}

#[cfg(all(test, not(axtest), target_arch = "x86_64"))]
mod tests {
    use super::{TimeValue, alarm_remaining_seconds};

    #[test]
    fn alarm_remaining_seconds_matches_linux_half_second_rounding() {
        for (seconds, nanos, expected) in [
            (0, 0, 0),
            (0, 1, 1),
            (0, 499_999_999, 1),
            (0, 500_000_000, 1),
            (0, 999_999_999, 1),
            (1, 0, 1),
            (1, 1, 1),
            (1, 250_000_000, 1),
            (1, 499_999_999, 1),
            (1, 500_000_000, 2),
            (1, 999_999_999, 2),
            (2, 0, 2),
        ] {
            assert_eq!(
                alarm_remaining_seconds(TimeValue::new(seconds, nanos)),
                expected,
                "remaining={seconds}s+{nanos}ns"
            );
        }
    }
}
