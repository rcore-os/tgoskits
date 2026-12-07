use alloc::{sync::Arc, vec::Vec};
use core::{future::poll_fn, task::Poll};

use ax_runtime::hal::cpu::user::UserContext;
use linux_raw_sys::general::{
    MINSIGSTKSZ, SI_TKILL, SI_USER, SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK, SS_DISABLE, SS_FLAG_BITS,
    SS_ONSTACK, kernel_sigaction, siginfo, timespec,
};
#[cfg(target_arch = "aarch64")]
use starry_signal::{SEGV_ACCERR, SEGV_MAPERR};
use starry_signal::{SignalInfo, SignalSet, SignalStack, Signo};

#[cfg(target_arch = "aarch64")]
use crate::task::raise_signal_fatal;
use crate::{
    Errno, StarryError, StarryResult,
    mm::{UserMemoryProvider, VmMutPtr, VmPtr},
    task::{
        PgidNumber, PidIdentity, ProcessGroup, ROOT_PID_NS, SignalCheckOutcome, TgidNumber,
        TidNumber, UserTaskRef, block_next_signal, check_signals, check_signals_with_outcome,
        current_pid_view,
        future::{UserWaitOutcome, block_on_user, block_on_user_timeout},
        get_user_task_by_number, process_identities, send_signal_to_process_data,
        send_signal_to_task,
    },
    time::TimeValueLike,
};

pub(crate) fn check_sigset_size(size: usize) -> StarryResult<()> {
    // Align with Linux raw syscall semantics (for ABI param 'sigmask'): when sigsetsize is checked,
    // it must exactly match the kernel SignalSet size (8 bytes).
    if size != size_of::<SignalSet>() {
        return Err(StarryError::InvalidInput);
    }
    Ok(())
}

pub(crate) fn parse_signo(signo: u32) -> StarryResult<Signo> {
    u8::try_from(signo)
        .ok()
        .and_then(Signo::from_repr)
        .ok_or(StarryError::InvalidInput)
}

pub fn sys_rt_sigprocmask(
    current: &crate::task::UserTaskRef,
    how: i32,
    set: *const SignalSet,
    oldset: *mut SignalSet,
    sigsetsize: usize,
) -> StarryResult<isize> {
    check_sigset_size(sigsetsize)?;

    let set = if set.is_null() {
        None
    } else {
        // SAFETY: the user-memory provider validates the complete SignalSet
        // range before exposing initialized storage. SignalSet is a
        // transparent u64, so every bit pattern is valid.
        let set = unsafe { set.vm_read_uninit(current)?.assume_init() };
        Some(set)
    };

    let sig = current.as_thread().signal();
    let old = if let Some(set) = set {
        let blocked = sig.blocked();
        let set = match how as u32 {
            SIG_BLOCK => blocked | set,
            SIG_UNBLOCK => blocked & !set,
            SIG_SETMASK => set,
            _ => return Err(StarryError::InvalidInput),
        };

        debug!("sys_rt_sigprocmask <= {set:?}");
        sig.set_blocked(set)
    } else {
        sig.blocked()
    };

    if let Some(oldset) = oldset.nullable() {
        oldset.vm_write(current, old)?;
    }

    Ok(0)
}

pub fn sys_rt_sigaction(
    current: &crate::task::UserTaskRef,
    signo: u32,
    act: *const kernel_sigaction,
    oldact: *mut kernel_sigaction,
    sigsetsize: usize,
) -> StarryResult<isize> {
    check_sigset_size(sigsetsize)?;

    // Copy `act` from userspace before validating `signo`, matching Linux's
    // `sys_rt_sigaction` -> `do_sigaction` error precedence (`EFAULT` before `EINVAL`).
    let new_action = if let Some(act) = act.nullable() {
        // SAFETY: `kernel_sigaction` is a plain C ABI record; every bit pattern
        // populated by `vm_read_uninit` is valid to inspect and convert.
        Some(unsafe { act.vm_read_uninit(current)?.assume_init() }.into())
    } else {
        None
    };

    let signo = parse_signo(signo)?;
    if new_action.is_some() && matches!(signo, Signo::SIGKILL | Signo::SIGSTOP) {
        return Err(StarryError::InvalidInput);
    }

    let mut user_memory = UserMemoryProvider::new(current);
    Ok(current
        .as_thread()
        .proc_data
        .signal
        .apply_action(&mut user_memory, signo, new_action, oldact)?)
}

