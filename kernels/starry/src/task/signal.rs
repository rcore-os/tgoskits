use alloc::sync::Arc;
#[cfg(target_arch = "riscv64")]
use core::mem::{MaybeUninit, align_of, size_of};

use ax_cpu::user::UserContext;
use linux_raw_sys::general::{CLD_CONTINUED, CLD_STOPPED, CLD_TRAPPED, RLIMIT_RTTIME};

use super::{
    PgidNumber, PidIdentity, PidView, ProcessData, ProcessGroup, ROOT_PID_NS, RttimeLimitAction,
    TgidNumber, Thread, TidNumber, UserTaskRef, current_user_task, do_exit,
    get_process_data_by_number, get_process_group_by_number, get_task_by_number,
    signal_publication::publish_before_fatal_stop_release,
};
#[cfg(target_arch = "riscv64")]
use crate::mm::vm_read_slice;
use crate::{
    StarryError, StarryResult,
    mm::UserMemoryProvider,
    signal::{SignalInfo, SignalOSAction, SignalSet, Signo},
    task::future::{UserWaitOutcome, block_on, block_on_user},
};

/// Saved register state and policy for restarting an interrupted syscall.
pub struct SyscallRestartInfo {
    /// First argument register value before the syscall overwrote it.
    pub saved_a0: usize,
    /// Syscall number register value. On x86_64 rax holds both the
    /// syscall number and the return value, so restarting requires
    /// restoring it to the syscall number.
    pub saved_sysno: usize,
    /// Return PC at syscall entry; preserve a debugger's redirected context.
    pub continuation_ip: usize,
    /// Distinguishes an internal restart code from a userspace-facing EINTR.
    pub without_handler: bool,
}

impl SyscallRestartInfo {
    pub(super) fn restore_context(&self, uctx: &mut UserContext) {
        if uctx.ip() != self.continuation_ip
            || (uctx.retval() as isize) != -(crate::Errno::EINTR.into_raw() as isize)
        {
            return;
        }
        let restart_ip = self.continuation_ip - uctx.syscall_insn_len();
        uctx.set_ip(restart_ip);
        uctx.set_arg0(self.saved_a0);
        // x86_64 shares the syscall-number and return-value register. The
        // other supported architectures retain their separate syscall number.
        #[cfg(target_arch = "x86_64")]
        uctx.set_sysno(self.saved_sysno);
        #[cfg(not(target_arch = "x86_64"))]
        let _ = self.saved_sysno;
    }
}

#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy)]
struct UserStackFrame {
    fp: usize,
    ra: usize,
}

#[cfg(target_arch = "riscv64")]
fn read_user_stack_frame(current: &UserTaskRef, fp: usize) -> Option<UserStackFrame> {
    let frame_addr = fp.checked_sub(size_of::<UserStackFrame>())?;
    if frame_addr == 0 || !frame_addr.is_multiple_of(align_of::<usize>()) {
        return None;
    }

    let mut words = [MaybeUninit::<usize>::uninit(); 2];
    vm_read_slice(current, frame_addr as *const usize, &mut words).ok()?;

    Some(UserStackFrame {
        fp: unsafe { words[0].assume_init() },
        ra: unsafe { words[1].assume_init() },
    })
}

#[cfg(target_arch = "riscv64")]
fn dump_user_backtrace(current: &UserTaskRef, uctx: &UserContext) {
    const MAX_USER_FRAMES: usize = 32;

    let mut fp = uctx.regs.s0;
    let sp = uctx.regs.sp;
    warn!(
        "user backtrace:\n  #00 pc={:#018x} ra={:#018x} sp={:#018x} fp={:#018x}",
        uctx.sepc, uctx.regs.ra, sp, fp
    );

    for depth in 1..MAX_USER_FRAMES {
        let Some(frame) = read_user_stack_frame(current, fp) else {
            warn!("  <unwind stopped: unreadable frame at fp={:#018x}>", fp);
            break;
        };

        if frame.fp == 0 || frame.ra == 0 {
            break;
        }
        if frame.fp <= fp {
            warn!(
                "  <unwind stopped: non-growing fp {:#018x} after {:#018x}>",
                frame.fp, fp
            );
            break;
        }

        let frame_sp = frame.fp - size_of::<UserStackFrame>();
        warn!(
            "  #{:02} pc={:#018x} sp={:#018x} fp={:#018x}",
            depth, frame.ra, frame_sp, frame.fp
        );
        fp = frame.fp;
    }
}

#[cfg(not(target_arch = "riscv64"))]
fn dump_user_backtrace(_current: &UserTaskRef, _uctx: &UserContext) {}

