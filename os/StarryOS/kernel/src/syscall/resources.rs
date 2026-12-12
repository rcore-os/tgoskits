use alloc::sync::Arc;
use core::mem::offset_of;

use ax_memory_addr::PAGE_SIZE_4K;
use ax_runtime::hal::time::TimeValue;
use linux_raw_sys::general::{__kernel_old_timeval, RLIM_NLIMITS, RLIMIT_RTTIME, rlimit64, rusage};

use crate::{
    StarryError, StarryResult,
    mm::{UserPtr, VmPtr},
    namespace::{ROOT_USER_NS, UserNamespace},
    sync::RawSpinLock,
    task::{
        Cred, ProcessCpuTime, ProcessData, Rlimit, TgidNumber, Thread, UserTaskRef,
        get_user_process_data_by_number,
    },
    time::TimeValueLike,
};

fn user_namespace_cap_sys_resource(
    caller: &Cred,
    caller_ns: &Arc<RawSpinLock<UserNamespace>>,
    target_ns: &Arc<RawSpinLock<UserNamespace>>,
) -> bool {
    if Arc::ptr_eq(target_ns, caller_ns) {
        return caller.has_cap_sys_resource();
    }

    // A parent namespace owns a child namespace even after the owner's
    // effective capability has been cleared.
    let caller_level = caller_ns.lock_irqsave().level();
    let target_level = target_ns.lock_irqsave().level();
    if target_level <= caller_level {
        return false;
    }

    let mut namespace = target_ns.clone();
    loop {
        let (parent, owner_uid, namespace_level) = {
            let namespace = namespace.lock_irqsave();
            (namespace.parent(), namespace.owner_uid(), namespace.level())
        };
        let Some(parent) = parent else {
            return false;
        };
        if Arc::ptr_eq(&parent, caller_ns) {
            return owner_uid == caller.euid || caller.has_cap_sys_resource();
        }
        if namespace_level <= caller_level + 1 {
            return false;
        }
        namespace = parent;
    }
}

fn has_initial_user_namespace_cap_sys_resource(
    caller: &Cred,
    caller_ns: &Arc<RawSpinLock<UserNamespace>>,
) -> bool {
    Arc::ptr_eq(caller_ns, &ROOT_USER_NS) && caller.has_cap_sys_resource()
}

fn check_prlimit_permission(
    current: &UserTaskRef,
    caller: &Cred,
    caller_ns: &Arc<RawSpinLock<UserNamespace>>,
    target: &Arc<ProcessData>,
    target_ns: &Arc<RawSpinLock<UserNamespace>>,
) -> StarryResult<()> {
    if Arc::ptr_eq(&current.as_thread().proc_data, target) {
        return Ok(());
    }

    let target_identity = target.identity();
    let target = if let Some(task) = target_identity.live_task() {
        task.as_thread().cred()
    } else {
        target_identity
            .zombie_snapshot(|zombie| zombie.cred.clone())
            .ok_or(StarryError::NoSuchProcess)?
    };
    let ids_match = caller.uid == target.uid
        && caller.uid == target.euid
        && caller.uid == target.suid
        && caller.gid == target.gid
        && caller.gid == target.egid
        && caller.gid == target.sgid;

    if ids_match || user_namespace_cap_sys_resource(caller, caller_ns, target_ns) {
        Ok(())
    } else {
        Err(StarryError::OperationNotPermitted)
    }
}