pub fn sys_rt_sigpending(
    current: &crate::task::UserTaskRef,
    set: *mut SignalSet,
    sigsetsize: usize,
) -> crate::StarryResult<isize> {
    if sigsetsize > size_of::<SignalSet>() {
        return Err(StarryError::InvalidInput);
    }

    if sigsetsize != 0 {
        let pending = current.as_thread().signal().pending();
        let bytes = bytemuck::bytes_of(&pending);
        crate::mm::vm_write_slice(current, set.cast::<u8>(), &bytes[..sigsetsize])?;
    }

    Ok(0)
}

pub(crate) fn make_siginfo(
    current: &crate::task::UserTaskRef,
    signo: u32,
    code: i32,
) -> crate::StarryResult<Option<SignalInfo>> {
    if signo == 0 {
        return Ok(None);
    }
    let signo = parse_signo(signo)?;
    let curr = current;
    let thread = curr.as_thread();
    Ok(Some(SignalInfo::new_user(
        signo,
        code,
        current_pid_view()
            .visible_number(&thread.proc_data.identity())
            .expect("current process is visible in its active PID namespace")
            .get(),
        thread.cred().uid,
    )))
}

/// Check whether the current process has permission to send `signo` to
/// `target`.
///
/// Permission rules (matching Linux `check_kill_permission`):
/// - Root (`euid == 0`, approximating `CAP_KILL`) can signal anyone
/// - Same process is always allowed
/// - Otherwise: sender's `{euid, uid}` must match target's `{uid, euid, suid}`
/// - Exception: `SIGCONT` is allowed to any process in the same session
///   (job control). `signo == None` (e.g. `signo == 0` probe or `pidfd_getfd`)
///   does not receive this exception.
pub(crate) fn check_kill_permission_identity(
    current: &crate::task::UserTaskRef,
    target: &PidIdentity,
    signo: Option<Signo>,
) -> StarryResult<()> {
    let sender = current.as_thread().cred();
    if sender.euid == 0 {
        return Ok(());
    }
    let self_identity = current.as_thread().proc_data.identity();
    if core::ptr::eq(target, Arc::as_ref(&self_identity)) {
        return Ok(());
    }
    let target_cred = if let Some(task) = target.live_task() {
        task.as_thread().cred()
    } else if let Some(proc_data) = target.live_data() {
        // Multi-threaded process whose group leader exited (`delay_group_leader()`):
        // resolve credentials from a remaining live thread rather than failing with ESRCH.
        proc_data
            .proc
            .threads()
            .into_iter()
            .find_map(|tid| {
                ROOT_PID_NS
                    .lookup(tid.pid_number())
                    .and_then(|id| id.live_task())
            })
            .map(|task| task.as_thread().cred())
            .ok_or(StarryError::NoSuchProcess)?
    } else {
        target
            .zombie_snapshot(|zombie| zombie.cred.clone())
            .ok_or(StarryError::NoSuchProcess)?
    };
    if sender.euid == target_cred.uid
        || sender.euid == target_cred.suid
        || sender.uid == target_cred.uid
        || sender.uid == target_cred.suid
    {
        return Ok(());
    }
    if signo == Some(Signo::SIGCONT) {
        let current_session = current.as_thread().proc_data.proc.group().session();
        let target_session = target.public_process()?.group().session();
        if Arc::ptr_eq(&current_session, &target_session) {
            return Ok(());
        }
    }
    Err(StarryError::OperationNotPermitted)
}

fn signal_user_process(identity: &PidIdentity, sig: Option<SignalInfo>) -> StarryResult<()> {
    if let Some(proc_data) = identity.live_data() {
        send_signal_to_process_data(&proc_data, sig)
    } else if identity.is_zombie() {
        Ok(())
    } else {
        Err(StarryError::NoSuchProcess)
    }
}

pub(crate) fn visible_process_group_members(pg: &ProcessGroup) -> Vec<Arc<PidIdentity>> {
    let view = current_pid_view();
    pg.processes()
        .into_iter()
        .map(|proc| proc.identity())
        .filter(|identity| view.visible_number(identity).is_some())
        .collect()
}

