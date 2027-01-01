use alloc::sync::Arc;

use bitflags::bitflags;
use linux_raw_sys::general::{SI_TKILL, SI_USER};

use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, PidFd, add_file_like, current_fd_table},
    mm::VmPtr,
    signal::{SignalInfo, Signo},
    syscall::signal::{
        check_kill_permission_identity, parse_signo, send_signal_to_process_group_checked,
        visible_process_group_members,
    },
    task::{
        PidIdentity, PidView, Tgid, TgidNumber, Tid, TidNumber, UserTaskRef,
        send_signal_to_process_data, send_signal_to_task,
    },
};

bitflags! {
    #[derive(Debug, Clone, Copy, Default)]
    pub struct PidFdFlags: u32 {
        const NONBLOCK = 2048;
        const THREAD = 128;
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, Default)]
    struct PidFdSignalFlags: u32 {
        const THREAD = 1 << 0;
        const THREAD_GROUP = 1 << 1;
        const PROCESS_GROUP = 1 << 2;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PidFdSignalScope {
    Thread,
    ThreadGroup,
    ProcessGroup,
}

enum PidFdOpenTarget {
    Process(TgidNumber),
    Thread(TidNumber),
}

impl PidFdOpenTarget {
    fn parse(pid: u32, flags: PidFdFlags) -> StarryResult<Self> {
        if (pid as i32) <= 0 {
            return Err(StarryError::InvalidInput);
        }
        if flags.contains(PidFdFlags::THREAD) {
            Ok(Self::Thread(TidNumber::try_from(pid)?))
        } else {
            Ok(Self::Process(TgidNumber::try_from(pid)?))
        }
    }
}

fn make_pidfd_siginfo(
    current: &crate::task::UserTaskRef,
    signo: Signo,
    scope: PidFdSignalScope,
) -> SignalInfo {
    let code = if scope == PidFdSignalScope::Thread {
        SI_TKILL
    } else {
        SI_USER as _
    };
    let curr = current;
    let thread = curr.as_thread();
    let sender = PidView::new(thread.active_pid_namespace())
        .visible_number(&thread.proc_data.identity())
        .expect("current process is visible in its active PID namespace")
        .get();
    SignalInfo::new_user(signo, code, sender, thread.cred().uid)
}

fn open_thread_pidfd_with<T>(
    identity: Arc<PidIdentity>,
    tid: TidNumber,
    new_live: impl FnOnce(Arc<PidIdentity>, UserTaskRef, TidNumber) -> T,
    new_detached: impl FnOnce(Arc<PidIdentity>, Arc<PidIdentity>, TidNumber) -> T,
) -> StarryResult<T> {
    if !identity.has_role::<Tid>() {
        return Err(StarryError::NoSuchProcess);
    }
    if let Some(task) = identity.live_task() {
        let identity = task.as_thread().pid_identity();
        Ok(new_live(identity, task, tid))
    } else {
        let process_identity = identity.thread_pidfd_process_identity()?;
        Ok(new_detached(identity, process_identity, tid))
    }
}

pub fn sys_pidfd_open(
    current: &crate::task::UserTaskRef,
    pid: u32,
    flags: u32,
) -> crate::StarryResult<isize> {
    debug!("sys_pidfd_open <= pid: {pid}, flags: {flags}");

    let flags = PidFdFlags::from_bits(flags).ok_or(StarryError::InvalidInput)?;
    let view = PidView::new(current.as_thread().active_pid_namespace());

    let fd = match PidFdOpenTarget::parse(pid, flags)? {
        PidFdOpenTarget::Thread(tid) => {
            let identity = view.resolve_identity(tid.pid_number())?;
            open_thread_pidfd_with(
                identity,
                tid,
                |identity, task, tid| PidFd::new_thread(identity, task.as_thread(), tid),
                PidFd::new_detached_thread,
            )?
        }
        PidFdOpenTarget::Process(tgid) => {
            let identity = view.resolve_identity(tgid.pid_number())?;
            // Linux first requires a PIDTYPE_PID task, then checks whether it
            // is also a thread-group leader. Other PID roles may keep the
            // numeric slot published after the task itself has been reaped.
            if !identity.has_role::<Tid>() {
                return Err(StarryError::NoSuchProcess);
            }
            // Without PIDFD_THREAD the target must be a thread-group leader.
            if !identity.has_role::<Tgid>() {
                return Err(Errno::ENOENT.into());
            }
            identity.public_process()?;
            PidFd::new_process(identity)
        }
    };
    if flags.contains(PidFdFlags::NONBLOCK) {
        fd.set_nonblocking(true)?;
    }

    fd.add_to_fd_table(true).map(|fd| fd as _)
}

pub fn sys_pidfd_getfd(
    current: &crate::task::UserTaskRef,
    pidfd: i32,
    target_fd: i32,
    flags: u32,
) -> crate::StarryResult<isize> {
    debug!("sys_pidfd_getfd <= pidfd: {pidfd}, target_fd: {target_fd}, flags: {flags}");

    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }

    let pidfd = PidFd::from_fd(pidfd)?;
    let proc_data = pidfd.process_data()?;
    let curr_proc_data = current.as_thread().proc_data.clone();
    let is_current = Arc::ptr_eq(&proc_data, &curr_proc_data);
    if !is_current {
        // Linux __pidfd_fget() uses ptrace_may_access(PTRACE_MODE_ATTACH_REALCREDS).
        // Until Starry has that, require at least kill-style credentials on the target.
        check_kill_permission_identity(current, &proc_data.identity(), None)?;
    }
    let fd_entry = if is_current {
        // Use the calling thread's live fd table, including any table installed
        // by unshare(CLONE_FILES) or close_range(CLOSE_RANGE_UNSHARE).
        current_fd_table().read().get(target_fd as usize).cloned()
    } else {
        let task = pidfd
            .process_identity()
            .live_task()
            .ok_or(StarryError::NoSuchProcess)?;
        let fd_table = task
            .as_thread()
            .fd_table()
            .ok_or(StarryError::NoSuchProcess)?;
        fd_table.read().get(target_fd as usize).cloned()
    };
    fd_entry
        .ok_or(StarryError::BadFileDescriptor)
        .and_then(|fd| {
            let fd = add_file_like(fd.inner.clone(), true)?;
            Ok(fd as isize)
        })
}

