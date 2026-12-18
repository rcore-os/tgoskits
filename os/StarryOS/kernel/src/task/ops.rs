use alloc::{sync::Arc, vec::Vec};
use core::ffi::c_long;

use ax_runtime::hal::time::TimeValue;
use axpoll::IoEvents;
use bytemuck::AnyBitPattern;
use linux_raw_sys::general::ROBUST_LIST_LIMIT;
use starry_signal::{SignalInfo, Signo};

use super::{
    AlarmTarget, AlarmToken, PendingTimerActions, ProcessData, Thread, UserTaskRef, ZombieSnapshot,
    current_user_task, processes, publish_zombie, resolve_futex_for_process_teardown,
    send_signal_to_process, send_signal_to_process_data, yield_now,
};
use crate::{
    StarryError, StarryResult,
    mm::{VmMutPtr, VmPtr},
    task::{
        PgidNumber, PidIdentity, PidNamespaceLifecycle, PidNamespaceRef, PidView, Process,
        ProcessCpuTime, ProcessGroup, ROOT_PID_NS, Tgid, ThreadExit, Tid, TidNumber,
    },
};

const FUTEX_OWNER_DIED: u32 = 0x40000000;
const FUTEX_TID_MASK: u32 = 0x3fffffff;
const FUTEX_WAITERS: u32 = 0x80000000;

/// Decode the Linux wait-status encoding into (si_code, si_status).
///
/// - Normal exit (`_exit`/`exit_group`): `(CLD_EXITED, exit_value)`
/// - Killed by signal: `(CLD_KILLED, signum)` or `(CLD_DUMPED, signum)`
pub fn decode_wait_status(raw: i32) -> (i32, i32) {
    use linux_raw_sys::general::{CLD_DUMPED, CLD_EXITED, CLD_KILLED};
    if raw & 0x7f == 0 {
        (CLD_EXITED as i32, (raw >> 8) & 0xff)
    } else {
        let signum = raw & 0x7f;
        if (raw & 0x80) != 0 {
            (CLD_DUMPED as i32, signum)
        } else {
            (CLD_KILLED as i32, signum)
        }
    }
}

/// Lists all tasks.
pub fn tasks() -> Vec<UserTaskRef> {
    ROOT_PID_NS
        .published_members()
        .into_iter()
        .filter(|identity| identity.has_role::<Tid>())
        .filter_map(|identity| identity.live_task())
        .collect()
}

/// Finds the task with the given typed root-namespace TID.
pub(crate) fn get_task_by_number(tid: TidNumber) -> StarryResult<UserTaskRef> {
    PidView::new(ROOT_PID_NS.clone())
        .resolve_thread(tid)?
        .live_task()
        .ok_or(StarryError::NoSuchProcess)
}

/// Finds a task using a typed TID in the calling thread's active PID namespace.
pub(crate) fn get_user_task_by_number(tid: TidNumber) -> StarryResult<UserTaskRef> {
    super::current_pid_view()
        .resolve_thread(tid)?
        .live_task()
        .ok_or(StarryError::NoSuchProcess)
}

/// Detach every live tracee that still points at `tracer_pid`.
///
/// A ptrace relationship must not outlive the tracer. Otherwise a tracee can
/// remain stuck in ptrace-stop with a dead tracer PID, or resume later with
/// stale ptrace state still armed. Either outcome is unsafe during task-exit
/// cleanup paths. Clearing the stop state wakes any tracee blocked in
/// `ptrace_stop_current()` so it can continue without consulting the dead
/// tracer again.
pub fn detach_live_tracees_of(tracer: &Arc<PidIdentity>) {
    if !tracer.may_have_ptrace_tracees() {
        return;
    }
    for tracee in processes() {
        if !tracee
            .ptrace_tracer_identity()
            .is_some_and(|registered| Arc::ptr_eq(&registered, tracer))
        {
            continue;
        }
        tracee.clear_ptrace_stop();
        tracee.clear_ptrace_traceme();
        tracee.clear_ptrace_attached();
        tracee.clear_ptrace_tracer();
        tracee.set_ptrace_options(0);
    }
}

/// Finds the process group with the given typed root-namespace PGID.
pub(crate) fn get_process_group_by_number(pgid: PgidNumber) -> StarryResult<Arc<ProcessGroup>> {
    PidView::new(ROOT_PID_NS.clone()).resolve_group(pgid)
}

/// Returns the accumulated `(utime, stime)` for a task without side effects.
pub fn task_cpu_time(task: &UserTaskRef) -> (TimeValue, TimeValue) {
    task.as_thread().cpu_time_output()
}

fn apply_process_timer_actions(proc_data: &ProcessData, pending: PendingTimerActions) {
    let pid = proc_data.proc.pid_number();
    for signo in pending.signals() {
        let _ = send_signal_to_process(pid, Some(SignalInfo::new_kernel(signo)));
    }
    pending.apply_alarms(AlarmTarget::Process(Arc::downgrade(&proc_data.identity())));
}