/// Sends a signal to visible members of a process group, checking permission
/// per member and swallowing individual `EPERM` failures unless every member fails.
pub(crate) fn send_signal_to_process_group_checked(
    current: &UserTaskRef,
    members: &[Arc<PidIdentity>],
    sig: Option<SignalInfo>,
) -> StarryResult<()> {
    let check_signo = sig.map(|s| s.signo());
    let mut permitted_members = 0;
    for identity in members {
        if check_kill_permission_identity(current, identity, check_signo).is_ok() {
            permitted_members += 1;
            if let Some(sig) = sig.as_ref()
                && let Some(proc_data) = identity.live_data()
            {
                let _ = send_signal_to_process_data(&proc_data, Some(*sig));
            }
        }
    }
    if permitted_members == 0 {
        Err(StarryError::OperationNotPermitted)
    } else {
        Ok(())
    }
}

fn kill_process_group_ref_checked(
    current: &UserTaskRef,
    pg: &ProcessGroup,
    signo: u32,
) -> StarryResult<()> {
    let visible_members = visible_process_group_members(pg);
    if visible_members.is_empty() {
        return Err(StarryError::NoSuchProcess);
    }

    let sig = make_siginfo(current, signo, SI_USER as _)?;
    send_signal_to_process_group_checked(current, &visible_members, sig)
}

enum KillTarget {
    Process(TgidNumber),
    CurrentProcessGroup,
    AllPermittedProcesses,
    ProcessGroup(PgidNumber),
}

impl TryFrom<i32> for KillTarget {
    type Error = StarryError;

    fn try_from(pid: i32) -> Result<Self, Self::Error> {
        match pid {
            1.. => Ok(Self::Process(TgidNumber::try_from(pid as u32)?)),
            0 => Ok(Self::CurrentProcessGroup),
            -1 => Ok(Self::AllPermittedProcesses),
            // Linux `kill_something_info` rejects `INT_MIN` with `ESRCH` before
            // validating the signal number to avoid negating `INT_MIN`.
            i32::MIN => Err(StarryError::NoSuchProcess),
            _ => Ok(Self::ProcessGroup(PgidNumber::try_from(
                pid.unsigned_abs(),
            )?)),
        }
    }
}

pub fn sys_kill(current: &crate::task::UserTaskRef, pid: i32, signo: u32) -> StarryResult<isize> {
    debug!("sys_kill: pid = {pid}, signo = {signo}");

    match KillTarget::try_from(pid)? {
        KillTarget::Process(tgid) => {
            let identity = current_pid_view().resolve_process(tgid)?;
            let sig = make_siginfo(current, signo, SI_USER as _)?;
            check_kill_permission_identity(current, &identity, sig.map(|s| s.signo()))?;
            if let Some(sig) = sig {
                let curr = current;
                let thread = curr.as_thread();
                let signo = sig.signo();
                if Arc::ptr_eq(&identity, &thread.proc_data.identity())
                    && !thread.signal().signal_blocked(signo)
                {
                    // A process-directed signal may be delivered to any
                    // unblocked thread. Prefer the current thread for
                    // self-signals so `kill(getpid(), SIGSTOP)` cannot return
                    // to userspace and race into the next syscall before this
                    // thread observes the stop.
                    send_signal_to_task(curr, None, Some(sig))?;
                } else {
                    signal_user_process(&identity, Some(sig))?;
                }
            } else {
                signal_user_process(&identity, None)?;
            }
        }
        KillTarget::CurrentProcessGroup => {
            let pg = current.as_thread().proc_data.proc.group();
            kill_process_group_ref_checked(current, &pg, signo)?;
        }
        KillTarget::AllPermittedProcesses => {
            // Broadcast: send to all visible processes (including unreaped zombies)
            // except init and self. Linux `kill_something_info` returns `ESRCH` when
            // no such target exists before checking signal validity, and swallows `EPERM`.
            let view = current_pid_view();
            let curr_identity = current.as_thread().proc_data.identity();
            let targets: Vec<_> = process_identities()
                .into_iter()
                .filter(|identity| {
                    !Arc::ptr_eq(identity, &curr_identity)
                        && view
                            .visible_number(identity)
                            .is_some_and(|pid| pid.get() > 1)
                })
                .collect();
            if targets.is_empty() {
                return Err(StarryError::NoSuchProcess);
            }
            if let Some(sig) = make_siginfo(current, signo, SI_USER as _)? {
                for identity in targets {
                    if check_kill_permission_identity(current, &identity, Some(sig.signo())).is_ok()
                    {
                        let _ = signal_user_process(&identity, Some(sig));
                    }
                }
            }
        }
        KillTarget::ProcessGroup(pgid) => {
            let pg = current_pid_view().resolve_group(pgid)?;
            kill_process_group_ref_checked(current, &pg, signo)?;
        }
    }
    Ok(0)
}

