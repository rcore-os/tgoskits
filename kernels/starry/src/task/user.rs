use ax_cpu::user::{ExceptionKind, ReturnReason, UserContext};
use ax_memory_addr::VirtAddr;
use ax_plat::arch::trap::PageFaultFlags;
use ax_runtime::thread::UserExecutionContext;
use syscalls::Sysno;

#[cfg(target_arch = "loongarch64")]
use super::unaligned::{UnalignedEmulationResult, emulate_user_unaligned};
use super::{
    FutexContext, SignalCheckOutcome, SyscallRestartInfo, SyscallTraceState, Thread, TidNumber,
    check_signals, check_signals_with_outcome, current_user_task,
    handle_initial_ptrace_stop_current, ptrace_stop_current, ptrace_syscall_stop_current,
    raise_signal_fatal,
};
use crate::{
    mm::{FaultResult, VmMutPtr, VmPtr},
    signal::{FPE_INTDIV, SEGV_ACCERR, SEGV_MAPERR, SignalInfo, Signo},
    syscall::{handle_syscall, syscall_allows_signal_restart},
    user_abi::SyscallRestart,
};

fn handle_user_page_fault(
    thread: &Thread,
    address: VirtAddr,
    flags: PageFaultFlags,
    context: &UserContext,
) {
    // Count every user-mode fault for /proc/vmstat pgfault (mm/vmstat.c
    // semantics: all faults, before resolution). Kernel-mode faults on user
    // addresses are counted separately in the mm page-fault handler.
    crate::mm::PAGE_FAULT_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    // Resolve through the pinned MM's fault transaction. File faults past EOF
    // are SIGBUS/BUS_ADRERR on Linux; collapsing them into SIGSEGV makes mmap'd
    // databases and runtimes mis-handle truncation.  A transient eviction
    // conflict is left retryable and does not publish a signal.
    let signal = {
        let Ok(aspace) = thread.proc_data.pin_aspace() else {
            return;
        };
        match aspace.handle_page_fault_result(address, flags) {
            FaultResult::Handled | FaultResult::Retry => None,
            // Preserve user-mode refault and the signal check below while
            // keeping allocation failure distinct from transaction contention
            // for the kernel's faultable-copy error path.
            FaultResult::NoMemory => None,
            FaultResult::PermissionDenied => Some((Signo::SIGSEGV, SEGV_ACCERR)),
            FaultResult::Unmapped => Some((Signo::SIGSEGV, SEGV_MAPERR)),
            FaultResult::Sigbus(code) => Some((Signo::SIGBUS, code as i32)),
        }
    };
    if let Some((signo, si_code)) = signal {
        warn!(
            "{:?}: synchronous {signo:?} memory fault at {:#x} {:?}",
            thread.proc_data.proc, address, flags
        );
        raise_signal_fatal(
            SignalInfo::new_fault(signo, si_code, address.as_usize()),
            context,
        )
        .expect("Failed to send synchronous memory-fault signal");
    }
}