#[cfg(all(test, axtest))]
mod axtests {
    use alloc::{string::ToString, sync::Arc};
    use core::sync::atomic::{AtomicBool, Ordering};

    use ax_runtime::{
        task::{
            diagnostics::{
                begin_pi_schedule_test_probe, end_pi_schedule_test_probe,
                observe_root_domain_push_locks_for_test, pi_schedule_test_probe_snapshot,
            },
            sync::WaitQueue,
            thread::current::current_thread_id,
        },
        thread::builder,
    };

    use crate::sync::Mutex;

    fn wait_for(mut condition: impl FnMut() -> bool, message: &str) {
        for _ in 0..1_000_000 {
            if condition() {
                return;
            }
            ax_std::thread::yield_now();
        }
        panic!("{message}");
    }

    #[axtest::axtest]
    fn kernel_thread_retains_active_mm_membarrier_state() {
        assert!(
            ax_runtime::thread::kernel_thread_retains_active_mm_membarrier_state_for_test(),
            "a kernel thread borrows the CPU's active mm and must retain its rq membarrier state",
        );
    }

    #[axtest::axtest]
    fn root_domain_push_lock_excludes_the_local_timer_irq() {
        // Waking an RT/DL thread starts a root-domain push from task context
        // after the rq transaction has restored local IRQs, and a local timer
        // IRQ that wakes an RT thread takes the same ticket lock. If the task
        // could hold it with IRQs enabled, that IRQ would spin on a ticket its
        // interrupted context owns.
        let irqs_enabled = ax_runtime::hal::cpu::interrupt::irqs_enabled;
        assert!(
            irqs_enabled(),
            "the test must take the push lock from task context with local IRQs enabled"
        );
        let excluded = observe_root_domain_push_locks_for_test(|| !irqs_enabled())
            .expect("task context must be able to take the root-domain push locks");
        assert!(
            excluded,
            "the root-domain push lock must keep local IRQs disabled while held"
        );
        assert!(
            irqs_enabled(),
            "releasing the push lock must restore local IRQs"
        );
    }

    #[axtest::axtest]
    fn unchanged_pi_schedule_returns_before_the_owner_rq_transaction() {
        let mutex = Arc::new(Mutex::new(()));
        let owner_wait = Arc::new(WaitQueue::new());
        let owner_locked = Arc::new(AtomicBool::new(false));
        let release_owner = Arc::new(AtomicBool::new(false));
        let waiter_done = Arc::new(AtomicBool::new(false));

        let owner = {
            let mutex = Arc::clone(&mutex);
            let owner_wait = Arc::clone(&owner_wait);
            let owner_locked = Arc::clone(&owner_locked);
            let release_owner = Arc::clone(&release_owner);
            builder("pi-no-rq-owner".to_string())
                .stack_size(256 * 1024)
                .spawn(move || {
                    begin_pi_schedule_test_probe(
                        current_thread_id().expect("PI owner must have a thread identity"),
                    );
                    let _guard = mutex.lock();
                    owner_locked.store(true, Ordering::Release);
                    owner_wait.wait_until(|| release_owner.load(Ordering::Acquire));
                })
                .expect("failed to spawn PI owner")
        };
        wait_for(
            || owner_locked.load(Ordering::Acquire),
            "PI owner did not acquire the mutex",
        );

        let waiter = {
            let mutex = Arc::clone(&mutex);
            let waiter_done = Arc::clone(&waiter_done);
            builder("pi-no-rq-waiter".to_string())
                .stack_size(256 * 1024)
                .spawn(move || {
                    drop(mutex.lock());
                    waiter_done.store(true, Ordering::Release);
                })
                .expect("failed to spawn PI waiter")
        };

        wait_for(
            || {
                let snapshot = pi_schedule_test_probe_snapshot();
                snapshot.recompute_attempts > 0
                    && snapshot.no_rq_fast_returns + snapshot.owner_rq_transactions
                        >= snapshot.recompute_attempts
            },
            "equal-policy PI contention did not reach owner recompute",
        );
        let registered = pi_schedule_test_probe_snapshot();
        assert_eq!(
            registered.owner_rq_transactions, 0,
            "unchanged PI state must return before the owner-rq transaction"
        );
        assert_eq!(
            registered.no_rq_fast_returns, registered.recompute_attempts,
            "every equal-policy PI recompute must resolve from task-owned state"
        );

        release_owner.store(true, Ordering::Release);
        owner_wait.notify_all();
        owner.join().expect("PI owner must exit cleanly");
        waiter.join().expect("PI waiter must exit cleanly");
        assert!(
            waiter_done.load(Ordering::Acquire),
            "PI waiter must acquire the mutex after owner release"
        );

        let completed = pi_schedule_test_probe_snapshot();
        end_pi_schedule_test_probe();
        assert!(
            completed.recompute_attempts >= 2,
            "PI registration and release must both recompute the owner schedule"
        );
        assert_eq!(
            completed.no_rq_fast_returns, completed.recompute_attempts,
            "unchanged registration and deboost must both avoid the owner rq"
        );
        assert_eq!(
            completed.owner_rq_transactions, 0,
            "unchanged registration and deboost must not enter the owner rq"
        );
        assert_eq!(
            completed.waiter_registrations, 1,
            "the probe must observe the PI waiter registration"
        );
        assert_eq!(
            completed.parking_waiter_registrations, completed.waiter_registrations,
            "Linux publishes the rtmutex wait state before linking the waiter"
        );
    }
}