pub fn sys_tkill(
    current: &crate::task::UserTaskRef,
    tid: i32,
    signo: u32,
) -> crate::StarryResult<isize> {
    if tid <= 0 {
        return Err(StarryError::InvalidInput);
    }
    let tid = TidNumber::try_from(tid as u32)?;
    let task = get_user_task_by_number(tid)?;
    let sig = make_siginfo(current, signo, SI_TKILL)?;
    check_kill_permission_identity(
        current,
        &task.as_thread().proc_data.identity(),
        sig.map(|s| s.signo()),
    )?;
    send_signal_to_task(&task, None, sig)?;
    Ok(0)
}

pub fn sys_tgkill(
    current: &crate::task::UserTaskRef,
    tgid: i32,
    tid: i32,
    signo: u32,
) -> StarryResult<isize> {
    if tgid <= 0 || tid <= 0 {
        return Err(StarryError::InvalidInput);
    }
    let process = current_pid_view().resolve_process(TgidNumber::try_from(tgid as u32)?)?;
    let task = get_user_task_by_number(TidNumber::try_from(tid as u32)?)?;
    if !Arc::ptr_eq(&process, &task.as_thread().proc_data.identity()) {
        return Err(StarryError::NoSuchProcess);
    }
    let sig = make_siginfo(current, signo, SI_TKILL)?;
    check_kill_permission_identity(current, &process, sig.map(|s| s.signo()))?;
    send_signal_to_task(&task, Some(process), sig)?;
    Ok(0)
}

fn copy_queue_siginfo(
    current: &crate::task::UserTaskRef,
    sig: *const SignalInfo,
) -> StarryResult<SignalInfo> {
    // SAFETY: `SignalInfo` is a plain C ABI `siginfo_t` record; every bit
    // pattern populated by `vm_read_uninit` is valid to inspect.
    Ok(unsafe { sig.vm_read_uninit(current)?.assume_init() })
}