/// Creates the entry closure for one scheduler-owned user thread.
pub fn new_user_task(
    uctx: UserContext,
    set_child_tid: usize,
    child_tid: TidNumber,
) -> impl FnOnce() + Send + 'static {
    move || {
        let curr = current_user_task();
        let mut uctx = UserExecutionContext::bind(uctx)
            .expect("user register image must bind to its current runtime context");
        let thr = curr.as_thread();
        thr.publish_user_trap(&uctx, false);
        let mut futex_context = FutexContext::new(&curr);

        if let Some(tid) = (set_child_tid as *mut u32).nullable() {
            tid.vm_write(&curr, child_tid.get()).ok();
        }

        info!("Enter user space: ip={:#x}, sp={:#x}", uctx.ip(), uctx.sp());

        if let Some(resume_signo) = handle_initial_ptrace_stop_current(thr, &mut uctx) {
            // `block_on_user` consumes the interruption that aborted the stop.
            // Re-scan pending signals before the first user instruction so an
            // un-interceptable SIGKILL or a tracer-injected resume signal is
            // delivered before userspace runs.
            while check_signals(&curr, &mut uctx, None, None) {}
            if let Some(signo) = resume_signo {
                // Clear any unconsumed bypass (e.g. if `signo` was ignored) so
                // a later signal with the same number is never bypassed.
                let _ = thr
                    .proc_data
                    .take_ptrace_resume_signal_bypass_for(thr.tid(), signo);
            }
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let mut hw_singlestep_armed = false;
        while !thr.pending_exit() {
            if let Some(tid) = thr
                .proc_data
                .singlestep_if_active(|| (thr.tid(), thr.pid_identity()))
            {
                #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
                {
                    // An IRQ can return here after the stepped branch reached
                    // the planted breakpoint PC but before the breakpoint trap
                    // was delivered. Report that as the completed single-step
                    // instead of restoring the breakpoint and running past it.
                    if crate::syscall::ptrace_complete_singlestep_breakpoint_if_at_ip(
                        &thr.proc_data,
                        &thr.pid_identity(),
                        &mut uctx,
                    ) && ptrace_stop_current(thr, Signo::SIGTRAP, &mut uctx).is_some()
                    {
                        continue;
                    }

                    match crate::syscall::ptrace_prepare_return_to_user(
                        &thr.proc_data,
                        &thr.pid_identity(),
                        tid,
                        &mut uctx,
                        true,
                    ) {
                        crate::syscall::PtraceReturnPrep::XolArmed => {}
                        crate::syscall::PtraceReturnPrep::EmulatedStepStop => {
                            thr.publish_user_trap(&uctx, false);
                            let _ = ptrace_stop_current(thr, Signo::SIGTRAP, &mut uctx);
                            continue;
                        }
                        crate::syscall::PtraceReturnPrep::NoForeignBreakpoint => {
                            crate::syscall::ptrace_setup_singlestep(&thr.proc_data, tid, &mut uctx);
                        }
                    }
                }
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                {
                    crate::syscall::ptrace_setup_singlestep(&thr.proc_data, tid, &mut uctx);
                    hw_singlestep_armed = true;
                }
            } else {
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                if hw_singlestep_armed {
                    let _ = uctx.clear_single_step_after_debug();
                    hw_singlestep_armed = false;
                }
                #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
                if thr.proc_data.has_any_ptrace_ss_saved_insn() {
                    let tid = thr.tid();
                    crate::syscall::ptrace_cancel_singlestep_breakpoint(&thr.proc_data, tid);
                    let _ = crate::syscall::ptrace_prepare_return_to_user(
                        &thr.proc_data,
                        &thr.pid_identity(),
                        tid,
                        &mut uctx,
                        false,
                    );
                }
            }

            let reason = uctx
                .enter()
                .expect("return-to-user validation must match the current task and address space");

            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            let mut xol_syscall_step_stop = false;
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            if thr.proc_data.has_any_ptrace_xol_step() {
                let exc_kind = match &reason {
                    ReturnReason::Exception(info) => info.kind(),
                    _ => ExceptionKind::Other,
                };
                match crate::syscall::ptrace_handle_xol_return(
                    &thr.proc_data,
                    &thr.pid_identity(),
                    thr.tid(),
                    &mut uctx,
                    exc_kind,
                    matches!(reason, ReturnReason::Syscall),
                ) {
                    crate::syscall::PtraceXolReturnAction::Normal => {}
                    crate::syscall::PtraceXolReturnAction::Continue => continue,
                    crate::syscall::PtraceXolReturnAction::SingleStepStop => {
                        thr.publish_user_trap(&uctx, false);
                        let _ = ptrace_stop_current(thr, Signo::SIGTRAP, &mut uctx);
                        continue;
                    }
                    crate::syscall::PtraceXolReturnAction::SyscallWithStepStop => {
                        xol_syscall_step_stop = true;
                    }
                }
            }

            let saved_a0 = uctx.arg0();
            let saved_sysno = uctx.sysno();
            let mut executed_a0 = saved_a0;
            let mut executed_sysno = saved_sysno;
            let mut executed_continuation_ip = uctx.ip();
            let is_syscall = matches!(reason, ReturnReason::Syscall);
            let mut trap_published = false;
            if is_syscall {
                thr.publish_syscall_trap(&uctx, saved_sysno, saved_a0, executed_continuation_ip);
                trap_published = true;
            } else if !matches!(reason, ReturnReason::Interrupt) {
                thr.publish_user_trap(&uctx, false);
                trap_published = true;
            }
            let mut syscall_restart = SyscallRestart::Allowed;

            match reason {
                ReturnReason::Syscall => {
                    let ptrace_trace = thr
                        .proc_data
                        .ptrace
                        .syscall_trace_if_active(|| (thr.tid(), thr.pid_identity()));
                    if matches!(ptrace_trace, Some((_, SyscallTraceState::Entry))) {
                        if let Some(resume_signo) = ptrace_syscall_stop_current(
                            thr,
                            Signo::SIGTRAP,
                            &mut uctx,
                            super::PtraceSyscallPhase::Entry,
                            saved_sysno,
                            saved_a0,
                        ) {
                            enqueue_ptrace_syscall_resume_signal(thr, resume_signo);
                        }
                        // The tracer may replace the syscall number, arguments, or
                        // return PC while the entry stop is active. Capture the
                        // actually-dispatched syscall metadata once before dispatch
                        // so exit-stop metadata, restart eligibility, and
                        // `SyscallRestartInfo` all observe the same registers.
                        executed_sysno = uctx.sysno();
                        executed_a0 = uctx.arg0();
                        executed_continuation_ip = uctx.ip();
                    }

                    let address_space_replaced = executed_sysno == Sysno::execve as usize
                        || executed_sysno == Sysno::execveat as usize;
                    if let Some(exit_code) = ptrace_exit_event_code(executed_sysno, executed_a0)
                        && thr.proc_data.has_any_ptraced_thread()
                        && crate::syscall::ptrace_notify_exit(&thr.pid_identity(), exit_code)
                    {
                        let _ = ptrace_stop_current(thr, Signo::SIGTRAP, &mut uctx);
                    }

                    syscall_restart = handle_syscall(&curr, &mut uctx, &futex_context);
                    if executed_sysno == Sysno::rt_sigreturn as usize {
                        trap_published = false;
                    }
                    if address_space_replaced {
                        uctx.refresh_address_space()
                            .expect("execve must leave a valid current address space");
                        futex_context = FutexContext::new(&curr);
                        if thr.proc_data.has_any_ptraced_thread()
                            && let Some(former_tid) = thr.proc_data.take_ptrace_exec_stop_pending()
                        {
                            let _is_event = crate::syscall::ptrace_notify_exec(
                                &thr.pid_identity(),
                                former_tid,
                            );
                            if let Some(_resume_sig) =
                                ptrace_stop_current(thr, Signo::SIGTRAP, &mut uctx)
                            {
                                continue;
                            }
                        }
                    }
                    if thr.proc_data.has_ptrace_pending_event()
                        && stop_for_pending_syscall_ptrace_event(thr, &mut uctx)
                    {
                        continue;
                    }
                    if matches!(
                        thr.proc_data
                            .ptrace
                            .syscall_trace_if_active(|| (thr.tid(), thr.pid_identity())),
                        Some((_, SyscallTraceState::Exit))
                    ) {
                        let resume_signo = ptrace_syscall_stop_current(
                            thr,
                            Signo::SIGTRAP,
                            &mut uctx,
                            super::PtraceSyscallPhase::Exit,
                            executed_sysno,
                            executed_a0,
                        );
                        enqueue_ptrace_syscall_resume_signal(thr, resume_signo.flatten());
                    }
                }
                ReturnReason::PageFault(addr, flags) => {
                    crate::perf::sw::on_page_fault(thr, true);
                    let access = PageFaultFlags::from_bits_truncate(flags.bits());
                    handle_user_page_fault(thr, addr, access, &uctx);
                }
                ReturnReason::Interrupt => {}
                ReturnReason::Exception(exc_info) => {
                    handle_user_exception(&curr, &mut uctx, exc_info);
                }
                r => {
                    warn!("Unexpected return reason: {r:?}");
                    raise_signal_fatal(SignalInfo::new_kernel(Signo::SIGSEGV), &uctx)
                        .expect("Failed to send SIGSEGV");
                }
            }

            let mut syscall_restarted = false;
            let mut signal_handler_installed = false;
            if thr.has_user_return_work() {
                if !trap_published {
                    thr.publish_user_trap(&uctx, false);
                }
                let eintr_code = -(crate::Errno::EINTR.into_raw() as isize);
                let restart = if is_syscall
                    && (uctx.retval() as isize) == eintr_code
                    && syscall_restart.is_allowed()
                    && syscall_allows_signal_restart(executed_sysno)
                {
                    Some(SyscallRestartInfo {
                        saved_a0: executed_a0,
                        saved_sysno: executed_sysno,
                        continuation_ip: executed_continuation_ip,
                        without_handler: syscall_restart.can_restart_without_handler(),
                    })
                } else {
                    None
                };
                // The first user handler decides whether to restart a wait.
                // Kernel-only processing preserves that internal restart
                // class; other syscall classes retain their existing policy.
                let mut pending_restart = restart.as_ref();
                let mut ptrace_stopped_without_signal = false;
                let mut deferred_mask_restore = thr.take_deferred_signal_mask_restore();
                loop {
                    // Match Linux's recalc_sigpending()/TIF_SIGPENDING
                    // handshake: only acknowledge wake publications that were
                    // visible before this safe-point scan. A signal published
                    // after the snapshot remains sticky and forces another
                    // pass, so returning to userspace cannot erase the sole
                    // wake reason for a subsequent interruptible syscall.
                    let interrupt_snapshot = thr.interrupt_snapshot();
                    // Deliver asynchronous PTRACE_EVENT_STOP (from
                    // PTRACE_INTERRUPT) on the user-return path, after any
                    // current syscall/fault/exception has completed so an
                    // in-flight trap is never dropped or skipped. Preserve
                    // `pending_restart` so a syscall interrupted only by a
                    // ptrace event stop restarts transparently on resume when
                    // no signal is delivered (matching Linux).
                    if can_stop_for_pending_ptrace_event(thr)
                        && stop_for_pending_ptrace_event(thr, &mut uctx)
                    {
                        ptrace_stopped_without_signal = true;
                        continue;
                    }
                    loop {
                        let outcome = check_signals_with_outcome(
                            &curr,
                            &mut uctx,
                            deferred_mask_restore,
                            pending_restart,
                        );
                        match outcome {
                            SignalCheckOutcome::None => {
                                if let Some(old_blocked) = deferred_mask_restore.take() {
                                    // The interrupt was not backed by a signal
                                    // that remains deliverable. Restore the
                                    // syscall-entry mask instead of leaking the
                                    // temporary mask.
                                    thr.signal().set_blocked(old_blocked);
                                }
                                // Linux retains ERESTARTSYS when get_signal()
                                // finds no user handler, including after a
                                // stop/continue cycle or a consumed wakeup.
                                if let Some(info) = pending_restart
                                    && (info.without_handler || ptrace_stopped_without_signal)
                                {
                                    info.restore_context(&mut uctx);
                                    pending_restart = None;
                                    syscall_restarted = true;
                                }
                                break;
                            }
                            SignalCheckOutcome::HandlerInstalled => {
                                // The signal frame now owns restoration of the
                                // syscall-entry mask through rt_sigreturn.
                                deferred_mask_restore = None;
                                pending_restart = None;
                                signal_handler_installed = true;
                            }
                            SignalCheckOutcome::HandledInKernel => {
                                // Keep the temporary mask until a handler owns
                                // restoration or no deliverable signals remain.
                                // Only the wait-family internal restart class
                                // changes its kernel-only signal policy here.
                                if pending_restart.is_some_and(|info| !info.without_handler) {
                                    pending_restart = None;
                                }
                            }
                        }
                    }
                    thr.acknowledge_interrupt(interrupt_snapshot);
                    if thr.pending_exit()
                        || (!thr.interrupted()
                            && !(can_stop_for_pending_ptrace_event(thr)
                                && has_deliverable_ptrace_pending_event(thr)))
                    {
                        break;
                    }
                }
            }

            // On Linux (`arch_syscall_exit_tracehook` / `user_fastforward_single_step`),
            // completing a syscall instruction under `PTRACE_SINGLESTEP` stops
            // with `SIGTRAP` before executing the following user instruction.
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            let maybe_syscall_step = is_syscall && hw_singlestep_armed;
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            let maybe_syscall_step = is_syscall && xol_syscall_step_stop;
            if maybe_syscall_step
                && !thr.pending_exit()
                && !syscall_restarted
                && !signal_handler_installed
                && thr
                    .proc_data
                    .singlestep_if_active(|| (thr.tid(), thr.pid_identity()))
                    .is_some()
            {
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                {
                    let _ = uctx.clear_single_step_after_debug();
                    hw_singlestep_armed = false;
                }
                thr.proc_data
                    .clear_ptrace_singlestep_for(&thr.pid_identity());
                thr.publish_user_trap(&uctx, false);
                let _ = ptrace_stop_current(thr, Signo::SIGTRAP, &mut uctx);
            }
        }
    }
}