fn poll_interval_timers(proc_data: &ProcessData, token: Option<&AlarmToken>) {
    if !proc_data.has_active_interval_timers() {
        return;
    }
    let snapshot = proc_data.cpu_time_snapshot();
    if let Some(pending) = proc_data.poll_interval_timers(snapshot, token) {
        apply_process_timer_actions(proc_data, pending);
    }
}

pub(crate) fn poll_process_cpu_timers_from_scheduler_tick(proc_data: &ProcessData) {
    if !proc_data.has_active_cpu_interval_timers() {
        return;
    }
    let snapshot = proc_data.scheduler_tick_cpu_time_snapshot();
    if let Some(pending) = proc_data.poll_cpu_interval_timers(snapshot) {
        apply_process_timer_actions(proc_data, pending);
    }
}

pub(crate) fn poll_process_timer_for_alarm(identity: &Arc<PidIdentity>, token: &AlarmToken) {
    if let Some(proc_data) = identity.live_data() {
        poll_interval_timers(&proc_data, Some(token));
        proc_data.posix_timers().poll_expired_for(
            AlarmTarget::Process(Arc::downgrade(identity)),
            token,
            |sig| {
                let _ = send_signal_to_process(proc_data.proc.pid_number(), Some(sig));
            },
        );
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern)]
pub struct RobustList {
    pub next: *mut RobustList,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern)]
pub struct RobustListHead {
    pub list: RobustList,
    pub futex_offset: c_long,
    pub list_op_pending: *mut RobustList,
}

fn robust_futex_address(entry: *mut RobustList, offset: i64) -> StarryResult<usize> {
    let address = (entry as u64)
        .checked_add_signed(offset)
        .ok_or(StarryError::InvalidInput)?;
    let address = usize::try_from(address).map_err(|_| StarryError::InvalidInput)?;
    if address % size_of::<u32>() != 0 {
        return Err(StarryError::InvalidInput);
    }
    Ok(address)
}

fn wake_robust_futex(proc_data: &ProcessData, address: usize) {
    resolve_futex_for_process_teardown(proc_data, address).wake(1, u32::MAX);
}