/// Dump user-mode register state once the signal disposition really terminates.
fn dump_user_crash_context(current: &UserTaskRef, uctx: &UserContext) {
    #[cfg(target_arch = "riscv64")]
    {
        let r = &uctx.regs;
        warn!(
            "user register dump:\n  pc(sepc)={:#018x} ra={:#018x} sp={:#018x}\n  gp={:#018x}  \
             tp={:#018x}  s0/fp={:#018x} s1={:#018x}\n  a0={:#018x} a1={:#018x} a2={:#018x} \
             a3={:#018x}\n  a4={:#018x} a5={:#018x} a6={:#018x} a7={:#018x}\n  s2={:#018x} \
             s3={:#018x} s4={:#018x} s5={:#018x}\n  s6={:#018x} s7={:#018x} s8={:#018x} \
             s9={:#018x}\n  s10={:#018x} s11={:#018x} t3={:#018x} t4={:#018x}\n  t5={:#018x} \
             t6={:#018x}",
            uctx.sepc,
            r.ra,
            r.sp,
            r.gp,
            r.tp,
            r.s0,
            r.s1,
            r.a0,
            r.a1,
            r.a2,
            r.a3,
            r.a4,
            r.a5,
            r.a6,
            r.a7,
            r.s2,
            r.s3,
            r.s4,
            r.s5,
            r.s6,
            r.s7,
            r.s8,
            r.s9,
            r.s10,
            r.s11,
            r.t3,
            r.t4,
            r.t5,
            r.t6,
        );
    }
    #[cfg(target_arch = "aarch64")]
    {
        warn!(
            "user register dump:\n  pc(elr)={:#018x} spsr={:#018x}\n  x0={:#018x} x1={:#018x} \
             x2={:#018x} x3={:#018x}\n  x29(fp)={:#018x} x30(lr)={:#018x}",
            uctx.elr, uctx.spsr, uctx.x[0], uctx.x[1], uctx.x[2], uctx.x[3], uctx.x[29], uctx.x[30],
        );
    }
    #[cfg(target_arch = "x86_64")]
    {
        warn!(
            "user register dump:\n  rip={:#018x} rsp={:#018x} rflags={:#018x}\n  rax={:#018x} \
             rdi={:#018x} rsi={:#018x} rdx={:#018x}",
            uctx.rip,
            uctx.rsp,
            uctx.rflags,
            uctx.regs.rax,
            uctx.regs.rdi,
            uctx.regs.rsi,
            uctx.regs.rdx,
        );
    }
    #[cfg(target_arch = "loongarch64")]
    {
        let r = &uctx.regs;
        warn!(
            "user register dump:\n  era={:#018x} ra={:#018x} sp={:#018x} tp={:#018x}\n  \
             a0={:#018x} a1={:#018x} a2={:#018x} a3={:#018x}",
            uctx.era, r.ra, r.sp, r.tp, r.a0, r.a1, r.a2, r.a3,
        );
    }
    #[cfg(not(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "x86_64",
        target_arch = "loongarch64",
    )))]
    {
        warn!("user register dump: not implemented for this arch");
    }

    dump_user_backtrace(current, uctx);
}

/// Block the current thread in a ptrace stop.
///
/// Returns `Some(resume_signo)` if the thread was traced and is now being
/// resumed by the tracer. `None` means the thread was not traced (no
/// `PTRACE_TRACEME`). The optional `resume_signo` is the signal the tracer
/// chose to inject on resume (via `PTRACE_CONT(sig)`); `None` within the
/// outer `Some` means suppress the original signal.
pub fn ptrace_stop_current(
    thr: &Thread,
    signo: Signo,
    uctx: &mut UserContext,
) -> Option<Option<Signo>> {
    ptrace_stop_current_impl(thr, signo, uctx, None)
}

pub(crate) fn ptrace_syscall_stop_current(
    thr: &Thread,
    signo: Signo,
    uctx: &mut UserContext,
    phase: super::PtraceSyscallPhase,
    syscall_no: usize,
    original_arg0: usize,
) -> Option<Option<Signo>> {
    ptrace_stop_current_impl(
        thr,
        signo,
        uctx,
        Some((phase, syscall_no, original_arg0)),
    )
}

/// Handles an inherited initial ptrace stop once when a newly created user
/// thread starts, distinguishing no stop, still stopped, and already resumed
/// before first run.
///
/// Returns `None` if no initial ptrace stop existed. Returns
/// `Some(resume_signo)` when an initial stop was handled; any non-zero
/// `resume_signo` injected by the tracer on resume or detach is queued onto
/// this thread before returning so the subsequent `check_signals` pass delivers
/// it before the first user instruction.
pub fn handle_initial_ptrace_stop_current(
    thr: &Thread,
    uctx: &mut UserContext,
) -> Option<Option<Signo>> {
    let resume_signo = handle_initial_ptrace_stop_with(
        &thr.proc_data,
        &thr.pid_identity(),
        uctx,
        |relation_id, signo, tracer, wait_uctx| {
            notify_ptrace_waiter(thr, &tracer, signo);
            wait_ptrace_resume(thr, thr.tid(), relation_id, wait_uctx, false)
        },
        |resumed_uctx, fp_data| {
            publish_resumed_ptrace_context(thr, resumed_uctx, fp_data, false);
        },
    )?;
    if let Some(signo) = resume_signo {
        deliver_initial_ptrace_resume_signal_with(
            &thr.proc_data,
            &thr.pid_identity(),
            thr.signal().signal_blocked(signo),
            signo,
            |sig| {
                let _ = queue_thread_signal(thr, SignalInfo::new_kernel(sig));
            },
        );
    }
    Some(resume_signo)
}