#[cold]
fn handle_user_exception(
    current: &super::UserTaskRef,
    uctx: &mut UserContext,
    exc_info: ax_cpu::user::ExceptionInfo,
) {
    let thr = current.as_thread();
    let kind = exc_info.kind();
    // A uprobe plants an `int3` in user text (delivered as a
    // #BP / Breakpoint exception) and completes its
    // out-of-line single-step via a #DB / Debug exception.
    // Route both to this process' uprobe manager before any
    // ptrace / signal handling: if a uprobe owns the
    // faulting address it fixes up `uctx` (sets the
    // out-of-line PC + single-step, or restores PC after the
    // step) and we resume directly. If not, fall through.
    match kind {
        ExceptionKind::Breakpoint
            if crate::uprobe::break_uprobe_handler(current, uctx).is_some() =>
        {
            return;
        }
        // x86_64 completes the out-of-line single-step via a
        // #DB; other arches handle stepping inside the
        // breakpoint path, so the debug hook is x86_64-only.
        #[cfg(target_arch = "x86_64")]
        ExceptionKind::Debug if crate::uprobe::debug_uprobe_handler(current, uctx).is_some() => {
            return;
        }
        _ => {}
    }
    if matches!(kind, ExceptionKind::Breakpoint) {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        {
            let completed_own = thr.proc_data.is_thread_ptraced(&thr.pid_identity())
                && crate::syscall::ptrace_complete_singlestep_breakpoint_if_at_ip(
                    &thr.proc_data,
                    &thr.pid_identity(),
                    uctx,
                );
            if completed_own {
                if let Some(_resume_sig) = ptrace_stop_current(thr, Signo::SIGTRAP, uctx) {
                    return;
                }
            } else if crate::syscall::ptrace_is_foreign_singlestep_breakpoint_at_ip(
                &thr.proc_data,
                thr.tid(),
                uctx,
            ) {
                // Another thread owns a temporary single-step breakpoint here;
                // return to the loop so `ptrace_prepare_return_to_user` steps
                // this thread over the displaced instruction out-of-line
                // without delivering a spurious SIGTRAP.
                return;
            }
        }
        if thr.proc_data.is_thread_ptraced(&thr.pid_identity())
            && ptrace_stop_current(thr, Signo::SIGTRAP, uctx).is_some()
        {
            return;
        }
    }
    // On x86_64 (`RFLAGS.TF` -> `#DB`) and AArch64 (`PSTATE.SS` + `MDSCR_EL1.SS`
    // -> `SoftwareStepLowerEL`), per-thread hardware single-step arrives here.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if matches!(kind, ExceptionKind::Debug)
        && thr.proc_data.is_thread_ptraced(&thr.pid_identity())
    {
        let _ = uctx.clear_single_step_after_debug();
        thr.proc_data.clear_ptrace_singlestep_for(&thr.pid_identity());
        if let Some(_resume_sig) = ptrace_stop_current(thr, Signo::SIGTRAP, uctx) {
            return;
        }
    }
    if matches!(kind, ExceptionKind::Misaligned) {
        #[cfg(target_arch = "loongarch64")]
        match emulate_user_unaligned(thr, uctx, exc_info.badv) {
            Ok(UnalignedEmulationResult::Complete) => return,
            Ok(UnalignedEmulationResult::PageFault { address, flags }) => {
                handle_user_page_fault(thr, address, flags, uctx);
                // A resolved fault leaves ERA unchanged; exiting this
                // exception block returns to the outer user loop and retries
                // the same instruction. A fatal fault is delivered below.
                return;
            }
            Err(err) => {
                let exe_path = thr.proc_data.exe_path().clone();
                warn!(
                    "loongarch64 unaligned emulation failed: task={}, pid={}, exe='{}', ip={:#x}, \
                     fault_addr={:#x}, err={}, info={:?}",
                    current.id_name(),
                    thr.proc_data.proc.pid(),
                    exe_path,
                    uctx.ip(),
                    exc_info.fault_addr().unwrap_or(0),
                    err,
                    exc_info,
                );
            }
        }
    }
    let syndrome = exc_info.syndrome();
    warn!(
        "user exception: ip={:#x}, fault_addr={:#x}, kind={:?}, esr={:#x}, ec={:#x}, iss={:#x}, \
         info={:?}",
        uctx.ip(),
        exc_info.fault_addr().unwrap_or(0),
        kind,
        syndrome.raw,
        syndrome.class,
        syndrome.iss,
        exc_info
    );
    let sig_info = match kind {
        ExceptionKind::Misaligned => SignalInfo::new_kernel(Signo::SIGBUS),
        ExceptionKind::Breakpoint => SignalInfo::new_kernel(Signo::SIGTRAP),
        ExceptionKind::IllegalInstruction => {
            // AArch64 EL0 reads of ID_AA64*_EL1 (CPU feature
            // detection, e.g. the Go runtime) trap as EC=0 /
            // IllegalInstruction. Emulate them like Linux
            // instead of killing the program with SIGILL.
            #[cfg(target_arch = "aarch64")]
            if super::user_cpu_features::emulate_mrs_id_reg(current, uctx) {
                return;
            }
            SignalInfo::new_kernel(Signo::SIGILL)
        }
        // x86 `#DE`: integer divide-by-zero or the
        // `INT_MIN / -1` overflow. POSIX/Linux deliver SIGFPE
        // with si_code FPE_INTDIV and si_addr = faulting PC.
        // The HotSpot JVM's x86 interpreter/JIT emit a bare
        // `idiv` and rely on exactly this signal to raise a
        // Java ArithmeticException; routing it through the old
        // `_ => SIGTRAP` fall-through made the JVM abort mid
        // javac compilation. (Other arches do not trap on
        // integer divide-by-zero, so they never reach here.)
        ExceptionKind::ArithmeticError => {
            SignalInfo::new_fault(Signo::SIGFPE, FPE_INTDIV, uctx.ip())
        }
        _ => SignalInfo::new_kernel(Signo::SIGTRAP),
    };
    raise_signal_fatal(sig_info, uctx).expect("Failed to send fatal exception signal");
}