pub fn sys_pidfd_send_signal(
    current: &crate::task::UserTaskRef,
    pidfd: i32,
    signo: u32,
    sig: *mut SignalInfo,
    flags: u32,
) -> StarryResult<isize> {
    let flags = PidFdSignalFlags::from_bits(flags).ok_or(StarryError::InvalidInput)?;
    if flags.bits().count_ones() > 1 {
        return Err(StarryError::InvalidInput);
    }

    let pidfd_obj = PidFd::from_fd(pidfd)?;
    let target_process = pidfd_obj.process_identity();

    let scope = if flags.contains(PidFdSignalFlags::THREAD)
        || (flags.is_empty() && pidfd_obj.is_thread())
    {
        PidFdSignalScope::Thread
    } else if flags.contains(PidFdSignalFlags::PROCESS_GROUP) {
        PidFdSignalScope::ProcessGroup
    } else {
        PidFdSignalScope::ThreadGroup
    };

    let user_info = if sig.is_null() {
        None
    } else {
        let info = unsafe { sig.vm_read_uninit(current)?.assume_init() };
        if info.raw_signo() != signo as i32 {
            return Err(StarryError::InvalidInput);
        }
        if (!Arc::ptr_eq(&current.as_thread().pid_identity(), &pidfd_obj.identity())
            || scope == PidFdSignalScope::ProcessGroup)
            && (info.code() >= 0 || info.code() == SI_TKILL)
        {
            return Err(StarryError::OperationNotPermitted);
        }
        Some(info)
    };

    let build_kinfo = || -> StarryResult<Option<SignalInfo>> {
        if signo == 0 {
            return Ok(None);
        }
        let parsed = parse_signo(signo)?;
        if let Some(mut info) = user_info {
            info.set_signo(parsed);
            Ok(Some(info))
        } else {
            Ok(Some(make_pidfd_siginfo(current, parsed, scope)))
        }
    };

    match scope {
        PidFdSignalScope::Thread => {
            let task = if pidfd_obj.is_zombie() {
                None
            } else {
                match pidfd_obj.signal_thread() {
                    Ok(task) => Some(task),
                    // Linux keeps a prematurely exited group leader alive (`delay_group_leader()`)
                    // until the thread group exits, so `kill_pid_info_type` validates `signo`
                    // and permissions before silently dropping the signal.
                    Err(StarryError::NoSuchProcess)
                        if Arc::ptr_eq(&pidfd_obj.identity(), &target_process)
                            && target_process.live_data().is_some() =>
                    {
                        None
                    }
                    Err(err) => return Err(err),
                }
            };
            let kinfo = build_kinfo()?;
            check_kill_permission_identity(current, &target_process, kinfo.map(|s| s.signo()))?;
            if let Some(task) = task {
                send_signal_to_task(&task, Some(target_process), kinfo)?;
            }
        }
        PidFdSignalScope::ThreadGroup => {
            if pidfd_obj.is_thread()
                && !Arc::ptr_eq(&pidfd_obj.identity(), &target_process)
                && pidfd_obj.identity().thread_pidfd_exited()
            {
                return Err(StarryError::NoSuchProcess);
            }
            let proc_data = target_process.live_data();
            if proc_data.is_none() && !target_process.is_zombie() {
                return Err(StarryError::NoSuchProcess);
            }
            let kinfo = build_kinfo()?;
            check_kill_permission_identity(current, &target_process, kinfo.map(|s| s.signo()))?;
            if let Some(proc_data) = proc_data {
                send_signal_to_process_data(&proc_data, kinfo)?;
            }
        }
        PidFdSignalScope::ProcessGroup => {
            let pg = pidfd_obj
                .identity()
                .process_group()
                .ok_or(StarryError::NoSuchProcess)?;
            let members = visible_process_group_members(&pg);
            if members.is_empty() {
                return Err(StarryError::NoSuchProcess);
            }
            let kinfo = build_kinfo()?;
            send_signal_to_process_group_checked(current, &members, kinfo)?;
        }
    }

    Ok(0)
}