fn handle_futex_death(
    current: &UserTaskRef,
    thr: &Thread,
    entry: *mut RobustList,
    offset: i64,
    pending: bool,
) -> StarryResult<()> {
    let address = robust_futex_address(entry, offset)?;
    let futex_word = address as *mut u32;
    // Linux compares the robust-futex owner field against task_pid_vnr(curr),
    // i.e. the user-visible TID written by userspace through gettid().
    // After non-leader execve, that value is the thread's active-namespace TID,
    // not its root-namespace TID or scheduler task id.
    let owner_tid = thr.user_tid().get() & FUTEX_TID_MASK;
    loop {
        match update_robust_owner_nofault(futex_word, owner_tid, pending) {
            Ok(wake) => {
                if wake {
                    wake_robust_futex(&thr.proc_data, address);
                }
                return Ok(());
            }
            Err(RobustOwnerError::ReadFault) => {
                crate::mm::fault_in_user_u32_read(current, futex_word)?;
            }
            Err(RobustOwnerError::WriteFault) => {
                crate::mm::fault_in_user_u32_write(current, futex_word)?;
            }
            Err(RobustOwnerError::Retry) => yield_now(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum RobustOwnerError {
    #[error("robust owner read requires fault resolution")]
    ReadFault,
    #[error("robust owner update requires write fault resolution")]
    WriteFault,
    #[error("robust owner update exhausted bounded atomic retries")]
    Retry,
}

/// Completes the nonfaulting part of Linux handle_futex_death. The caller
/// resolves read/write faults and reschedules after LL/SC exhaustion.
fn update_robust_owner_nofault(
    word: *mut u32,
    owner_tid: u32,
    pending: bool,
) -> Result<bool, RobustOwnerError> {
    loop {
        let value =
            crate::mm::read_user_u32_nofault(word).map_err(|_| RobustOwnerError::ReadFault)?;
        let owner = value & FUTEX_TID_MASK;
        if pending && owner == 0 {
            return Ok(true);
        }
        if owner != owner_tid {
            return Ok(false);
        }
        #[cfg(axtest)]
        robust_waiter_publication_probe(word);
        let observed = crate::mm::compare_exchange_user_u32_nofault(
            word,
            value,
            (value & FUTEX_WAITERS) | FUTEX_OWNER_DIED,
        )
        .map_err(|error| match error {
            ax_cpu::user::UserAtomicError::Fault => RobustOwnerError::WriteFault,
            ax_cpu::user::UserAtomicError::Retry => RobustOwnerError::Retry,
        })?;
        if observed == value {
            return Ok(value & FUTEX_WAITERS != 0);
        }
        // Like Linux's retry label, reread and revalidate ownership. In
        // particular, never overwrite a WAITERS publication or a new owner.
    }
}

// Inject exactly one user-side WAITERS publication after the kernel read.
// The test uses a real mapped word and the runtime's MM/scheduler protocol.
#[cfg(axtest)]
static ROBUST_WAITER_PUBLICATION: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[cfg(axtest)]
fn robust_waiter_publication_probe(word: *mut u32) {
    use core::sync::atomic::Ordering;
    if ROBUST_WAITER_PUBLICATION
        .compare_exchange(word.addr(), 0, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        crate::mm::atomic_update_user_u32_nofault(
            word,
            ax_cpu::user::UserAtomicU32Op::Or,
            FUTEX_WAITERS,
        )
        .expect("the probe word must already be writable");
    }
}

/// Releases registered robust locks before exit or exec discards the old MM.
/// User-memory errors do not prevent the lifecycle change.
pub(crate) fn release_robust_futexes(current: &UserTaskRef) {
    let thread = current.as_thread();
    let head = thread.robust_list_head() as *const RobustListHead;
    if head.is_null() {
        return;
    }
    if let Err(error) = exit_robust_list(current, thread, head) {
        warn!("robust futex cleanup failed: {error}");
    }
    thread.set_robust_list_head(0);
}

fn exit_robust_list(
    current: &UserTaskRef,
    thr: &Thread,
    head: *const RobustListHead,
) -> crate::StarryResult<()> {
    // Linux v7.1 kernel/futex/core.c: exit_robust_list and futex_cleanup.

    let mut limit = ROBUST_LIST_LIMIT;

    let end_ptr = head.cast::<RobustList>() as *mut RobustList;
    let head = head.vm_read(current)?;
    let mut entry = head.list.next;
    let offset = head.futex_offset;
    // Bit 0 marks PI futexes in Linux's robust-list ABI.  Starry handles only
    // regular futexes here, but the pointer still needs to be untagged.
    let pending = (head.list_op_pending as usize & !1) as *mut RobustList;

    while !core::ptr::eq(entry, end_ptr) {
        if entry.is_null() {
            break;
        }
        let Ok(node) = entry.vm_read(current) else {
            debug!("robust list: failed to read entry {entry:?}");
            break;
        };
        let next_entry = node.next;
        if entry != pending {
            handle_futex_death(current, thr, entry, offset.into(), false).unwrap_or_else(|err| {
                debug!("robust list: failed to clean entry {entry:?}: {err:?}");
            });
        }
        entry = next_entry;

        limit -= 1;
        if limit == 0 {
            debug!("robust list: entry limit reached");
            break;
        }
        yield_now();
    }

    // Process the pending entry that was skipped in the loop
    if !pending.is_null() && !core::ptr::eq(pending, end_ptr) {
        handle_futex_death(current, thr, pending, offset.into(), true).unwrap_or_else(|err| {
            debug!("robust list: failed to clean pending entry {pending:?}: {err:?}");
        });
    }

    Ok(())
}

// The `sched:sched_process_exit` tracepoint is defined here, next to its sole
// emission site in `do_exit`, so the event schema and the fast-path call stay
// together. Registration into the global `.tracepoint` section is by link
// section, so the definition's module location is immaterial to discovery.
ax_tracepoint::define_event_trace!(
    sched_process_exit,
    TP_kops(crate::tracepoint::KernelTraceAux),
    TP_system(sched),
    TP_PROTO(tid: u64, exit_code: i32),
    TP_STRUCT__entry {
        tid: u64,
        exit_code: i32,
    },
    TP_fast_assign {
        tid: tid,
        exit_code: exit_code,
    },
    TP_ident(__entry),
    TP_printk({ alloc::format!("tid={} exit_code={}", __entry.tid, __entry.exit_code,) })
);

fn emit_sched_process_exit(tid: TidNumber, exit_code: i32) {
    trace_sched_process_exit(tid.get() as u64, exit_code);
}

fn close_process_relations_for_exit(
    process: &Arc<Process>,
    pid_namespace: &PidNamespaceRef,
) -> Vec<Arc<Process>> {
    loop {
        if pid_namespace.lifecycle() == PidNamespaceLifecycle::ShuttingDown {
            return process
                .begin_namespace_shutdown_relations()
                .into_retained_children();
        }

        let orphan_reaper = super::orphan_reaper_for(process);
        if let Some(relations) = process.try_begin_exit_relations(&orphan_reaper) {
            return relations.into_reparented_children();
        }
    }
}

pub fn do_exit(exit_code: i32, group_exit: bool) {
    let curr = current_user_task();
    let thr = curr.as_thread();
    // Linux do_group_exit commits the group decision before do_exit claims
    // PF_EXITING. All subsequent teardown observes the first group's status.
    let exit_code = if group_exit {
        let status = {
            let _update = thr.proc_data.thread_group_update();
            thr.signal().begin_group_exit(exit_code)
        };
        super::signal::wake_exiting_signal_group(&thr.proc_data);
        status
    } else {
        exit_code
    };
    if !thr.begin_exit() {
        return;
    }

    info!("{} exit with code: {}", curr.id_name(), exit_code);
    emit_sched_process_exit(thr.tid(), exit_code);

    // Free any per-task perf HW counters attached to this thread before the fd
    // table is torn down, so the PMU slots are released even if a perf fd
    // outlives the task (its own `Drop::free_hw` is idempotent). Runs for every
    // exiting thread, not just the last in the group.
    #[cfg(target_arch = "aarch64")]
    crate::perf::task::on_task_exit(thr);
    crate::perf::sw::on_task_exit(thr);

    // Robust futex ownership must be released before clone-child-tid wakes a
    // pthread joiner; otherwise userspace can observe thread exit before the
    // OWNER_DIED handoff has been written.
    release_robust_futexes(&curr);
    #[cfg(target_arch = "riscv32")]
    info!("E1 exit: robust futexes released");

    let clear_child_tid = thr.clear_child_tid() as *mut u32;
    if clear_child_tid.vm_write(&curr, 0).is_ok() {
        resolve_futex_for_process_teardown(&thr.proc_data, clear_child_tid as usize)
            .wake(1, u32::MAX);
        yield_now();
    }

    let process = &thr.proc_data.proc;

    // A thread may own a private fd table after unshare(CLONE_FILES) or
    // close_range(CLOSE_RANGE_UNSHARE). Release it when that thread exits;
    // shared tables remain alive until their final sharer exits.
    crate::file::close_all_fds();
    #[cfg(target_arch = "riscv32")]
    info!("E2 exit: fds closed");

    // Linux exit_fs() precedes zombie publication. A retained runtime task
    // must not keep cwd/root references alive after waitpid can observe exit.
    let retired_fs =
        thr.with_current_scope_mut(|scope| ax_fs_ng::vfs::FS_CONTEXT.scope_mut(scope).take());
    // Final mount/device teardown may sleep; leave the pinned scope mutation first.
    drop(retired_fs);

    // Match Linux exit_mm(): every thread leaves its user mm in task context
    // before it retires from the thread group. Consequently ThreadExit::Last
    // proves that all scheduler address-space slots are detached before the
    // process slot is released and the zombie becomes waitable.
    ax_runtime::thread::detach_current_address_space()
        .unwrap_or_else(|error| panic!("failed to detach exiting task address space: {error}"));
    #[cfg(target_arch = "riscv32")]
    info!("E3 exit: address space detached");

    // Use the user-visible TID (`thr.tid()`), not the scheduler ID. After
    // a non-leader `execve`'s de_thread the two differ, and the thread
    // group is keyed by the user-visible TID.
    let is_process_leader = thr.tid().pid_number() == process.pid().pid_number();
    thr.commit_cpu_time_now();
    let (utime, stime) = task_cpu_time(&curr);
    let task_identity = thr.pid_identity();
    // The lease keeps this identity's exit path pending until the tail of
    // `do_exit`, covering zombie publication, parent notification, and
    // relation close the way Linux holds `pid_allocated` until `free_pid()`.
    let exit_path = if is_process_leader {
        // Publish the complete leader snapshot before dropping the thread-group
        // lock below. A peer may become the final exiting thread immediately
        // after the leader is removed from the group.
        let (tid_lease, exit_path) = thr.retire_pid_retaining_tid();
        thr.proc_data.retire_leader(thr.nice(), tid_lease);
        exit_path
    } else {
        thr.retire_pid()
    };
    let task_generation = ax_cgroup::ProcessId::new(task_identity.id().get())
        .expect("PID identity generation must be non-zero");
    let (thread_exit, cgroup_exit) = thr.proc_data.finish_thread_exit(task_generation, || {
        process.exit_thread(
            thr.tid_number(),
            exit_code,
            ProcessCpuTime::new(utime, stime),
        )
    });
    super::cgroup_exit_invariant::enforce(cgroup_exit);
    #[cfg(target_arch = "riscv32")]
    info!("E4 exit: finish_thread_exit done");
    if let ThreadExit::Last(exit_owner) = thread_exit {
        debug_assert!(Arc::ptr_eq(exit_owner.process(), process));
        if process.pid().get() == 1 {
            panic!(
                "Attempted to kill init! exitcode={:#010x}",
                exit_owner.exit_code()
            );
        }
        thr.proc_data.release_cgroup_namespace();
        #[cfg(target_arch = "riscv32")]
        info!("E4a exit: cgroup ns released");
        thr.proc_data
            .cancel_interval_timer_alarm()
            .apply_cancellation();
        #[cfg(target_arch = "riscv32")]
        info!("E4b exit: interval timer cancelled");
        thr.proc_data.posix_timers().clear();

        // AIO contexts pin the process address space and may have worker tasks
        // waiting on outstanding requests. Tear them down before releasing the
        // process address-space slot.
        crate::syscall::cleanup_aio_contexts_for_process(thr.proc_data.identity().id());
        #[cfg(target_arch = "riscv32")]
        info!("E4c exit: aio contexts cleaned");

        // Drop ptrace relationships owned by this process before publishing the
        // final zombie state. Tracees blocked in ptrace-stop must not retain a
        // dead tracer PID or stale stop context once the tracer is gone.
        detach_live_tracees_of(&process.identity());
        #[cfg(target_arch = "riscv32")]
        info!("E4d exit: tracees detached");

        // Release all POSIX (fcntl) locks held by this pid. Linux releases
        // them implicitly via fl_release_private when the last fd referring
        // to the inode is closed; we track POSIX locks by pid rather than
        // by fd, so the cleanup happens here at process-exit time. Without
        // this, a child fork → F_SETLK → exit would permanently pin the
        // record in FCNTL_LOCKS and block all later acquirers.
        let process_identity_id = process.identity().id();
        crate::syscall::release_pid_locks(process_identity_id);
        crate::syscall::release_pid_flock_locks(process_identity_id);
        #[cfg(target_arch = "riscv32")]
        info!("E4e exit: pid locks released");

        // PID namespace init owns the only namespace-shutdown transaction.
        // Global init's last-thread exit was rejected above. Close child publication before SIGKILL is
        // delivered so no fork can escape the victim snapshot. Normal exits
        // atomically reparent through the process topology transaction instead.
        let pid_ns = thr.active_pid_namespace();
        let identity = thr.proc_data.identity();
        let shutdown_executor = thr.pid_identity();
        let namespace_shutdown = if pid_ns.init_identity() == Some(identity.id()) {
            Some(
                pid_ns
                    .begin_shutdown(identity.id(), shutdown_executor.id())
                    .expect("PID namespace init failed to enter shutdown"),
            )
        } else {
            None
        };
        let children_snapshot = if namespace_shutdown.is_some() {
            process
                .begin_namespace_shutdown_relations()
                .into_retained_children()
        } else {
            close_process_relations_for_exit(process, &pid_ns)
        };
        #[cfg(target_arch = "riscv32")]
        info!("E4f exit: relations closed");

        if let Some(shutdown) = namespace_shutdown.as_ref() {
            let sig = SignalInfo::new_kernel(Signo::SIGKILL);
            for victim in pid_ns.published_members() {
                if victim.id() != identity.id()
                    && victim.has_role::<Tgid>()
                    && let Ok(victim_process) = victim.public_process()
                {
                    let _ = send_signal_to_process(victim_process.pid_number(), Some(sig));
                    // The fatal signal is published before interrupting every
                    // runtime thread, matching Linux's signal/wakeup ordering.
                    for tid in victim_process.threads() {
                        if let Ok(task) = get_task_by_number(tid) {
                            task.interrupt();
                        }
                    }
                }
            }
            shutdown.wait_for_descendants_exit();
        }

        // Freeze all Linux-visible exit data in the generation-specific PID
        // identity. This is the sole Live -> Zombie state transition.
        let zombie_cred = thr.cred();
        let ptrace_tracer = thr.proc_data.ptrace_tracer_identity();
        let is_clone_child = thr.proc_data.is_clone_child();
        let wait_parent_tid = thr.proc_data.wait_parent_tid();
        let (zombie_nice, leader_tid_lease) = thr.proc_data.take_retired_leader_for_zombie();

        // A parent that observes this child as a zombie must not see IPC
        // resources that still belong to the exiting process. In particular,
        // a vfork parent resumes only after this cleanup.
        if let Ok(aspace) = thr.proc_data.pin_aspace() {
            crate::ipc::shm::clear_proc_shm(
                process_identity_id,
                process.identity().snapshot(),
                &aspace,
            );
        } else {
            warn!("shared-memory exit cleanup skipped for an unavailable MM");
        }
        #[cfg(target_arch = "riscv32")]
        info!("E4g exit: shm cleared");

        // Release the process owner before publishing the zombie.  The typed
        // MM lifecycle defers reclaim until all kernel pins and activations
        // have quiesced, so this path cannot clear a root still in use.
        thr.proc_data.retire_mm_owner();
        #[cfg(target_arch = "riscv32")]
        info!("E4h exit: mm owner retired");

        publish_zombie(
            &thr.proc_data,
            ZombieSnapshot {
                cred: zombie_cred,
                nice: zombie_nice,
                ptrace_tracer: ptrace_tracer.as_ref().map(|identity| identity.snapshot()),
                is_clone_child,
                wait_parent_tid,
                cpu_time: exit_owner.cpu_time(),
                tid_lease: leader_tid_lease,
                tgid_lease: thr.proc_data.take_tgid_lease(),
            },
        )
        .expect("last process thread must own one live PID identity");
        #[cfg(target_arch = "riscv32")]
        info!("E4i exit: zombie publish path done");
        #[cfg(target_arch = "riscv32")]
        info!("E5 exit: zombie published");
        if let Some(parent) = process.parent()
            && let Some(parent_data) = parent.identity().live_data()
        {
            if let Some(signo) = thr.proc_data.exit_signal() {
                use starry_signal::Signo;

                let child_uid = thr.cred().uid;
                let (code, status) = decode_wait_status(exit_owner.exit_code());

                let sig = if signo == Signo::SIGCHLD {
                    let child_pid = process
                        .identity()
                        .visible_number(&parent.identity().active_namespace())
                        .unwrap_or_else(|| {
                            panic!(
                                "child process must be visible to its parent: child id={:?} \
                                 snapshot={:?}, parent id={:?} snapshot={:?} parent active \
                                 ns={:?} lifecycle={:?}",
                                process.identity().id(),
                                process.identity().snapshot(),
                                parent.identity().id(),
                                parent.identity().snapshot(),
                                parent.identity().active_namespace().id(),
                                parent.identity().active_namespace().lifecycle(),
                            )
                        })
                        .get();
                    SignalInfo::new_sigchld(child_pid, child_uid, code, status)
                } else {
                    SignalInfo::new_kernel(signo)
                };
                let _ = send_signal_to_process_data(&parent_data, Some(sig));
            }
            // Child exit state is published before waking waiters.
            unsafe { parent_data.child_exit_event().wake(axpoll::IoEvents::IN) };
            #[cfg(target_arch = "riscv32")]
            info!("E6 exit: parent notified");
        }
        if let Some(tracer) = ptrace_tracer
            && process
                .parent()
                .is_none_or(|parent| !Arc::ptr_eq(&parent.identity(), &tracer))
            && let Some(data) = tracer.live_data()
        {
            // Child exit state is published before waking waiters.
            unsafe { data.child_exit_event().wake(axpoll::IoEvents::IN) };
        }
        // Send pdeathsig to child processes
        for child in children_snapshot {
            let child_tid = TidNumber::from(child.pid_number().pid_number());
            if let Ok(child_task) = get_task_by_number(child_tid) {
                let child_thr = child_task.as_thread();
                let sig = child_thr.pdeathsig();
                if sig > 0
                    && let Some(signo) = Signo::from_repr(sig as u8)
                {
                    let _ = send_signal_to_process(
                        child.pid_number(),
                        Some(SignalInfo::new_kernel(signo)),
                    );
                }
            }
        }

        // Process exit state is published before waking pidfd/wait waiters.
        unsafe {
            thr.proc_data
                .exit_event()
                .wake(IoEvents::IN | IoEvents::RDNORM);
        };
    }

    // Every child thread owns its vfork completion, including CLONE_THREAD.
    #[cfg(target_arch = "riscv32")]
    info!("E7 exit: before vfork/exit publication");
    thr.notify_vfork_done();
    thr.set_exit();
    task_identity.notify_thread_pidfd_exit();
    unsafe { thr.exit_event().wake(axpoll::IoEvents::IN) };
    #[cfg(target_arch = "riscv32")]
    info!("E8 exit: exit event woken");

    // The exit path is complete only after zombie publication, parent
    // notification, and relation close. PID namespace shutdown waits on this
    // completion instead of the early runtime-link detach, mirroring Linux's
    // `pid_allocated` drop in `free_pid()` — never before `do_notify_parent()`.
    exit_path.complete();
    // Exec observes transfer readiness from the exact retained PID identity.
    // Wake after completing that identity-owned exit path.
    unsafe { thr.proc_data.thread_exit_event().wake(axpoll::IoEvents::IN) };
    #[cfg(target_arch = "riscv32")]
    info!("E9 exit: done");
}

/// Request a sibling thread to exit with thread-only semantics.
///
/// Sets the target's `exit_request` flag and interrupts it. On its next
/// return to user space, `check_signals` observes the flag and routes to
/// `do_exit(0, false)` — no `group_exit`, no fatal-signal cascade. Used by
/// `sys_execve` to reap siblings without dragging the calling thread (or
/// the soon-to-be-loaded image) into a process-fatal exit.
///
/// Best-effort: returns `Err` if the target tid is already gone or no
/// longer a user thread; callers should treat that as "already reaped".
pub fn zap_thread(tid: TidNumber) -> StarryResult<()> {
    let task = get_task_by_number(tid)?;
    let thr = task.as_thread();
    thr.set_exit_request();
    // Match Linux's pending-SIGKILL plus signal_wake_up pairing: the
    // interruption bit is the persistent reason that aborts a future wait,
    // while interrupt() also publishes the direct scheduler wake needed for
    // raw WaitQueue sleepers. A bare wake can be consumed before a
    // LocalExecutor commits to park.
    task.interrupt();
    Ok(())
}

#[cfg(all(test, not(axtest)))]
fn decode_wait_status_rules_hold_for_test() -> bool {
    use linux_raw_sys::general::{CLD_DUMPED, CLD_EXITED, CLD_KILLED};

    // Normal exit: raw & 0x7f == 0 → (CLD_EXITED, exit_value).
    let (code, status) = decode_wait_status(0);
    assert!(code == CLD_EXITED as i32 && status == 0);

    let (code, status) = decode_wait_status(0x0100); // exit(1)
    assert!(code == CLD_EXITED as i32 && status == 1);

    let (code, status) = decode_wait_status(0xFF00); // exit(255)
    assert!(code == CLD_EXITED as i32 && status == 255);

    // Killed by signal (no core dump): (CLD_KILLED, signum).
    let (code, status) = decode_wait_status(9); // SIGKILL
    assert!(code == CLD_KILLED as i32 && status == 9);

    let (code, status) = decode_wait_status(11); // SIGSEGV
    assert!(code == CLD_KILLED as i32 && status == 11);

    // Killed by signal with core dump: (CLD_DUMPED, signum).
    let (code, status) = decode_wait_status(0x89); // SIGKILL | 0x80
    assert!(code == CLD_DUMPED as i32 && status == 9);

    true
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn decode_wait_status_rules_hold() {
        assert!(super::decode_wait_status_rules_hold_for_test());
    }
}

#[cfg(axtest)]
#[axtest::axtest]
fn robust_owner_death_preserves_concurrent_waiters() {
    use core::sync::atomic::Ordering;

    use ax_memory_addr::VirtAddr;
    use ax_runtime::{
        hal::paging::MappingFlags,
        thread::{UserContextOptions, prepare_user_thread},
    };

    use crate::mm::{AddrSpace, MappingOperation, MmHandle, copy_from_kernel};

    let address = VirtAddr::from(0x10000);
    let mut aspace = AddrSpace::new_empty(address, 0x10000).unwrap();
    copy_from_kernel(&mut aspace).unwrap();
    aspace
        .map(
            address,
            4096,
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
            true,
            MappingOperation::new_alloc(address, 4096, "robust-word"),
        )
        .unwrap();
    let readonly = address + 4096;
    aspace
        .map(
            readonly,
            4096,
            MappingFlags::READ | MappingFlags::USER,
            true,
            MappingOperation::new_alloc(readonly, 4096, "robust-readonly"),
        )
        .unwrap();
    let mm = MmHandle::from_arc(Arc::new(crate::sync::Mutex::new(aspace))).unwrap();
    let options = UserContextOptions::new(mm.scheduler_address_space().unwrap());
    // SAFETY: this entry accesses only the mapped test word. The prepared
    // runtime context owns this MM through completion of its execution.
    let task = unsafe {
        prepare_user_thread(
            super::kernel_thread_builder("robust-word".into()),
            || {
                let word = 0x10000 as *mut u32;
                crate::mm::atomic_update_user_u32_nofault(
                    word,
                    ax_cpu::user::UserAtomicU32Op::Set,
                    17,
                )
                .unwrap();
                ROBUST_WAITER_PUBLICATION.store(word.addr(), Ordering::Release);
                let wake = update_robust_owner_nofault(word, 17, false).unwrap();
                assert_eq!(ROBUST_WAITER_PUBLICATION.load(Ordering::Acquire), 0);
                assert_eq!(
                    crate::mm::read_user_u32_nofault(word).unwrap(),
                    FUTEX_OWNER_DIED | FUTEX_WAITERS,
                    "owner death must preserve WAITERS published after the initial read"
                );
                assert!(wake, "the newly published waiter must receive a wake");
                let dead = FUTEX_OWNER_DIED | FUTEX_WAITERS;
                let compare = crate::mm::compare_exchange_user_u32_nofault;
                assert_eq!(compare(word, 17, 9), Ok(dead));
                assert_eq!(crate::mm::read_user_u32_nofault(word).unwrap(), dead);
                assert_eq!(compare(word, dead, u32::MAX), Ok(dead));
                assert_eq!(compare(word, u32::MAX, 0), Ok(u32::MAX));
                // The first address faults at the store-exclusive/cmpxchg;
                // the second faults at the initial user access.
                assert_eq!(
                    compare(0x11000 as *mut u32, 0, 1),
                    Err(ax_cpu::user::UserAtomicError::Fault)
                );
                assert_eq!(
                    compare(0x12000 as *mut u32, 0, 1),
                    Err(ax_cpu::user::UserAtomicError::Fault)
                );
                assert_eq!(
                    crate::mm::read_user_u32_nofault(0x11000 as *const u32).unwrap(),
                    0
                );
            },
            options,
        )
    }
    .unwrap()
    .stage()
    .unwrap()
    .activate();
    assert_eq!(task.join().unwrap(), 0);
}