pub(crate) fn deliver_initial_ptrace_resume_signal_with(
    proc_data: &ProcessData,
    target: &Arc<PidIdentity>,
    signal_blocked: bool,
    signo: Signo,
    enqueue: impl FnOnce(Signo),
) {
    let tid = TidNumber::from(target.root_number());
    // The inherited initial stop is a signal-delivery-stop for SIGSTOP
    // (matching Linux `ptrace_init_task` -> `ptrace_signal`). When the tracer
    // injects a non-zero signal on resume or detach, deliver it directly when
    // unblocked without entering a second signal-delivery-stop; if the signal
    // is currently blocked, queue it normally without bypassing future ptrace
    // stops once unblocked.
    if signo != Signo::SIGKILL && !signal_blocked && proc_data.is_thread_ptraced(target) {
        proc_data.set_ptrace_resume_signal_bypass_for(tid, signo);
    }
    enqueue(signo);
}

pub(crate) fn handle_initial_ptrace_stop_with(
    proc_data: &ProcessData,
    target: &Arc<PidIdentity>,
    uctx: &mut UserContext,
    wait_stopped: impl FnOnce(
        super::PtraceRelationToken,
        Signo,
        Arc<PidIdentity>,
        &mut UserContext,
    ) -> Option<Signo>,
    on_resumed: impl FnOnce(&mut UserContext, Option<super::PtraceStopFpData>),
) -> Option<Option<Signo>> {
    match proc_data.inspect_initial_ptrace_stop_for(target) {
        super::InitialPtraceStop::None => None,
        super::InitialPtraceStop::Stopped {
            relation_id,
            signo,
            tracer,
        } => Some(wait_stopped(relation_id, signo, tracer, uctx)),
        super::InitialPtraceStop::Resumed { relation_id } => {
            let tid = TidNumber::from(target.root_number());
            let resume_signo = if let Some((resume_uctx, fp_data, resume_signo)) =
                proc_data.take_ptrace_stop_resume_state_for(tid, relation_id)
            {
                *uctx = resume_uctx;
                on_resumed(uctx, fp_data);
                resume_signo
            } else {
                None
            };
            Some(resume_signo)
        }
    }
}

fn publish_resumed_ptrace_context(
    thr: &Thread,
    uctx: &mut UserContext,
    fp_data: Option<super::PtraceStopFpData>,
    is_syscall_entry: bool,
) {
    if let Some(fp) = fp_data {
        super::restore_ptrace_fp_data(fp, uctx);
    }
    // Publish the resumed user context as soon as the stop record is
    // consumed so any subsequent ordinary blocked snapshot reflects
    // tracer register edits rather than the pre-stop trap.
    thr.publish_user_trap(uctx, is_syscall_entry);
}

fn wait_ptrace_resume(
    thr: &Thread,
    tid: TidNumber,
    relation_id: super::PtraceRelationToken,
    uctx: &mut UserContext,
    is_syscall_entry: bool,
) -> Option<Signo> {
    let task = current_user_task();
    loop {
        // TASK_TRACED is released by the tracer or fatal state, not by an
        // ordinary signal's scheduler notification. Acknowledge first, then
        // recheck persistent exit state so a fatal wake cannot be lost here.
        let stale_interrupts = thr.interrupt_snapshot();
        thr.acknowledge_interrupt(stale_interrupts);
        if thr.pending_exit()
            || thr.has_exit_request()
            || thr.proc_data.signal.group_exit_status().is_some()
            || thr.signal().pending().has(Signo::SIGKILL)
        {
            if thr.proc_data.signal.group_exit_status().is_some()
                || thr.signal().pending().has(Signo::SIGKILL)
            {
                thr.proc_data.clear_ptrace_stop();
            } else {
                thr.proc_data
                    .clear_ptrace_stop_for_relation(tid, relation_id);
            }
            return None;
        }

        let wait_result = block_on_user(
            &task,
            super::process_wait::wait_on_pollset(thr.proc_data.ptrace_stop_event(), || {
                thr.proc_data
                    .ptrace_stop_released_for(tid, relation_id)
                    .then_some(())
            }),
        );
        if matches!(wait_result, UserWaitOutcome::Ready(())) {
            break;
        }
    }

    let (resume_uctx, fp_data, resume_signo) = thr
        .proc_data
        .take_ptrace_stop_resume_state_for(tid, relation_id)?;
    *uctx = resume_uctx;
    publish_resumed_ptrace_context(thr, uctx, fp_data, is_syscall_entry);
    resume_signo
}

fn ptrace_stop_current_impl(
    thr: &Thread,
    signo: Signo,
    uctx: &mut UserContext,
    syscall: Option<(super::PtraceSyscallPhase, usize, usize)>,
) -> Option<Option<Signo>> {
    let target_identity = thr.pid_identity();
    let tid = thr.tid();
    let relation_id = thr.proc_data.prepare_ptrace_stop_for(&target_identity)?;
    let is_syscall_entry = matches!(syscall, Some((super::PtraceSyscallPhase::Entry, _, _)));
    let kind = match syscall {
        Some((phase, syscall_no, original_arg0)) => {
            super::PtraceStopKind::syscall(phase, syscall_no, original_arg0)
        }
        None => super::PtraceStopKind::Signal,
    };

    let tracer = loop {
        // Capture FP state outside all ptrace locks; it is installed only if
        // the atomic `traced_threads -> stops` commit succeeds for this exact
        // relation token, so an aborted stop never leaks FP data or consumes a
        // newer relation's pending event.
        let fp_data = super::capture_current_fp_for_ptrace();
        match thr.proc_data.commit_ptrace_stop_for(
            &target_identity,
            relation_id,
            signo,
            uctx,
            kind,
            fp_data,
        ) {
            super::PtraceStopCommit::Committed(tracer) => break tracer,
            super::PtraceStopCommit::Aborted => return None,
            super::PtraceStopCommit::Busy => {
                block_on(super::process_wait::wait_on_pollset(
                    thr.proc_data.ptrace_stop_event(),
                    || {
                        (!thr.proc_data.has_ptrace_stop(tid)
                            || !thr
                                .proc_data
                                .is_ptrace_relation_active(&target_identity, relation_id))
                        .then_some(())
                    },
                ));
            }
        }
    };

    notify_ptrace_waiter(thr, &tracer, signo);
    let resume_signo = wait_ptrace_resume(thr, tid, relation_id, uctx, is_syscall_entry);
    Some(resume_signo)
}