fn check_queue_siginfo_source(
    current: &crate::task::UserTaskRef,
    target_pid: u32,
    info: &SignalInfo,
) -> StarryResult<()> {
    if (info.code() >= 0 || info.code() == SI_TKILL)
        && current.as_thread().user_tid().get() != target_pid
    {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(())
}

pub fn sys_rt_sigqueueinfo(
    current: &crate::task::UserTaskRef,
    tgid: u32,
    signo: u32,
    sig: *const SignalInfo,
) -> StarryResult<isize> {
    let mut info = copy_queue_siginfo(current, sig)?;
    check_queue_siginfo_source(current, tgid, &info)?;
    if (tgid as i32) <= 0 {
        return Err(StarryError::NoSuchProcess);
    }
    let process = current_pid_view().resolve_process(TgidNumber::try_from(tgid)?)?;
    let sig = if signo == 0 {
        None
    } else {
        let parsed = parse_signo(signo)?;
        info.set_signo(parsed);
        Some(info)
    };
    check_kill_permission_identity(current, &process, sig.map(|s| s.signo()))?;
    signal_user_process(&process, sig)?;
    Ok(0)
}

pub fn sys_rt_tgsigqueueinfo(
    current: &crate::task::UserTaskRef,
    tgid: u32,
    tid: u32,
    signo: u32,
    sig: *const SignalInfo,
) -> StarryResult<isize> {
    let mut info = copy_queue_siginfo(current, sig)?;
    if (tgid as i32) <= 0 || (tid as i32) <= 0 {
        return Err(StarryError::InvalidInput);
    }
    check_queue_siginfo_source(current, tid, &info)?;
    let process = current_pid_view().resolve_process(TgidNumber::try_from(tgid)?)?;
    let task = get_user_task_by_number(TidNumber::try_from(tid)?)?;
    if !Arc::ptr_eq(&process, &task.as_thread().proc_data.identity()) {
        return Err(StarryError::NoSuchProcess);
    }
    let sig = if signo == 0 {
        None
    } else {
        let parsed = parse_signo(signo)?;
        info.set_signo(parsed);
        Some(info)
    };
    check_kill_permission_identity(current, &process, sig.map(|s| s.signo()))?;
    send_signal_to_task(&task, Some(process), sig)?;
    Ok(0)
}

pub fn sys_rt_sigreturn(
    current: &crate::task::UserTaskRef,
    uctx: &mut UserContext,
) -> crate::StarryResult<isize> {
    block_next_signal();
    let mut user_memory = UserMemoryProvider::new(current);
    #[cfg(target_arch = "x86_64")]
    {
        let restored = current.as_thread().signal().restore(&mut user_memory, uctx);
        if restored.is_err() {
            ax_runtime::thread::reset_current_user_fp_state()
                .expect("invalid sigreturn frame must reset current task FPU state");
        }
        match restored? {
            Some(state) => ax_runtime::thread::replace_current_user_fp_state(state)?,
            None => ax_runtime::thread::reset_current_user_fp_state()?,
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // Linux validates the frame stack pointer before reading the frame and
        // treats every unusable frame the same way, so the read only happens
        // for an aligned pointer.
        let restored = if uctx.sp().is_multiple_of(SIGFRAME_ALIGNMENT) {
            Some(current.as_thread().signal().restore(&mut user_memory, uctx))
        } else {
            None
        };
        match restored {
            Some(Ok(state)) => ax_runtime::thread::replace_current_user_fp_state(state)?,
            _ => return sigreturn_badframe(current, uctx),
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    current
        .as_thread()
        .signal()
        .restore(&mut user_memory, uctx)?;
    Ok(uctx.retval() as isize)
}

/// Linux arm64 places a signal frame on a 128-bit boundary.
#[cfg(target_arch = "aarch64")]
const SIGFRAME_ALIGNMENT: usize = 16;

/// Reports the SIGSEGV Linux injects for a rejected `rt_sigreturn` frame.
///
/// Linux `badframe` never turns a rejected frame into a syscall error: it
/// reports SIGSEGV at the frame stack pointer and returns 0. Delivery must
/// happen before userspace resumes, so the restart guard armed by
/// `block_next_signal` is consumed first.
///
/// The interrupted FP state stays live. Linux only invalidates the CPU
/// ownership of the saved state (`fpsimd_save_and_flush_current_state` ->
/// `fpsimd_flush_task_state`), which never clears register contents, and this
/// kernel's eager switching has no lazy owner to invalidate either.
#[cfg(target_arch = "aarch64")]
fn sigreturn_badframe(
    current: &crate::task::UserTaskRef,
    uctx: &mut UserContext,
) -> crate::StarryResult<isize> {
    let _ = current.as_thread().unblock_next_signal_check();
    let fault_address = uctx.sp();
    let code = frame_fault_code(current, fault_address);
    raise_signal_fatal(
        SignalInfo::new_fault(Signo::SIGSEGV, code, fault_address),
        uctx,
    )?;
    Ok(0)
}

/// Classifies a rejected signal frame the way Linux `arm64_notify_segfault` does.
///
/// The reported address is the frame's stack pointer, and Linux distinguishes a
/// present mapping (`SEGV_ACCERR`) from an unmapped address (`SEGV_MAPERR`).
#[cfg(target_arch = "aarch64")]
fn frame_fault_code(current: &crate::task::UserTaskRef, fault_address: usize) -> i32 {
    let Ok(aspace) = current.as_thread().proc_data.pin_aspace() else {
        return SEGV_MAPERR;
    };
    let mapped = aspace
        .lock()
        .find_area_snapshot(ax_memory_addr::VirtAddr::from_usize(fault_address))
        .is_some();
    if mapped { SEGV_ACCERR } else { SEGV_MAPERR }
}

pub fn sys_rt_sigtimedwait(
    current: &crate::task::UserTaskRef,
    uctx: &mut UserContext,
    set: *const SignalSet,
    info: *mut siginfo,
    timeout: *const timespec,
    sigsetsize: usize,
) -> StarryResult<isize> {
    check_sigset_size(sigsetsize)?;

    let set = unsafe { set.vm_read_uninit(current)?.assume_init() };

    let timeout = if let Some(ts) = timeout.nullable() {
        let ts = unsafe { ts.vm_read_uninit(current)?.assume_init() };
        Some(ts.try_into_time_value()?)
    } else {
        None
    };

    debug!("sys_rt_sigtimedwait => set = {set:?}, timeout = {timeout:?}");

    let curr = current;
    let thr = curr.as_thread();
    let signal = thr.signal();

    let old_blocked = signal.blocked();
    // Publish the sigwait state so that send_signal skips is_ignore() for
    // signals this thread is waiting for. We do NOT unblock the waited signals:
    // dequeue_signal(&set) can already retrieve blocked pending signals, and
    // keeping them blocked prevents check_signals from racing to dequeue and
    // discard them as default-ignore (e.g. SIGCHLD/SIGURG).
    signal.begin_sigwait(set);

    uctx.set_retval(-Errno::EINTR.into_raw() as usize);
    let fut = poll_fn(|cx| {
        if let Some(sig) = signal.dequeue_signal(&set) {
            Poll::Ready(Some(sig))
        } else if check_signals(current, uctx, Some(old_blocked), None) {
            Poll::Ready(None)
        } else {
            signal.register_sigwait_waker(cx.waker());
            // Recheck after publishing the executor waker. A waited signal
            // arriving before registration is already pending; one arriving
            // after this check wakes the registered future.
            if let Some(sig) = signal.dequeue_signal(&set) {
                Poll::Ready(Some(sig))
            } else if check_signals(current, uctx, Some(old_blocked), None) {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        }
    });

    let sig = match block_on_user_timeout(curr, timeout, fut) {
        UserWaitOutcome::Ready(sig) => sig,
        UserWaitOutcome::Interrupted => None,
        UserWaitOutcome::TimedOut => {
            signal.finish_sigwait();
            return Err(crate::StarryError::WouldBlock);
        }
    };
    let Some(sig) = sig else {
        // Interrupted
        signal.finish_sigwait();
        return Ok(0);
    };

    signal.finish_sigwait();

    if let Some(info) = info.nullable() {
        info.cast::<SignalInfo>().vm_write(current, sig)?;
    }

    Ok(sig.signo() as _)
}

fn deliver_sigsuspend_signal(
    current: &UserTaskRef,
    uctx: &mut UserContext,
    old_blocked: SignalSet,
) -> bool {
    let thr = current.as_thread();
    match check_signals_with_outcome(current, uctx, Some(old_blocked), None) {
        SignalCheckOutcome::HandlerInstalled => true,
        SignalCheckOutcome::HandledInKernel | SignalCheckOutcome::None => {
            thr.pending_exit() || thr.signal().is_exiting()
        }
    }
}

pub fn sys_rt_sigsuspend(
    current: &crate::task::UserTaskRef,
    uctx: &mut UserContext,
    set: *const SignalSet,
    sigsetsize: usize,
) -> StarryResult<isize> {
    check_sigset_size(sigsetsize)?;

    let curr = current;
    let thr = curr.as_thread();

    let set = unsafe { set.vm_read_uninit(current)?.assume_init() };
    let old_blocked = thr.signal().set_blocked(set);

    // sigsuspend always returns -EINTR when a signal is caught.
    // Set this in uctx before signal delivery so it is saved in SignalFrame.
    uctx.set_retval(-Errno::EINTR.into_raw() as usize);

    loop {
        if deliver_sigsuspend_signal(current, uctx, old_blocked) {
            break;
        }
        let outcome = block_on_user(
            curr,
            poll_fn(|_cx| {
                if deliver_sigsuspend_signal(current, uctx, old_blocked) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        );
        if matches!(outcome, UserWaitOutcome::Ready(())) {
            break;
        }
        // `UserWaitOutcome::Interrupted` can occur when a wake races between
        // `poll_fn` returning `Pending` and `task.poll_interrupt()`, or on a
        // stale/ignored/non-fatal kernel-handled signal (e.g. SIGSTOP/SIGCONT).
        // Loop to re-check under `old_blocked` instead of returning early and
        // leaking the temporary mask `set`.
    }

    // sigsuspend always returns -EINTR
    Err(StarryError::Interrupted)
}

pub fn sys_sigaltstack(
    current: &crate::task::UserTaskRef,
    ss: *const SignalStack,
    old_ss: *mut SignalStack,
) -> crate::StarryResult<isize> {
    let curr = current;
    let sig = curr.as_thread().signal();

    if let Some(old_ss) = old_ss.nullable() {
        old_ss.vm_write(current, sig.stack())?;
    }

    if let Some(ss) = ss.nullable() {
        let ss = unsafe { ss.vm_read_uninit(current)?.assume_init() };
        if sig.stack_active() {
            return Err(StarryError::OperationNotPermitted);
        }
        if ss.flags & !(SS_DISABLE | SS_ONSTACK | SS_FLAG_BITS) != 0 {
            return Err(StarryError::InvalidInput);
        }
        if ss.flags & SS_DISABLE == 0 && ss.size < MINSIGSTKSZ as usize {
            return Err(StarryError::NoMemory);
        }
        sig.set_stack(ss);
    }
    Ok(0)
}

#[cfg(all(test, not(axtest)))]
fn signal_sigset_size_and_signo_validation_rules_hold_for_test() -> bool {
    use core::mem::size_of;

    use starry_signal::SignalSet;

    // check_sigset_size: only accepts exact size of SignalSet.
    let correct_size = size_of::<SignalSet>();
    let ok = check_sigset_size(correct_size).is_ok();
    let too_small = check_sigset_size(correct_size - 1).is_err();
    let too_big = check_sigset_size(correct_size + 1).is_err();
    let zero = check_sigset_size(0).is_err();

    // parse_signo: valid signos (1-64) parse; 0, >64, and >255 (including
    // values whose low byte aliases 1..=64) must fail without u8 truncation.
    let valid_signo = parse_signo(9).is_ok(); // SIGKILL
    let valid_signo2 = parse_signo(19).is_ok(); // SIGSTOP
    let zero_signo = parse_signo(0).is_err(); // 0 is not a valid signo
    let above_rtmax = parse_signo(65).is_err(); // > SIGRT32 (64)
    let overflow_zero = parse_signo(256).is_err();
    let overflow_sighup = parse_signo(257).is_err(); // 256 + SIGHUP
    let overflow_sigkill = parse_signo(265).is_err(); // 256 + SIGKILL
    let negative_sigkill = parse_signo((-247i32) as u32).is_err(); // (-247) & 0xff == SIGKILL

    ok && too_small
        && too_big
        && zero
        && valid_signo
        && valid_signo2
        && zero_signo
        && above_rtmax
        && overflow_zero
        && overflow_sighup
        && overflow_sigkill
        && negative_sigkill
}

#[cfg(all(test, not(axtest)))]
fn signal_sigset_and_signo_validation_rules_hold_for_test() -> bool {
    use core::mem::size_of;

    use starry_signal::SignalSet;

    // Test check_sigset_size
    let correct_size = size_of::<SignalSet>();
    assert!(check_sigset_size(correct_size).is_ok());
    assert!(check_sigset_size(correct_size - 1).is_err());
    assert!(check_sigset_size(correct_size + 1).is_err());
    assert!(check_sigset_size(0).is_err());

    // Test parse_signo
    assert!(parse_signo(1).is_ok()); // SIGHUP
    assert!(parse_signo(9).is_ok()); // SIGKILL
    assert!(parse_signo(0).is_err()); // Invalid signo
    assert!(parse_signo(255).is_err()); // Out of range

    true
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn signal_sigset_size_and_signo_validation_rules_hold() {
        assert!(super::signal_sigset_size_and_signo_validation_rules_hold_for_test());
    }

    #[test]
    fn signal_sigset_and_signo_validation_rules_hold() {
        assert!(super::signal_sigset_and_signo_validation_rules_hold_for_test());
    }
}