#[cfg(all(test, not(axtest)))]
fn pidfd_flags_and_signal_validation_rules_hold_for_test() -> bool {
    // Test PidFdFlags validation
    let valid_flags = 0u32;
    assert!(PidFdFlags::from_bits(valid_flags).is_some());

    let nonblock_only = 2048u32;
    assert!(PidFdFlags::from_bits(nonblock_only).is_some());

    let thread_only = 128u32;
    assert!(PidFdFlags::from_bits(thread_only).is_some());

    let all_valid = 2048u32 | 128u32;
    assert!(PidFdFlags::from_bits(all_valid).is_some());

    // Invalid flag should return None
    let invalid_flags = 0xFFFF;
    assert!(PidFdFlags::from_bits(invalid_flags).is_none());

    // Test parse_signo
    assert!(parse_signo(1).is_ok()); // SIGHUP
    assert!(parse_signo(9).is_ok()); // SIGKILL
    assert!(parse_signo(0).is_err()); // Invalid signo
    assert!(parse_signo(255).is_err()); // Out of range
    assert!(parse_signo(65).is_err());
    assert!(parse_signo(256).is_err());
    assert!(parse_signo(257).is_err()); // 256 + SIGHUP must not truncate
    assert!(parse_signo(265).is_err()); // 256 + SIGKILL must not truncate
    assert!(parse_signo((-247i32) as u32).is_err()); // negative i32 with low byte SIGKILL

    true
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn pidfd_flags_and_signal_validation_rules_hold() {
        assert!(super::pidfd_flags_and_signal_validation_rules_hold_for_test());
    }
}

#[cfg(all(test, axtest))]
mod axtests {
    use alloc::{sync::Arc, task::Wake};
    use core::{
        sync::atomic::{AtomicBool, Ordering},
        task::Waker,
    };

    use axpoll::{IoEvents, Query, Readiness, Role};

    use super::{PidFd, PidView, TidNumber, open_thread_pidfd_with};
    use crate::task::{
        new_test_pid_namespace, new_test_process_identity, new_test_thread_identity,
    };

    #[axtest::axtest]
    fn pidfd_thread_exit_window_matches_linux() {
        let namespace = new_test_pid_namespace();
        let (process, tgid) = new_test_process_identity(&namespace);
        let exited = Arc::new(AtomicBool::new(false));
        let (identity, lease) = new_test_thread_identity(&namespace, &process, exited.clone());
        let tid = TidNumber::from(identity.root_number());
        let exit = identity.mark_task_exited().retain_tid(lease);
        let view = PidView::new(namespace);

        // Open after task detachment, while the TID still resolves.
        let fd = view
            .resolve_identity(tid.pid_number())
            .and_then(|identity| {
                open_thread_pidfd_with(
                    identity,
                    tid,
                    |identity, task, tid| PidFd::new_thread(identity, task.as_thread(), tid),
                    PidFd::new_detached_thread,
                )
            });
        let Ok(fd) = fd else {
            exit.complete();
            process.mark_task_exited().complete();
            tgid.release();
            panic!("thread pidfd open failed while the TID was retained");
        };

        let wake = Arc::new(WakeFlag(AtomicBool::new(false)));
        let target = Arc::new(Waker::from(wake.clone()));
        let mut subscriptions = axpoll::Subscriptions::default();
        let mut arm = |events| {
            subscriptions.clear();
            let mut q = Query::observe(
                events,
                Role::Shared,
                false,
                target.clone(),
                &mut subscriptions,
            );
            let ready = fd.poll_ready(&mut q);
            q.finish().map(|()| ready)
        };
        let before = arm(IoEvents::IN);
        wake.0.store(false, Ordering::Release);
        exited.store(true, Ordering::Release);
        identity.notify_thread_pidfd_exit();
        let exit_wake = wake.0.load(Ordering::Acquire);
        let after_exit = arm(IoEvents::HUP);
        wake.0.store(false, Ordering::Release);
        exit.complete();
        let release_wake = wake.0.load(Ordering::Acquire);
        let after_release = fd.readiness();
        let released = view.resolve_identity(tid.pid_number()).is_err();
        process.mark_task_exited().complete();
        tgid.release();

        let readable = IoEvents::IN | IoEvents::RDNORM;
        assert_eq!(before, Ok(IoEvents::empty()));
        assert!(exit_wake);
        assert_eq!(after_exit, Ok(readable));
        assert!(release_wake);
        assert_eq!(after_release, readable | IoEvents::HUP);
        assert!(released);
    }

    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
}