fn notify_ptrace_waiter(thr: &Thread, tracer: &Arc<PidIdentity>, signo: Signo) {
    if let Some(parent_data) = tracer.live_data() {
        let sigchld = new_sigchld_for_receiver(
            &parent_data,
            thr.proc_data.proc.pid(),
            thr.cred().uid,
            CLD_TRAPPED as i32,
            signo as i32,
        );
        let _ = send_signal_to_process_data(&parent_data, Some(sigchld));
        // Ptrace stop report is published before waking waiters.
        unsafe { parent_data.child_exit_event().wake(axpoll::IoEvents::IN) };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SignalCheckOutcome {
    None,
    HandlerInstalled,
    HandledInKernel,
}

impl SignalCheckOutcome {
    fn delivered(self) -> bool {
        !matches!(self, Self::None)
    }
}

pub fn check_signals(
    current: &UserTaskRef,
    uctx: &mut UserContext,
    restore_blocked: Option<SignalSet>,
    restart_info: Option<&SyscallRestartInfo>,
) -> bool {
    check_signals_with_outcome(current, uctx, restore_blocked, restart_info).delivered()
}

pub(crate) fn check_signals_with_outcome(
    current: &UserTaskRef,
    uctx: &mut UserContext,
    restore_blocked: Option<SignalSet>,
    restart_info: Option<&SyscallRestartInfo>,
) -> SignalCheckOutcome {
    let thr = current.as_thread();
    if thr.signal().is_exiting() {
        return SignalCheckOutcome::None;
    }
    if thr.take_deadline_overrun() {
        queue_thread_signal(thr, SignalInfo::new_kernel(Signo::SIGXCPU));
    }

    // Honor zap requests before consulting the signal queue. A sibling
    // performing `execve` set this flag, and we must do a thread-only
    // exit (no `group_exit`) so the new image is left intact.
    //
    // `take_exit_request` consumes the flag atomically so the outer
    // `while check_signals(...)` drain loop (see `task/user.rs`) doesn't
    // re-enter `do_exit` for the same zap. After `do_exit` runs, the
    // task's `exit` flag is set; control returns through the drain loop
    // and the user-task outer loop bails on `pending_exit()`.
    if thr.take_exit_request() {
        do_exit(0, false);
        return SignalCheckOutcome::HandledInKernel;
    }

    let mut user_memory = UserMemoryProvider::new(current);
    let Some((sig, os_action)) = thr.signal().check_signals_with_backend(
        &crate::signal::arch::NativeSignalFrame,
        &mut user_memory,
        uctx,
        restore_blocked,
        |uctx, _sig, restartable| {
            // Apply the SA_RESTART decision once per interrupted syscall.
            // Wait-family restart decisions survive kernel-only stop/continue
            // processing until a user handler decides their disposition. The
            // saved PC check prevents applying the adjustment twice.
            if let Some(info) = restart_info
                && restartable
            {
                info.restore_context(uctx);
            }
        },
        || {
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            {
                let state = ax_runtime::thread::capture_current_user_fp_state().expect(
                    "signal delivery must capture FPU state from ordinary current task context",
                );
                crate::signal::arch::SignalFpState::new(state)
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                crate::signal::arch::SignalFpState
            }
        },
    ) else {
        return SignalCheckOutcome::None;
    };

    let signo = sig.signo();

    if signo != Signo::SIGKILL
        && !thr
            .proc_data
            .take_ptrace_resume_signal_bypass_for(thr.tid(), signo)
        && let Some(resume_signo) = ptrace_stop_current(thr, signo, uctx)
    {
        match resume_signo {
            None => return SignalCheckOutcome::HandledInKernel,
            Some(new_signo) if new_signo != signo => {
                thr.proc_data
                    .set_ptrace_resume_signal_bypass_for(thr.tid(), new_signo);
                queue_thread_signal(thr, SignalInfo::new_kernel(new_signo));
                return SignalCheckOutcome::HandledInKernel;
            }
            Some(_) => {}
        }
    }

    // Only dump register state when the terminating signal is the same
    // synchronous fault signo that raise_signal_fatal force-delivered to
    // this thread. Matching by signo prevents a low-numbered pending
    // signal (e.g. a queued SIGTERM that landed before the SIGSEGV from
    // a page fault) from consuming the flag and either dumping in the
    // wrong context or swallowing the dump entirely when it had a user
    // handler. `compare_exchange` clears the slot only on a match, so
    // unrelated signals leave the flag intact for the real fault
    // signal that follows.
    let dump_on_terminate = thr.claim_fault_dump(signo as u8);

    let outcome = if os_action == SignalOSAction::NoFurtherAction {
        SignalCheckOutcome::HandlerInstalled
    } else {
        SignalCheckOutcome::HandledInKernel
    };
    match os_action {
        SignalOSAction::Terminate => {
            if dump_on_terminate {
                dump_user_crash_context(current, uctx);
            }
            do_exit(signo as i32, true);
        }
        SignalOSAction::CoreDump => {
            if dump_on_terminate {
                dump_user_crash_context(current, uctx);
            }
            do_exit(128 + signo as i32, true);
        }
        SignalOSAction::Stop => do_job_stop(thr, signo, uctx),
        SignalOSAction::Continue => {}
        SignalOSAction::NoFurtherAction => {}
    }
    outcome
}

pub(super) fn queue_rttime_limit_signal_from_scheduler_tick(thr: &Thread, _observed_ns: u64) {
    if thr.proc_data.rlimit_current(RLIMIT_RTTIME) == u64::MAX {
        return;
    }
    // Serialize the threshold decision and shared soft-limit advance with
    // prlimit writers and watchdogs running for other threads in this group.
    let update = thr.proc_data.rlimit_update(RLIMIT_RTTIME);
    let limit = update.snapshot();
    let (soft_limit_us, hard_limit_us) = (limit.current, limit.max);
    if soft_limit_us == u64::MAX {
        return;
    }
    let Some((ticks, period)) = thr.cpu_time().realtime_ticks() else {
        return;
    };
    let action = super::check_realtime_tick_limit(ticks, period, soft_limit_us, hard_limit_us);
    let signo = match action {
        RttimeLimitAction::None => return,
        RttimeLimitAction::Soft => {
            update.replace(super::Rlimit::new(
                soft_limit_us.wrapping_add(1_000_000),
                hard_limit_us,
            ));
            Signo::SIGXCPU
        }
        RttimeLimitAction::Hard => {
            drop(update);
            Signo::SIGKILL
        }
    };
    // Resource-limit locks must not cover signal publication or task wakeup.
    let _ = send_signal_to_process_data(&thr.proc_data, Some(SignalInfo::new_kernel(signo)));
}

/// Notify a process's parent of a job-control state change by sending it
/// `SIGCHLD` (with `CLD_STOPPED`/`CLD_CONTINUED`) and waking its `waitpid`.
fn notify_parent_job_change(proc_data: &ProcessData, code: i32, status: i32) {
    let proc = &proc_data.proc;
    let Some(parent) = proc.parent() else {
        return;
    };
    let Ok(parent_data) = get_process_data_by_number(parent.pid()) else {
        return;
    };
    // si_uid carries the child's real UID; read it from any live thread.
    let child_uid = proc
        .threads()
        .into_iter()
        .next()
        .and_then(|tid| get_task_by_number(tid).ok())
        .map_or(0, |task| task.as_thread().cred().uid);
    let sig = new_sigchld_for_receiver(&parent_data, proc.pid(), child_uid, code, status);
    let _ = send_signal_to_process(parent.pid(), Some(sig));
    // Job-control report is published before waking waiters.
    unsafe { parent_data.child_exit_event().wake(axpoll::IoEvents::IN) };
}

/// Builds child status in the namespace of the process that will dequeue it.
pub(crate) fn new_sigchld_for_receiver(
    receiver: &ProcessData,
    child_pid: TgidNumber,
    child_uid: u32,
    code: i32,
    status: i32,
) -> SignalInfo {
    let child_pid = ROOT_PID_NS
        .lookup(child_pid.pid_number())
        .and_then(|identity| {
            PidView::new(receiver.identity().active_namespace()).visible_number(&identity)
        })
        .map_or(0, |pid| pid.get());
    SignalInfo::new_sigchld(child_pid, child_uid, code, status)
}

/// Enter a job-control stop: record the stop, notify the parent, then park the
/// current thread until `SIGCONT` clears the stop (or `SIGKILL` force-resumes it
/// so the kill can proceed). A seized tracer may wake this loop solely to
/// publish `PTRACE_EVENT_STOP`; that wake does not release the job stop.
///
/// Uses a plain block, not [`interruptible`],
/// because an ordinary signal must **not** wake a stopped process; only
/// continue/kill clear `is_job_stopped`.
///
/// The STOP-immediately-followed-by-CONT race (e.g. busybox `killall5 -STOP`
/// then `-CONT`) is closed by snapshotting `continue_generation` *before*
/// recording the stop: if a `SIGCONT` bumped the generation in between,
/// [`ProcessData::set_job_stopped`] returns `false` and we never park. This
/// replaces the pending-signal scrubbing the reference design used (which would
/// require modifying the signal module).
///
/// Known limitations (acceptable for the single-threaded shells/tools this
/// targets):
/// - Only the thread that dequeues the stop signal parks; sibling threads of a
///   multi-threaded process keep running until they next hit a stop signal.
///   Linux stops every thread in the group.
fn do_job_stop(thr: &Thread, signo: Signo, uctx: &mut UserContext) {
    let proc_data = &thr.proc_data;
    // Snapshot before recording the stop so a racing SIGCONT (which advances the
    // generation) cancels this stop.
    let continue_gen = proc_data.continue_generation();
    let tid = thr.tid();
    if !proc_data.set_job_stopped(signo, continue_gen, tid) {
        return;
    }
    notify_parent_job_change(proc_data, CLD_STOPPED as i32, signo as i32);

    let tid = thr.tid();
    let cont_event = proc_data.cont_event();
    while proc_data.is_job_stopped() {
        if proc_data.has_ptrace_pending_event_for(tid) {
            match ptrace_stop_current(thr, signo, uctx) {
                // Linux re-reports a seized group stop after a tracer supplies
                // SIGCONT to resume its PTRACE_EVENT_STOP. The signal is not a
                // signal-delivery stop, so it must not release the job stop yet.
                Some(Some(Signo::SIGCONT)) => {
                    let _ = proc_data.queue_ptrace_event_if_option(
                        &thr.pid_identity(),
                        0,
                        crate::syscall::ptrace::PTRACE_EVENT_STOP,
                        0,
                    );
                }
                // A subsequent zero-signal ptrace resume leaves the group stop
                // and resumes user execution. There is no user-visible SIGCONT
                // delivery to enqueue on this path.
                Some(None) if proc_data.set_job_continued() => {
                    notify_parent_job_change(
                        proc_data,
                        CLD_CONTINUED as i32,
                        Signo::SIGCONT as i32,
                    );
                }
                _ => {}
            }
            continue;
        }

        block_on(super::process_wait::wait_on_pollset(&cont_event, || {
            (!proc_data.is_job_stopped() || proc_data.has_ptrace_pending_event_for(tid))
                .then_some(())
        }));
    }
}

pub fn with_blocked_signals<R>(
    blocked: Option<SignalSet>,
    f: impl FnOnce() -> crate::StarryResult<R>,
) -> crate::StarryResult<R> {
    let curr = current_user_task();
    let sig = curr.as_thread().signal();

    let Some(blocked) = blocked else {
        return f();
    };

    let old_blocked = sig.set_blocked(blocked);
    let has_deliverable_signal = || !(sig.pending() & !sig.blocked()).is_empty();
    // A signal may already be pending under the caller's mask. Once the
    // temporary pselect/ppoll mask makes it deliverable, publish the same
    // sticky interruption that a newly arriving signal would publish.
    if has_deliverable_signal() {
        curr.interrupt();
    }

    let result = f();
    if matches!(&result, Err(crate::StarryError::Interrupted)) {
        // Keep the temporary mask active through the return-to-user signal
        // scan. This also closes the window where a signal arrives after the
        // wait reports interruption but before the syscall restores its mask.
        // The signal frame records old_blocked, and rt_sigreturn restores it
        // after the handler, matching Linux's saved_sigmask contract. If no
        // signal remains deliverable, the safe-point scan restores it directly.
        curr.as_thread().defer_signal_mask_restore(old_blocked);
    } else {
        sig.set_blocked(old_blocked);
    }
    result
}

/// Sends a signal to a thread.
pub fn send_signal_to_thread(
    tgid: Option<TgidNumber>,
    tid: TidNumber,
    sig: Option<SignalInfo>,
) -> StarryResult<()> {
    let task = get_task_by_number(tid)?;
    let expected_process = tgid
        .map(get_process_data_by_number)
        .transpose()?
        .map(|process| process.identity());
    send_signal_to_task(&task, expected_process, sig).map(|_| ())
}

/// Queues a thread signal under the common clone/exit publication gate.
/// All scheduler notifications happen after the gate and disposition lock.
pub(crate) fn queue_thread_signal(thread: &Thread, sig: SignalInfo) -> bool {
    let signo = sig.signo();
    let Some(deliverable) = queue_thread_signal_status(thread, sig) else {
        return false;
    };
    wake_queued_thread_signal(thread, signo, deliverable);
    deliverable
}

/// Returns `None` when thread exit won the publication gate.
fn queue_thread_signal_status(thread: &Thread, sig: SignalInfo) -> Option<bool> {
    let process = &thread.proc_data;
    let deliverable = {
        let _update = process.thread_group_update();
        if thread.signal().is_exiting() {
            return None;
        }
        let defer_fatal = process.is_thread_ptraced(&thread.pid_identity())
            || process.is_job_stopped();
        thread.signal().try_send_signal(sig, defer_fatal)?
    };
    Some(deliverable)
}

fn wake_queued_thread_signal(thread: &Thread, signo: Signo, deliverable: bool) {
    let process = &thread.proc_data;
    thread.signal().wake_sigwait(signo);
    if !wake_exiting_signal_group(process)
        && deliverable
        && let Some(id) = thread.scheduler_id()
        && let Ok(handle) = ax_runtime::task::thread::ThreadHandle::lookup(id)
        && let Ok(Some(task)) = UserTaskRef::try_from_scheduler(handle)
    {
        task.interrupt();
    }
}

/// A group decision precedes every stop release and task wake. The per-thread
/// SIGKILL bits were published by the signal owner before reaching this point.
pub(super) fn wake_exiting_signal_group(process: &ProcessData) -> bool {
    if process.signal.group_exit_status().is_none() {
        return false;
    }
    process.clear_ptrace_stop();
    process.clear_job_stop_for_kill();
    for tid in process.proc.threads() {
        if let Ok(task) = get_task_by_number(tid)
            && Arc::ptr_eq(&task.as_thread().proc_data.identity(), &process.identity())
        {
            task.interrupt();
        }
    }
    true
}

/// Sends a signal to one already-resolved stable thread generation.
pub(crate) fn send_signal_to_task(
    task: &UserTaskRef,
    expected_process: Option<Arc<PidIdentity>>,
    sig: Option<SignalInfo>,
) -> StarryResult<bool> {
    let thread = task.as_thread();
    if expected_process
        .is_some_and(|expected| !Arc::ptr_eq(&expected, &thread.proc_data.identity()))
    {
        return Err(StarryError::NoSuchProcess);
    }

    if let Some(sig) = sig {
        let signo = sig.signo();
        info!("Send signal {signo:?} to thread {}", thread.tid());
        let Some(deliverable) = queue_thread_signal_status(thread, sig) else {
            return Ok(false);
        };
        continue_process_for_signal(&thread.proc_data, signo);
        // Only wake the target thread when the signal is deliverable
        // (not blocked/not ignored).  Sending a blocked signal via
        // tkill/tgkill must NOT interrupt the target per POSIX; the signal
        // is queued as pending and stays invisible until unblocked.
        // Always wake signalfd waiters — even blocked signals should be
        // visible via signalfd in an epoll event loop.
        thread.wake_signalfd();
        wake_queued_thread_signal(thread, signo, deliverable);
    }

    Ok(true)
}

/// Sends a signal to a process.
pub fn send_signal_to_process(pid: TgidNumber, sig: Option<SignalInfo>) -> StarryResult<()> {
    let proc_data = match get_process_data_by_number(pid) {
        Ok(proc_data) => proc_data,
        Err(_) => {
            // A zombie process has exited but not yet been reaped by waitpid().
            // Its ProcessData is gone, but the PID still exists: kill(pid, 0)
            // must return 0, and signals are silently dropped (no live threads).
            if ROOT_PID_NS
                .lookup(pid.pid_number())
                .is_some_and(|identity| identity.is_zombie())
            {
                return Ok(());
            }
            return Err(StarryError::NoSuchProcess);
        }
    };

    send_signal_to_process_data(&proc_data, sig)
}

/// Sends a signal to one already-resolved stable process generation.
pub(crate) fn send_signal_to_process_data(
    proc_data: &Arc<ProcessData>,
    sig: Option<SignalInfo>,
) -> StarryResult<()> {
    if let Some(sig) = &sig {
        continue_process_for_signal(proc_data, sig.signo());
    }

    if let Some(sig) = sig {
        let signo = sig.signo();
        info!("Send signal {signo:?} to process {}", proc_data.proc.pid());
        let ptrace_stop_tid = (signo == Signo::SIGKILL)
            .then(|| proc_data.selected_ptrace_stop_tid())
            .flatten();
        if signo == Signo::SIGKILL {
            let _wake_tid = publish_before_fatal_stop_release(
                || publish_process_signal(proc_data, sig, ptrace_stop_tid),
                ptrace_stop_tid.map(|_| || proc_data.clear_ptrace_stop()),
                || proc_data.clear_job_stop_for_kill(),
            );
        } else {
            let _wake_tid = publish_process_signal(proc_data, sig, ptrace_stop_tid);
        }
        // Wake signalfd waiters on every thread: even blocked process-level
        // signals must be visible from signalfd in an epoll event loop.
        for tid in proc_data.proc.threads() {
            if let Ok(task) = get_task_by_number(tid) {
                task.as_thread().wake_signalfd();
            }
        }
    }

    Ok(())
}

fn continue_process_for_signal(proc_data: &ProcessData, signo: Signo) {
    // Both process- and thread-directed SIGCONT resume the whole process at
    // send time, even if the target blocks or ignores user delivery. A stopped
    // thread cannot dequeue its own continue signal.
    //
    // Advance the continue generation even if no thread has parked yet: an
    // already dequeued stop must observe this publication before parking.
    if signo == Signo::SIGCONT && proc_data.set_job_continued() {
        notify_parent_job_change(proc_data, CLD_CONTINUED as i32, signo as i32);
    }
}

fn publish_process_signal(
    proc_data: &ProcessData,
    sig: SignalInfo,
    ptrace_stop_tid: Option<TidNumber>,
) -> Option<TidNumber> {
    let wake_tid = {
        let _update = proc_data.thread_group_update();
        let defer_fatal =
            proc_data.has_any_ptraced_thread() || proc_data.is_job_stopped();
        proc_data
            .signal
            .send_signal(sig, defer_fatal)
            .and_then(|tid| TidNumber::try_from(tid).ok())
    };
    if wake_exiting_signal_group(proc_data) {
        return wake_tid;
    }
    if let Some(tid) = wake_tid
        && let Ok(task) = get_task_by_number(tid)
    {
        // The pending signal is visible before the direct scheduler wake.
        task.interrupt();
    }
    if let Some(tid) = ptrace_stop_tid
        && Some(tid) != wake_tid
        && let Ok(task) = get_task_by_number(tid)
    {
        // A fatal signal must abort the exact traced thread even when the
        // process signal manager selected an unblocked sibling.
        task.interrupt();
    }
    wake_tid
}

/// Sends a signal to a process group.
pub fn send_signal_to_process_group(pgid: PgidNumber, sig: Option<SignalInfo>) -> StarryResult<()> {
    let pg = get_process_group_by_number(pgid)?;

    send_signal_to_process_group_ref(&pg, sig)
}

/// Sends a signal to one already-resolved process-group generation.
pub(crate) fn send_signal_to_process_group_ref(
    pg: &Arc<ProcessGroup>,
    sig: Option<SignalInfo>,
) -> StarryResult<()> {
    if let Some(sig) = sig {
        info!(
            "Send signal {:?} to process group {}",
            sig.signo(),
            pg.pgid()
        );
        for proc in pg.processes() {
            // A zombie's ProcessData may already be freed; skip it so live
            // siblings still receive the signal.
            if let Err(e) = send_signal_to_process(proc.pid_number(), Some(sig)) {
                debug!(
                    "send_signal_to_process_group: skipped pid {}: {:?}",
                    proc.pid(),
                    e
                );
            }
        }
    }

    Ok(())
}

/// Selects which disposition a forced signal may use.
pub(crate) enum ForcedSignalDisposition {
    /// Preserve a reachable user handler.
    Current,
    /// Use `SIG_DFL` even if a user handler is reachable.
    Default,
}

/// Publishes a forced signal for the pinned current user task.
///
/// Only this already-owned thread's pending queue is changed. The signal owner
/// serializes shared dispositions with its mask and pending record; the normal
/// return-to-user path owns any later group exit. No recipient selection or
/// group-exit publication requires the clone/exit gate here.
pub(crate) fn force_current_signal(
    current: &UserTaskRef,
    sig: SignalInfo,
    disposition: ForcedSignalDisposition,
) {
    let thread = current.as_thread();
    let signo = sig.signo();
    let is_traced = thread.proc_data.is_thread_ptraced(&thread.pid_identity());
    match disposition {
        ForcedSignalDisposition::Current => thread.signal().force_signal(sig, is_traced),
        ForcedSignalDisposition::Default => thread
            .signal()
            .force_signal_with_default_action(sig, is_traced),
    }
    thread.signal().wake_sigwait(signo);
    if !wake_exiting_signal_group(&thread.proc_data) {
        current.interrupt();
    }
}

/// Deliver a fatal signal raised by a synchronous exception (page
/// fault, illegal instruction, divide-by-zero, etc.) on the current
/// thread. Linux's `force_sig_info` semantics: the signal is bound to
/// the faulting thread and cannot be masked, so the register dump
/// printed during termination always describes the thread that took
/// the exception rather than an arbitrary peer that happened to have
/// the signal unblocked.
///
/// Process-wide fatal signals (signals raised on someone else's
/// behalf) still go through [`send_signal_to_process`] and can land
/// on any unmasked thread.
pub fn raise_signal_fatal(sig: SignalInfo, uctx: &UserContext) -> crate::StarryResult<()> {
    let curr = current_user_task();
    let thread = curr.as_thread();
    let signo = sig.signo();
    info!(
        "Synchronous-exception fatal signal {:?} on tid={}",
        signo,
        thread.proc_data.proc.pid()
    );

    // Force-deliver to the faulting thread. Mirrors Linux's
    //   force_sig_info():
    //     - Reset SIG_IGN to SIG_DFL so the signal cannot be silently
    //       swallowed: a synchronous SIGSEGV/SIGILL/SIGBUS on an
    //       address the user-space program told us to ignore would
    //       otherwise loop on the same fault forever.
    //     - Clear the per-thread mask bit so a thread that blocked
    //       the signal still terminates on a sync fault.
    //     - Then enqueue normally. If the disposition was a user
    //       handler, it still gets to run; the bypass only flips
    //       Ignore.
    {
        use crate::signal::SignalDisposition;
        let actions_arc = thread.proc_data.signal.actions();
        let mut actions = actions_arc.lock();
        let act = &mut actions[signo];
        let force_default = matches!(act.disposition, SignalDisposition::Ignore)
            || (matches!(act.disposition, SignalDisposition::Default)
                && matches!(
                    signo.default_action(),
                    crate::signal::DefaultSignalAction::Ignore
                ));
        if force_default {
            *act = crate::signal::SignalAction::default();
        }
        if matches!(act.disposition, SignalDisposition::Default) {
            // A synchronous fault must not loop forever in global init. The
            // action lock also orders this transition with signal publication.
            thread.proc_data.signal.allow_init_fault_exit();
        }
    }
    let mut mask = thread.signal().blocked();
    if mask.has(signo) {
        mask.remove(signo);
        thread.signal().set_blocked(mask);
    }

    // Tag the dump request with the specific fault signo so a later
    // `check_signals` only consumes it when that signal is the one
    // being delivered. Group-exit SIGKILLs sent to peers via
    // `send_signal_to_process` skip this path and leave the slot at
    // zero, so peers terminate silently. Storing 0 elsewhere is the
    // "no dump" sentinel — signo values start at 1.
    thread.set_fault_dump(signo as u8);

    if !queue_thread_signal(thread, sig) {
        // send_signal returning false means the signal was rejected
        // (already pending). Either way the faulting thread is the
        // right one to terminate, so dump and exit here directly so
        // userspace cannot lose the register state.
        thread.clear_fault_dump();
        dump_user_crash_context(&curr, uctx);
        do_exit(signo as i32, true);
    }

    Ok(())
}