pub fn sys_prlimit64(
    current: &UserTaskRef,
    pid: u32,
    resource: u32,
    new_limit: *const rlimit64,
    old_limit: *mut rlimit64,
) -> StarryResult<isize> {
    // Linux copies the new value before resolving the target. Keeping this
    // first also preserves aliasing when new_limit and old_limit are equal.
    let new_limit = if new_limit.is_null() {
        None
    } else {
        // SAFETY: the user-memory provider validates the complete rlimit64
        // range before exposing initialized storage. Every rlimit64 bit
        // pattern is valid because it consists only of unsigned integers.
        let new_limit = unsafe { new_limit.vm_read_uninit(current)?.assume_init() };
        Some(new_limit)
    };

    let proc_data = if pid == 0 {
        current.as_thread().proc_data.clone()
    } else {
        get_user_process_data_by_number(TgidNumber::try_from(pid)?)?
    };

    let caller_thread = current.as_thread();
    let caller = caller_thread.cred();
    let caller_ns = caller_thread.proc_data.namespace_snapshot().user_ns.clone();
    let target_ns = proc_data.namespace_snapshot().user_ns.clone();
    check_prlimit_permission(current, caller.as_ref(), &caller_ns, &proc_data, &target_ns)?;

    if resource >= RLIM_NLIMITS {
        return Err(StarryError::InvalidInput);
    }

    let previous = if let Some(new_limit) = new_limit {
        if new_limit.rlim_cur > new_limit.rlim_max {
            return Err(StarryError::InvalidInput);
        }

        let update = proc_data.rlimit_update(resource);
        let previous = update.snapshot();
        // Raising the hard limit requires CAP_SYS_RESOURCE, matching Linux
        // do_prlimit() while the per-resource writer lock is held.
        if new_limit.rlim_max > previous.max
            && !has_initial_user_namespace_cap_sys_resource(caller.as_ref(), &caller_ns)
        {
            return Err(StarryError::OperationNotPermitted);
        }
        update.replace(Rlimit::new(new_limit.rlim_cur, new_limit.rlim_max));
        if resource == RLIMIT_RTTIME {
            proc_data.publish_rttime_watchdog_limit();
        }
        previous
    } else {
        proc_data.rlimit(resource)
    };

    // Output is copied only after a successful validation/update. An output
    // fault therefore reports EFAULT without rolling back a committed limit.
    if let Some(old_limit) = old_limit.nullable() {
        let old_limit = UserPtr::<rlimit64>::from(old_limit);
        old_limit.write_field(current, offset_of!(rlimit64, rlim_cur), previous.current)?;
        old_limit.write_field(current, offset_of!(rlimit64, rlim_max), previous.max)?;
    }

    Ok(0)
}

#[derive(Default)]
struct Rusage {
    utime: TimeValue,
    stime: TimeValue,
    max_rss_kb: u64,
}

impl Rusage {
    fn from_thread(thread: &Thread) -> StarryResult<Self> {
        let (utime, stime) = thread.cpu_time_output();
        let mm = thread.proc_data.pin_aspace()?;
        let max_rss_pages = mm.lock().resident_hiwater_pages();
        let max_rss_kb = max_rss_pages * (PAGE_SIZE_4K as u64 / 1024);
        Ok(Self {
            utime,
            stime,
            max_rss_kb,
        })
    }

    fn from_process(proc_data: &ProcessData) -> Self {
        let (utime, stime) = proc_data.cpu_time();
        let max_rss_kb =
            proc_data.aspace().lock().resident_hiwater_pages() * (PAGE_SIZE_4K as u64 / 1024);
        Self {
            utime,
            stime,
            max_rss_kb,
        }
    }

    fn from_waited_children(proc_data: &ProcessData) -> Self {
        let (utime, stime) = proc_data.children_cpu_time();
        Self {
            utime,
            stime,
            max_rss_kb: 0,
        }
    }

    /// Resource usage of one child reaped by wait4 or waitid.
    ///
    /// The zombie snapshot only retains CPU time. Linux also reports the
    /// child's peak RSS here, which StarryOS does not track per process yet.
    fn from_reaped_child(cpu_time: ProcessCpuTime) -> Self {
        let utime = cpu_time.user();
        let stime = cpu_time.system();
        Self {
            utime: TimeValue::new(utime.as_secs(), utime.subsec_nanos()),
            stime: TimeValue::new(stime.as_secs(), stime.subsec_nanos()),
            max_rss_kb: 0,
        }
    }
}