#[inline]
fn ptrace_exit_event_code(sysno: usize, arg0: usize) -> Option<i32> {
    if sysno == Sysno::exit as usize || sysno == Sysno::exit_group as usize {
        Some((arg0 as i32) << 8)
    } else {
        None
    }
}

#[inline]
fn can_stop_for_pending_ptrace_event(thr: &super::Thread) -> bool {
    !thr.pending_exit()
        && !thr.has_exit_request()
        && !thr.signal().is_exiting()
        && thr.proc_data.signal.group_exit_status().is_none()
        && !thr.signal().pending().has(Signo::SIGKILL)
}

#[inline]
fn has_deliverable_ptrace_pending_event(thr: &super::Thread) -> bool {
    if !thr.proc_data.has_ptrace_pending_event() {
        return false;
    }
    thr.proc_data.is_thread_ptraced(&thr.pid_identity())
        && thr.proc_data.has_ptrace_pending_event_for(thr.tid())
}

#[inline]
fn stop_for_pending_ptrace_event(thr: &super::Thread, uctx: &mut UserContext) -> bool {
    has_deliverable_ptrace_pending_event(thr)
        && ptrace_stop_current(thr, Signo::SIGTRAP, uctx).is_some()
}

#[inline]
fn stop_for_pending_syscall_ptrace_event(thr: &super::Thread, uctx: &mut UserContext) -> bool {
    if !thr.proc_data.has_ptrace_pending_event() {
        return false;
    }
    let tid = thr.tid();
    thr.proc_data.has_ptrace_pending_syscall_event_for(tid)
        && ptrace_stop_current(thr, Signo::SIGTRAP, uctx).is_some()
}

fn enqueue_ptrace_syscall_resume_signal(thr: &super::Thread, resume_signo: Option<Signo>) {
    let Some(signo) = resume_signo else {
        return;
    };

    // A PTRACE_SYSCALL resume signal is delivered after the matching syscall
    // exit stop. Do not arm the ptrace bypass: the tracer must observe its
    // subsequent signal-delivery stop.
    super::queue_thread_signal(thr, SignalInfo::new_kernel(signo));
}