impl From<Rusage> for rusage {
    fn from(value: Rusage) -> Self {
        // FIXME: Zeroable
        let mut usage: rusage = unsafe { core::mem::zeroed() };
        usage.ru_utime = __kernel_old_timeval::from_time_value(value.utime);
        usage.ru_stime = __kernel_old_timeval::from_time_value(value.stime);
        usage.ru_maxrss = value.max_rss_kb as _;
        usage
    }
}

pub(crate) fn write_rusage(
    current: &crate::task::UserTaskRef,
    user: *mut rusage,
    usage: rusage,
) -> crate::StarryResult<()> {
    let user = UserPtr::from(user);
    let utime = offset_of!(rusage, ru_utime);
    user.write_field(
        current,
        utime + offset_of!(__kernel_old_timeval, tv_sec),
        usage.ru_utime.tv_sec,
    )?;
    user.write_field(
        current,
        utime + offset_of!(__kernel_old_timeval, tv_usec),
        usage.ru_utime.tv_usec,
    )?;
    let stime = offset_of!(rusage, ru_stime);
    user.write_field(
        current,
        stime + offset_of!(__kernel_old_timeval, tv_sec),
        usage.ru_stime.tv_sec,
    )?;
    user.write_field(
        current,
        stime + offset_of!(__kernel_old_timeval, tv_usec),
        usage.ru_stime.tv_usec,
    )?;
    user.write_field(current, offset_of!(rusage, ru_maxrss), usage.ru_maxrss)?;
    user.write_field(current, offset_of!(rusage, ru_ixrss), usage.ru_ixrss)?;
    user.write_field(current, offset_of!(rusage, ru_idrss), usage.ru_idrss)?;
    user.write_field(current, offset_of!(rusage, ru_isrss), usage.ru_isrss)?;
    user.write_field(current, offset_of!(rusage, ru_minflt), usage.ru_minflt)?;
    user.write_field(current, offset_of!(rusage, ru_majflt), usage.ru_majflt)?;
    user.write_field(current, offset_of!(rusage, ru_nswap), usage.ru_nswap)?;
    user.write_field(current, offset_of!(rusage, ru_inblock), usage.ru_inblock)?;
    user.write_field(current, offset_of!(rusage, ru_oublock), usage.ru_oublock)?;
    user.write_field(current, offset_of!(rusage, ru_msgsnd), usage.ru_msgsnd)?;
    user.write_field(current, offset_of!(rusage, ru_msgrcv), usage.ru_msgrcv)?;
    user.write_field(current, offset_of!(rusage, ru_nsignals), usage.ru_nsignals)?;
    user.write_field(current, offset_of!(rusage, ru_nvcsw), usage.ru_nvcsw)?;
    user.write_field(current, offset_of!(rusage, ru_nivcsw), usage.ru_nivcsw)
}

/// Writes the Linux `wait4`/`waitid` rusage of one reaped child.
pub(crate) fn write_reaped_child_rusage(
    current: &crate::task::UserTaskRef,
    user: *mut rusage,
    cpu_time: ProcessCpuTime,
) -> crate::StarryResult<()> {
    write_rusage(current, user, Rusage::from_reaped_child(cpu_time).into())
}

pub fn sys_getrusage(
    current: &crate::task::UserTaskRef,
    who: i32,
    usage: *mut rusage,
) -> crate::StarryResult<isize> {
    const RUSAGE_SELF: i32 = linux_raw_sys::general::RUSAGE_SELF as i32;
    const RUSAGE_CHILDREN: i32 = linux_raw_sys::general::RUSAGE_CHILDREN;
    const RUSAGE_THREAD: i32 = linux_raw_sys::general::RUSAGE_THREAD as i32;

    let thr = current.as_thread();

    let result = match who {
        RUSAGE_SELF => Rusage::from_process(&thr.proc_data),
        RUSAGE_CHILDREN => Rusage::from_waited_children(&thr.proc_data),
        RUSAGE_THREAD => Rusage::from_thread(thr)?,
        _ => return Err(StarryError::InvalidInput),
    };
    write_rusage(current, usage, result.into())?;

    Ok(0)
}
