//! Thread-owned state and its synchronization boundaries.

use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering, fence},
};

use ax_cpu::user::UserContext;
use ax_percpu::CpuPin;
use ax_std::os::arceos::task::{sync::WaitQueue, thread::ThreadState};
use ax_time::TimeValue;
use axpoll::Source;
use scope_local::{ActiveScope, LocalItem, Scope};

use super::{
    CpuTimeAccounting, Cred, ExitPathLease, PidIdentity, PidNamespaceRef, PidRoleLease,
    ProcessData, ROOT_PID_NS, SeccompDecision, SeccompState, SeccompStateStore, SockFilter, Tid,
    TidNumber, UserTaskRef,
    bounded_stack::BoundedStack,
    futex::ThreadWaitState,
    interruption::{InterruptSnapshot, InterruptState},
    scheduler_identity::SchedulerIdentity,
    thread_scheduling::ThreadSchedulingState,
    user_memory_access::{UserMemoryAccessDepth, UserMemoryAccessGuard},
};
use crate::{
    file::{FD_TABLE, FileTable, FileTableScope, PreparedFileTable},
    signal::{SignalSet, Signo, api::ThreadSignalManager},
    sync::{Mutex, MutexGuard, PreemptIrqSaveGuard, RawSpinLock, RawSpinRwLock},
};

const KRETPROBE_STACK_CAPACITY: usize = 16;
const SYSCALL_WORK_SECCOMP: u32 = 1 << 0;

/// User-visible and scheduler-visible identities retained by one Linux thread.
struct ThreadIdentity {
    scheduler: SchedulerIdentity,
    nice: AtomicI32,
}

impl ThreadIdentity {
    fn new() -> Self {
        Self {
            scheduler: SchedulerIdentity::unbound(),
            nice: AtomicI32::new(0),
        }
    }
}

/// Stable Linux identity ownership retained independently from scheduler IDs.
struct ThreadPidOwnership {
    // Field drop order matters for cancelled, unpublished threads: their
    // reservation may already be gone when scheduler reclamation runs.
    // Release the weak role lease while this final identity pin still lives.
    tid_lease: Option<PidRoleLease<Tid>>,
    identity: Arc<PidIdentity>,
}

/// Scope-local resources and their task-context serialization.
struct ThreadScope {
    scope: UnsafeCell<Scope>,
    access: Mutex<()>,
}

// SAFETY: immutable active-task and remote reads may overlap because every
// scope-local payload is `Sync`. `access` serializes every remote read with
// both mutation paths. `with_current_mut` additionally disables local IRQs
// and preemption, excluding active-scope accesses on the owner CPU.
// `install_staged_file_table` is only reachable through the staged start token:
// its safe wrapper verifies New while retaining activation authority. Such a
// task cannot be active on any CPU while this mutation runs.
unsafe impl Sync for ThreadScope {}

impl ThreadScope {
    fn new(scope: Scope) -> Self {
        Self {
            scope: UnsafeCell::new(scope),
            access: Mutex::new(()),
        }
    }

    fn with_current_mut<R>(&self, operation: impl FnOnce(&mut Scope) -> R) -> R {
        let _access = self.access.lock();
        let _guard = PreemptIrqSaveGuard::new();
        // SAFETY: `access` excludes remote scope readers and the IRQ/preempt
        // guard excludes every local active-scope access. The scheduler's
        // current publication proves that this thread owns the selected scope.
        unsafe {
            ax_percpu::with_cpu_pin(|pin| {
                let scope = &mut *self.scope.get();
                assert!(
                    ActiveScope::is_pinned(scope, pin),
                    "Starry scope mutation does not belong to the current task"
                );
                operation(scope)
            })
            .expect("Starry scope mutation requires an installed CPU area")
        }
    }

    /// Installs a prepared fd-table owner while its scheduler task is staged.
    ///
    /// # Safety
    ///
    /// The caller must retain the unique staged start token and ensure the
    /// scheduler task remains New and cannot be activated until this method
    /// returns. The caller must also install the owner before attaching the
    /// PID task, as required by the clone publication sequence.
    unsafe fn install_staged_file_table(&self, prepared: PreparedFileTable) {
        let _access = self.access.lock();
        // SAFETY: staged tasks are New and cannot access their active scope;
        // `access` excludes every remote scope reader while this slot is
        // checked and written.
        let scope = unsafe { &mut *self.scope.get() };
        let mut fd_table = FD_TABLE.scope_mut(scope);
        assert!(fd_table.is_none(), "staged fd table installed twice");
        *fd_table = Some(FileTableScope::install(prepared));
    }

    fn map_item<T, R>(&self, item: &LocalItem<T>, read: impl FnOnce(&T) -> R) -> R
    where
        T: Send + Sync + 'static,
    {
        let _access = self.access.lock();
        // SAFETY: the PI mutex serializes this immutable view with both
        // mutation paths. An on-CPU task may concurrently read the same `Sync`
        // payload through its active scope.
        read(&item.scope(unsafe { &*self.scope.get() }))
    }

    unsafe fn activate_pinned(&self, pin: &CpuPin<'_>) {
        assert!(
            ActiveScope::is_global_pinned(pin),
            "Starry scope activation requires the global scope"
        );
        // SAFETY: Linux-style scheduler placement is the sole on-CPU claim.
        // The switch baton retains this thread and pin until switch-out; the
        // task-local access mutex separately serializes the only mutation.
        unsafe { ActiveScope::set_pinned(&*self.scope.get(), pin) };
    }

    unsafe fn deactivate_pinned(&self, pin: &CpuPin<'_>) {
        assert!(
            ActiveScope::is_pinned(unsafe { &*self.scope.get() }, pin),
            "Starry scope deactivation does not match the current task"
        );
        // SAFETY: the matching scheduler switch-in published this scope under
        // the same CPU's switch baton.
        unsafe { ActiveScope::set_global_pinned(pin) };
    }
}

/// CPU accounting retained for the lifetime of the thread.
struct ThreadAccounting {
    cpu_time: CpuTimeAccounting,
}

impl ThreadAccounting {
    fn new(
        gate: Arc<ax_runtime::task::runtime::service::SchedulerTickGate>,
    ) -> crate::StarryResult<Self> {
        Ok(Self {
            cpu_time: CpuTimeAccounting::with_realtime_gate(gate)?,
        })
    }
}

struct VforkDone {
    done: bool,
    completion: Arc<WaitQueue>,
}

/// Thread-exit, userspace restart, and interruptible-wait state.
struct ThreadLifecycle {
    clear_child_tid: AtomicUsize,
    robust_list_head: AtomicUsize,
    exit: Arc<AtomicBool>,
    interrupted: InterruptState,
    user_memory_access: UserMemoryAccessDepth,
    no_fault_user_read: UserMemoryAccessDepth,
    exit_event: Arc<Source>,
    vfork_done: RawSpinLock<Option<VforkDone>>,
    exit_request: OneShotFlag,
    deadline_overrun: OneShotFlag,
    rseq_area: AtomicUsize,
    rseq_signature: AtomicU32,
}

/// Lock-free entry and return work published to one Linux thread.
struct ThreadWork {
    syscall: AtomicU32,
}

impl ThreadWork {
    const fn new() -> Self {
        Self {
            syscall: AtomicU32::new(0),
        }
    }
}

impl ThreadLifecycle {
    fn new() -> crate::StarryResult<Self> {
        Ok(Self {
            clear_child_tid: AtomicUsize::new(0),
            robust_list_head: AtomicUsize::new(0),
            exit: super::allocation::try_arc(AtomicBool::new(false))?,
            interrupted: InterruptState::new(),
            user_memory_access: UserMemoryAccessDepth::new(),
            no_fault_user_read: UserMemoryAccessDepth::new(),
            exit_event: super::allocation::try_arc(Source::new())?,
            vfork_done: RawSpinLock::new(None),
            exit_request: OneShotFlag::new(),
            deadline_overrun: OneShotFlag::new(),
            rseq_area: AtomicUsize::new(0),
            rseq_signature: AtomicU32::new(0),
        })
    }
}

/// Thread-local signal queue state.
struct ThreadSignals {
    manager: Arc<ThreadSignalManager>,
    deferred_mask_restore: RawSpinLock<Option<SignalSet>>,
    deferred_mask_restore_pending: AtomicBool,
}

impl ThreadSignals {
    fn new(
        tid: u32,
        process_signal: Arc<crate::signal::api::ProcessSignalManager>,
        signal_mask: SignalSet,
    ) -> crate::StarryResult<Self> {
        Ok(Self {
            manager: ThreadSignalManager::new_with_blocked(tid, process_signal, signal_mask)?,
            deferred_mask_restore: RawSpinLock::new(None),
            deferred_mask_restore_pending: AtomicBool::new(false),
        })
    }
}

/// Credentials and one-way security policy owned by a thread.
struct ThreadSecurity {
    oom_score_adj: AtomicI32,
    pdeathsig: AtomicU32,
    no_new_privs: AtomicBool,
    seccomp: SeccompStateStore,
    cred: Mutex<Arc<Cred>>,
}

impl ThreadSecurity {
    fn new(parent_cred: Option<Arc<Cred>>) -> crate::StarryResult<Self> {
        Ok(Self {
            oom_score_adj: AtomicI32::new(200),
            pdeathsig: AtomicU32::new(0),
            no_new_privs: AtomicBool::new(false),
            seccomp: SeccompStateStore::new()?,
            cred: Mutex::new(match parent_cred {
                Some(cred) => cred,
                None => super::allocation::try_arc(Cred::root())?,
            }),
        })
    }
}

/// Syscall metadata passed when constructing a [`UserTrapSnapshot`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SyscallTrapInfo {
    pub(crate) number: usize,
    pub(crate) arg0: usize,
}

/// User registers retained while a thread handles its last userspace trap.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UserTrapSnapshot {
    pub(crate) syscall: Option<(i32, [usize; 6])>,
    pub(crate) sp: usize,
    pub(crate) pc: usize,
}

impl UserTrapSnapshot {
    pub(crate) fn from_context(
        context: &UserContext,
        syscall: Option<SyscallTrapInfo>,
    ) -> Self {
        let syscall = syscall
            .and_then(|info| {
                i32::try_from(info.number as isize)
                    .ok()
                    .filter(|&nr| nr >= 0)
                    .map(|nr| (nr, info.arg0))
            })
            .map(|(nr, arg0)| {
                (
                    nr,
                    [
                        arg0,
                        context.arg1(),
                        context.arg2(),
                        context.arg3(),
                        context.arg4(),
                        context.arg5(),
                    ],
                )
            });
        Self {
            syscall,
            sp: context.sp(),
            pc: context.ip(),
        }
    }
}

const TRAP_EMPTY: i32 = i32::MIN;
const TRAP_NON_SYSCALL: i32 = -1;

/// Lock-free single-writer seqlock storing a thread's most recent userspace
/// trap registers (`nr, args[0..6], sp, pc`).
///
/// Only the owning thread publishes updates (on trap entry, after ptrace
/// resume, or after `execve`). Foreign observers read without taking a
/// spinlock or issuing atomic RMWs, rejecting any concurrent update via the
/// odd/even sequence counter.
#[repr(C, align(64))]
struct UserTrapSlot {
    seq: AtomicUsize,
    nr: AtomicI32,
    sp: AtomicUsize,
    pc: AtomicUsize,
    args: [AtomicUsize; 6],
}

impl UserTrapSlot {
    const fn new() -> Self {
        Self {
            seq: AtomicUsize::new(0),
            nr: AtomicI32::new(TRAP_EMPTY),
            args: [
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ],
            sp: AtomicUsize::new(0),
            pc: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    fn publish_syscall_context(
        &self,
        context: &UserContext,
        sysno: usize,
        arg0: usize,
        pc: usize,
    ) {
        let prev = self.seq.load(Ordering::Relaxed);
        self.seq.store(prev.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let nr = i32::try_from(sysno as isize)
            .ok()
            .filter(|&nr| nr >= 0)
            .unwrap_or(TRAP_NON_SYSCALL);
        self.nr.store(nr, Ordering::Relaxed);
        if nr >= 0 {
            self.args[0].store(arg0, Ordering::Relaxed);
            self.args[1].store(context.arg1(), Ordering::Relaxed);
            self.args[2].store(context.arg2(), Ordering::Relaxed);
            self.args[3].store(context.arg3(), Ordering::Relaxed);
            self.args[4].store(context.arg4(), Ordering::Relaxed);
            self.args[5].store(context.arg5(), Ordering::Relaxed);
        }
        self.sp.store(context.sp(), Ordering::Relaxed);
        self.pc.store(pc, Ordering::Relaxed);
        self.seq.store(prev.wrapping_add(2), Ordering::Release);
    }

    #[inline(always)]
    fn publish_context(&self, context: &UserContext, in_syscall: bool) {
        let prev = self.seq.load(Ordering::Relaxed);
        self.seq.store(prev.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        if in_syscall {
            let nr = i32::try_from(context.sysno() as isize)
                .ok()
                .filter(|&nr| nr >= 0)
                .unwrap_or(TRAP_NON_SYSCALL);
            self.nr.store(nr, Ordering::Relaxed);
            if nr >= 0 {
                self.args[0].store(context.arg0(), Ordering::Relaxed);
                self.args[1].store(context.arg1(), Ordering::Relaxed);
                self.args[2].store(context.arg2(), Ordering::Relaxed);
                self.args[3].store(context.arg3(), Ordering::Relaxed);
                self.args[4].store(context.arg4(), Ordering::Relaxed);
                self.args[5].store(context.arg5(), Ordering::Relaxed);
            }
        } else {
            self.nr.store(TRAP_NON_SYSCALL, Ordering::Relaxed);
        }
        self.sp.store(context.sp(), Ordering::Relaxed);
        self.pc.store(context.ip(), Ordering::Relaxed);
        self.seq.store(prev.wrapping_add(2), Ordering::Release);
    }

    #[cfg(all(test, not(axtest)))]
    fn publish_snapshot(&self, snapshot: UserTrapSnapshot) {
        let prev = self.seq.load(Ordering::Relaxed);
        self.seq.store(prev.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        match snapshot.syscall {
            Some((nr, args)) => {
                self.nr.store(nr, Ordering::Relaxed);
                for (slot, val) in self.args.iter().zip(args) {
                    slot.store(val, Ordering::Relaxed);
                }
            }
            None => {
                self.nr.store(TRAP_NON_SYSCALL, Ordering::Relaxed);
            }
        }
        self.sp.store(snapshot.sp, Ordering::Relaxed);
        self.pc.store(snapshot.pc, Ordering::Relaxed);
        self.seq.store(prev.wrapping_add(2), Ordering::Release);
    }

    #[inline]
    fn seq(&self) -> usize {
        self.seq.load(Ordering::Acquire)
    }

    fn load_with_seq(&self) -> Option<(UserTrapSnapshot, usize)> {
        const MAX_READ_ATTEMPTS: usize = 4;
        for _ in 0..MAX_READ_ATTEMPTS {
            let s1 = self.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                return None;
            }
            let nr = self.nr.load(Ordering::Relaxed);
            let snapshot = if nr == TRAP_EMPTY {
                None
            } else {
                let syscall = (nr >= 0).then(|| {
                    (
                        nr,
                        [
                            self.args[0].load(Ordering::Relaxed),
                            self.args[1].load(Ordering::Relaxed),
                            self.args[2].load(Ordering::Relaxed),
                            self.args[3].load(Ordering::Relaxed),
                            self.args[4].load(Ordering::Relaxed),
                            self.args[5].load(Ordering::Relaxed),
                        ],
                    )
                });
                Some(UserTrapSnapshot {
                    syscall,
                    sp: self.sp.load(Ordering::Relaxed),
                    pc: self.pc.load(Ordering::Relaxed),
                })
            };
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s1 {
                return snapshot.map(|snap| (snap, s1));
            }
        }
        None
    }

    fn load(&self) -> Option<UserTrapSnapshot> {
        self.load_with_seq().map(|(snapshot, _)| snapshot)
    }
}

/// Probe, crash-dump, and PMU state observed from trap or scheduler context.
struct ThreadTrace {
    user_trap: UserTrapSlot,
    fault_dump_signo: AtomicU8,
    kretprobe_stack:
        RawSpinLock<BoundedStack<kprobe::retprobe::RetprobeInstance, KRETPROBE_STACK_CAPACITY>>,
    #[cfg(target_arch = "aarch64")]
    perf: crate::perf::task_context::ThreadPerfContext,
}

impl ThreadTrace {
    fn new() -> Self {
        Self {
            user_trap: UserTrapSlot::new(),
            fault_dump_signo: AtomicU8::new(0),
            kretprobe_stack: RawSpinLock::new(BoundedStack::new()),
            #[cfg(target_arch = "aarch64")]
            perf: crate::perf::task_context::ThreadPerfContext::new(),
        }
    }
}

fn sample_user_trap_with(
    slot: &UserTrapSlot,
    own_trap: bool,
    mut ptrace_snapshot: impl FnMut() -> super::PtraceStopSnapshot,
    mut thread_state: impl FnMut() -> ThreadState,
    mut park_sequence: impl FnMut() -> u64,
    mut after_slot_read: impl FnMut(),
) -> Option<UserTrapSnapshot> {
    match ptrace_snapshot() {
        super::PtraceStopSnapshot::Active(snapshot) => return Some(snapshot),
        super::PtraceStopSnapshot::Resuming => return None,
        super::PtraceStopSnapshot::Absent => {}
    }
    if own_trap {
        return slot.load();
    }
    if thread_state() != ThreadState::Blocked {
        return None;
    }
    let park_before = park_sequence();
    let (snapshot, trap_seq) = slot.load_with_seq()?;
    after_slot_read();
    // Recheck ptrace stop state, scheduler state, monotonic park-entry
    // sequence, and trap publication sequence so a wakeup -> syscall B ->
    // re-block, a spurious wakeup -> re-block within the same syscall, or a
    // concurrent ptrace stop/resume handoff cannot masquerade as the same
    // stable block (matching Linux `task_current_syscall` /
    // `wait_task_inactive` stability semantics).
    match ptrace_snapshot() {
        super::PtraceStopSnapshot::Absent => {
            if thread_state() == ThreadState::Blocked
                && park_sequence() == park_before
                && slot.seq() == trap_seq
            {
                Some(snapshot)
            } else {
                None
            }
        }
        super::PtraceStopSnapshot::Active(_) | super::PtraceStopSnapshot::Resuming => None,
    }
}

impl UserTaskRef {
    /// Observes this exact thread's current user-register trap snapshot.
    ///
    /// While this TID has an active ptrace stop, the stop record under
    /// `ptrace.stops` is the single source of truth so tracer register writes
    /// (`PTRACE_SETREGS`/`PTRACE_SETREGSET`) are visible immediately without
    /// maintaining a duplicate copy. Once no active stop exists for this TID,
    /// observation falls back to the thread's lock-free [`UserTrapSlot`] only
    /// while it stays in the same stable `Blocked` park (or samples itself).
    pub(crate) fn sample_user_trap(&self, reader: &Self) -> Option<UserTrapSnapshot> {
        let thread = self.as_thread();
        let tid = thread.tid();
        sample_user_trap_with(
            &thread.trace.user_trap,
            self.id() == reader.id(),
            || thread.proc_data.ptrace_stop_trap_snapshot_for(tid),
            || self.state(),
            || self.park_sequence(),
            || {},
        )
    }
}

/// A coalescing publication consumed exactly once by its owner thread.
struct OneShotFlag {
    pending: AtomicBool,
    #[cfg(axtest)]
    consume_rmws: AtomicUsize,
}

impl OneShotFlag {
    const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            #[cfg(axtest)]
            consume_rmws: AtomicUsize::new(0),
        }
    }

    fn publish(&self) {
        self.pending.store(true, Ordering::Release);
    }

    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    fn consume(&self) -> bool {
        if !self.is_pending() {
            return false;
        }
        #[cfg(axtest)]
        self.consume_rmws.fetch_add(1, Ordering::Relaxed);
        self.pending.swap(false, Ordering::AcqRel)
    }

    #[cfg(axtest)]
    fn consume_rmw_count(&self) -> usize {
        self.consume_rmws.load(Ordering::Relaxed)
    }
}

/// The Starry state attached to one generation-bearing scheduler thread.
pub struct Thread {
    identity: ThreadIdentity,
    pub(super) io_priority: super::io_priority::ThreadIoState,
    pid: RawSpinLock<ThreadPidOwnership>,

    /// The process data shared by all threads in the process.
    pub proc_data: Arc<ProcessData>,

    scope: ThreadScope,
    accounting: ThreadAccounting,
    lifecycle: ThreadLifecycle,
    work: ThreadWork,
    wait: ThreadWaitState,
    signals: ThreadSignals,
    security: ThreadSecurity,
    scheduling: Mutex<ThreadSchedulingState>,
    trace: ThreadTrace,
    /// Per-task software perf bindings. Inherited tasks own slice-local state.
    pub(crate) perf_sw_counters: Arc<crate::perf::sw::SwTaskContext>,
    /// Last CPU observed by the software perf scheduler hook.
    pub(crate) perf_sw_last_cpu: AtomicU32,
}

impl Thread {
    #[inline(always)]
    pub(crate) fn publish_user_trap(&self, context: &UserContext, in_syscall: bool) {
        self.trace.user_trap.publish_context(context, in_syscall);
    }

    #[inline(always)]
    pub(crate) fn publish_syscall_trap(
        &self,
        context: &UserContext,
        sysno: usize,
        arg0: usize,
        pc: usize,
    ) {
        self.trace
            .user_trap
            .publish_syscall_context(context, sysno, arg0, pc);
    }

    /// Prepares this unpublished child's MM-release completion.
    pub(crate) fn prepare_vfork_done(&self) -> crate::StarryResult<()> {
        let queue = super::allocation::try_arc(WaitQueue::new())?;
        let mut completion = self.lifecycle.vfork_done.lock_irqsave();
        assert!(completion.is_none(), "vfork completion installed twice");
        *completion = Some(VforkDone {
            done: false,
            completion: queue,
        });
        Ok(())
    }

    /// Waits for MM release, or detaches a killed parent as TASK_KILLABLE does.
    /// Returns whether the child completed the wait (and permits VFORK_DONE).
    pub(crate) fn wait_vfork_done(&self, parent: &UserTaskRef) -> bool {
        let completion = {
            let guard = self.lifecycle.vfork_done.lock_irqsave();
            match guard.as_ref() {
                Some(vfork) => vfork.completion.clone(),
                None => return true,
            }
        };
        let curr_thr = parent.as_thread();
        loop {
            // A task interrupt publishes its reason before the direct wake.
            // WaitQueue rechecks this predicate after non-queue wakes too.
            completion.wait_until(|| {
                self.lifecycle
                    .vfork_done
                    .lock_irqsave()
                    .as_ref()
                    .is_none_or(|vfork| vfork.done)
                    || parent.interrupted()
            });
            if self
                .lifecycle
                .vfork_done
                .lock_irqsave()
                .as_ref()
                .is_none_or(|vfork| vfork.done)
            {
                return true;
            }
            if parent.take_interrupt()
                && (curr_thr.has_exit_request() || curr_thr.signal().pending().has(Signo::SIGKILL))
            {
                // Serialize detachment with MM release. A completed child wins.
                let detached = {
                    let mut guard = self.lifecycle.vfork_done.lock_irqsave();
                    if guard.as_ref().is_none_or(|vfork| vfork.done) {
                        return true;
                    }
                    guard.take()
                };
                drop(detached);
                return false;
            }
        }
    }

    /// Publishes vfork completion before waking the parent.
    pub(crate) fn notify_vfork_done(&self) {
        let completion = {
            let mut guard = self.lifecycle.vfork_done.lock_irqsave();
            match guard.as_mut() {
                Some(vfork) => {
                    vfork.done = true;
                    vfork.completion.clone()
                }
                None => return,
            }
        };
        completion.notify_all();
    }
    /// Creates a new thread state object before the scheduler identity is bound.
    pub fn new(
        identity: Arc<PidIdentity>,
        tid_lease: PidRoleLease<Tid>,
        proc_data: Arc<ProcessData>,
        parent_cred: Option<Arc<Cred>>,
        signal_mask: SignalSet,
        scope: Scope,
    ) -> crate::StarryResult<Self> {
        let tid = identity
            .visible_number(&ROOT_PID_NS)
            .expect("new thread identity has no root PID binding")
            .get();
        let process_signal = proc_data.signal.clone();
        let process_identity = proc_data.identity();
        let accounting = ThreadAccounting::new(proc_data.realtime_tick_gate())?;
        let thread = Self {
            identity: ThreadIdentity::new(),
            io_priority: super::io_priority::ThreadIoState::new(),
            pid: RawSpinLock::new(ThreadPidOwnership {
                identity: identity.clone(),
                tid_lease: Some(tid_lease),
            }),
            proc_data,
            scope: ThreadScope::new(scope),
            accounting,
            lifecycle: ThreadLifecycle::new()?,
            work: ThreadWork::new(),
            wait: ThreadWaitState::new(),
            security: ThreadSecurity::new(parent_cred)?,
            scheduling: Mutex::new(ThreadSchedulingState::default()),
            trace: ThreadTrace::new(),
            perf_sw_counters: super::allocation::try_arc(Default::default())?,
            perf_sw_last_cpu: AtomicU32::new(crate::perf::sw::CPU_UNSET),
            // Register with the process only after every private allocation succeeds.
            signals: ThreadSignals::new(tid, process_signal, signal_mask)?,
        };
        identity.bind_thread_pidfd(&process_identity, thread.exit_flag());
        Ok(thread)
    }

    /// Copies the caller's effective slack into this unpublished child's default.
    pub(crate) fn with_inherited_timer_slack(mut self, nanoseconds: u64) -> Self {
        self.scheduling = Mutex::new(ThreadSchedulingState::inherited(nanoseconds));
        self
    }

    /// Serializes Linux policy commits, timer-slack writes, and clone snapshots.
    ///
    /// Acquire this sleepable task-context lock before runtime scheduling locks;
    /// runtime callbacks must not acquire it in the reverse direction.
    pub(crate) fn scheduling_state(&self) -> MutexGuard<'_, ThreadSchedulingState> {
        self.scheduling.lock()
    }

    pub(super) const fn wait_state(&self) -> &ThreadWaitState {
        &self.wait
    }

    /// Mutates the current thread's resource scope.
    ///
    /// Contending task-context readers and writers sleep on the outer PI mutex.
    /// The closure itself runs with preemption and local IRQs disabled and must
    /// only install already-prepared scope entries.
    pub(crate) fn with_current_scope_mut<R>(&self, f: impl FnOnce(&mut Scope) -> R) -> R {
        self.scope.with_current_mut(f)
    }

    /// Returns a temporary snapshot of this thread's file descriptor table
    /// without counting as an installed task owner.
    pub(crate) fn fd_table(&self) -> Option<Arc<RawSpinRwLock<FileTable>>> {
        self.scope
            .map_item(&FD_TABLE, |owner| owner.as_ref().map(FileTableScope::table))
    }

    /// Installs a prepared file-table owner while the staged task cannot run.
    ///
    /// # Safety
    ///
    /// The caller must retain the unique staged start token and ensure the
    /// scheduler task is still New and cannot be activated until this call
    /// returns. The clone publication sequence must call this before PID-task
    /// attachment.
    pub(super) unsafe fn install_staged_file_table(&self, prepared: PreparedFileTable) {
        let identity = self.pid_identity();
        assert!(
            identity.runtime_task_is_reserved(),
            "staged file table installation must precede PID task attachment"
        );
        // SAFETY: the caller holds the staged activation token and guarantees
        // that the task remains New. The publisher attaches the task only on
        // return. No PID lock is held while acquiring the scope mutex.
        unsafe { self.scope.install_staged_file_table(prepared) };
    }

    pub(crate) fn fs_context(&self) -> Option<Arc<ax_block::os::sync::Mutex<ax_fs_ng::FsContext>>> {
        self.scope.map_item(&ax_fs_ng::FS_CONTEXT, |owner| {
            owner.as_ref().map(ax_fs_ng::FsContextScope::context)
        })
    }

    /// Returns the root-namespace TID, independent from the scheduler ID.
    pub fn tid(&self) -> TidNumber {
        self.tid_number()
    }

    pub(crate) fn tid_number(&self) -> TidNumber {
        TidNumber::from(
            self.pid
                .lock_irqsave()
                .identity
                .visible_number(&ROOT_PID_NS)
                .expect("live thread lost its root PID binding"),
        )
    }

    /// Returns this thread's stable PID generation.
    pub(crate) fn pid_identity(&self) -> Arc<PidIdentity> {
        self.pid.lock_irqsave().identity.clone()
    }

    /// Returns the active PID namespace derived from the identity itself.
    pub(crate) fn active_pid_namespace(&self) -> PidNamespaceRef {
        self.pid.lock_irqsave().identity.active_namespace()
    }

    /// Returns the TID as observed from this thread's active namespace.
    pub(crate) fn user_tid(&self) -> TidNumber {
        let pid = self.pid.lock_irqsave();
        let active = pid.identity.active_namespace();
        TidNumber::from(
            pid.identity
                .visible_number(&active)
                .expect("thread identity is not visible from its active namespace"),
        )
    }

    /// Publishes the runtime link immediately before scheduler activation.
    pub(crate) fn attach_pid_task(&self, task: &UserTaskRef) {
        self.pid.lock_irqsave().identity.attach_task(task);
    }

    /// Releases the runtime link while transferring the TID role and the
    /// remaining exit-path responsibility to the caller.
    ///
    /// The returned [`ExitPathLease`] owns everything the retired task still
    /// owes its PID namespaces; the caller completes it once zombie
    /// publication, parent notification, and relation close finished.
    pub(crate) fn retire_pid_retaining_tid(
        &self,
        io: super::IoPriorityExit,
    ) -> (PidRoleLease<Tid>, ExitPathLease) {
        let (identity, lease) = {
            let mut pid = self.pid.lock_irqsave();
            (pid.identity.clone(), pid.tid_lease.take())
        };
        let exit_path = identity.mark_task_exited_with_io_priority(Some(io));
        (
            lease.expect("thread TID lease transferred twice"),
            exit_path,
        )
    }

    /// Releases the runtime link and TID role after scheduler-visible exit.
    ///
    /// The returned [`ExitPathLease`] keeps the identity's exit path pending
    /// until the caller completes it at the end of `do_exit`.
    pub(crate) fn retire_pid(&self, io: super::IoPriorityExit) -> ExitPathLease {
        let (tid_lease, exit_path) = self.retire_pid_retaining_tid(io);
        exit_path.retain_tid(tid_lease)
    }

    /// Atomically transfers a fully retired leader identity to this runtime
    /// task at exec.
    ///
    /// The caller's previous identity is fully retired here, not left to a
    /// later `do_exit`: after the swap that exit runs under the leader
    /// identity and will never complete the previous one. The caller waits for
    /// the retired leader's exit-path lease before this transfer, matching
    /// Linux `de_thread`, which observes the old leader's exit state and runs
    /// its `release_task` path before adopting the leader PID.
    pub(crate) fn transfer_pid_identity(
        &self,
        task: &UserTaskRef,
        identity: Arc<PidIdentity>,
        tid_lease: PidRoleLease<Tid>,
    ) {
        let previous = {
            let mut pid = self.pid.lock_irqsave();
            let _irq_guard = PreemptIrqSaveGuard::new();
            task.transfer_irq_pid_identity(&identity)
                .expect("exec leader identity differs from the cached process identity");
            core::mem::replace(
                &mut *pid,
                ThreadPidOwnership {
                    identity: identity.clone(),
                    tid_lease: Some(tid_lease),
                },
            )
        };
        // Dropping the TID role lease first releases the previous role before
        // the exit path completes, so a roleless identity can also detach its
        // namespace number in the same step.
        let previous_identity = {
            drop(previous.tid_lease);
            previous.identity
        };
        previous_identity.mark_task_exited().complete();
        identity.transfer_task(task, &self.proc_data.identity(), self.exit_flag());
    }

    /// Returns this Linux task's retained nice value.
    pub fn nice(&self) -> i32 {
        self.identity.nice.load(Ordering::Acquire)
    }

    /// Updates this Linux task's retained nice value.
    pub fn set_nice(&self, nice: i32) {
        self.identity.nice.store(nice, Ordering::Release);
    }

    /// Returns the generation-bearing scheduler identity, if bound.
    pub fn scheduler_id(&self) -> Option<ax_std::os::arceos::task::thread::ThreadId> {
        self.identity.scheduler.get()
    }

    pub(super) fn scheduler_runtime_ns(&self) -> u64 {
        self.identity
            .scheduler
            .get()
            .and_then(|id| {
                ax_runtime::task::thread::ThreadHandle::lookup(id)
                    .and_then(|thread| thread.runtime())
                    .ok()
            })
            .map(|snapshot| snapshot.charged_runtime_ns())
            .unwrap_or_else(|| self.accounting.cpu_time.published_runtime_ns())
    }

    /// Binds the scheduler identity exactly once.
    pub(crate) fn bind_scheduler_id(
        &self,
        id: ax_std::os::arceos::task::thread::ThreadId,
    ) -> crate::StarryResult<()> {
        self.identity.scheduler.bind(id)
    }

    pub(crate) fn validate_scheduler_id(
        &self,
        id: ax_std::os::arceos::task::thread::ThreadId,
    ) -> crate::StarryResult<()> {
        self.identity.scheduler.validate_bound(id)
    }

    pub(super) fn scheduler_switch_in(
        &self,
        id: ax_std::os::arceos::task::thread::ThreadId,
        cpu_pin: &CpuPin<'_>,
    ) {
        debug_assert!(self.validate_scheduler_id(id).is_ok());
        // SAFETY: the scheduler switch baton pins this CPU and retains the
        // thread-owned ProcessData until the matching switch-out callback.
        unsafe { self.scope.activate_pinned(cpu_pin) };
        #[cfg(target_arch = "aarch64")]
        crate::perf::task::perf_sched_in(self);
        crate::perf::sw::sched_in(self);
    }

    pub(super) fn scheduler_switch_out(&self, cpu_pin: &CpuPin<'_>) {
        #[cfg(target_arch = "aarch64")]
        crate::perf::task::perf_sched_out(self);
        crate::perf::sw::sched_out(self);
        // SAFETY: switch-in established exactly one activation for this task,
        // and the scheduler baton still pins the same CPU during switch-out.
        unsafe { self.scope.deactivate_pinned(cpu_pin) };
    }

    pub(crate) fn cpu_time_output(&self) -> (TimeValue, TimeValue) {
        self.accounting.cpu_time.output(self.scheduler_runtime_ns())
    }

    pub(crate) fn commit_cpu_time_now(&self) {
        let runtime_ns = self.scheduler_runtime_ns();
        self.proc_data.record_cpu_time_transition(|| {
            self.accounting.cpu_time.publish_committed_delta(runtime_ns)
        });
    }

    pub(super) fn sample_scheduler_tick_cpu_time(&self, _observed_ns: u64) {
        let runtime_ns = self.scheduler_runtime_ns();
        self.proc_data.record_cpu_time_transition(|| {
            self.accounting.cpu_time.sample_scheduler_tick(runtime_ns)
        });
    }

    pub(crate) fn cpu_time(&self) -> &CpuTimeAccounting {
        &self.accounting.cpu_time
    }

    /// Returns the clear-child-TID address.
    pub fn clear_child_tid(&self) -> usize {
        self.lifecycle.clear_child_tid.load(Ordering::Relaxed)
    }

    /// Updates the clear-child-TID address.
    pub fn set_clear_child_tid(&self, clear_child_tid: usize) {
        self.lifecycle
            .clear_child_tid
            .store(clear_child_tid, Ordering::Relaxed);
    }

    /// Returns the robust-list head address.
    pub fn robust_list_head(&self) -> usize {
        self.lifecycle.robust_list_head.load(Ordering::SeqCst)
    }

    /// Updates the robust-list head address.
    pub fn set_robust_list_head(&self, robust_list_head: usize) {
        self.lifecycle
            .robust_list_head
            .store(robust_list_head, Ordering::SeqCst);
    }

    /// Returns whether the thread exit transaction has completed.
    pub fn pending_exit(&self) -> bool {
        self.lifecycle.exit.load(Ordering::Acquire)
    }

    /// Claims this thread's exit transaction exactly once.
    pub fn begin_exit(&self) -> bool {
        self.signal().begin_exit()
    }

    /// Publishes completion of the thread exit transaction.
    pub fn set_exit(&self) {
        self.lifecycle.exit.store(true, Ordering::Release);
    }

    pub(crate) fn exit_flag(&self) -> Arc<AtomicBool> {
        self.lifecycle.exit.clone()
    }

    pub(crate) fn exit_event(&self) -> Arc<Source> {
        self.lifecycle.exit_event.clone()
    }

    /// Consumes one pending thread-only exit request.
    pub fn take_exit_request(&self) -> bool {
        self.lifecycle.exit_request.consume()
    }

    /// Probes a pending thread-only exit request without consuming it.
    pub fn has_exit_request(&self) -> bool {
        self.lifecycle.exit_request.is_pending()
    }

    /// Requests a thread-only exit at the next signal safe point.
    pub fn set_exit_request(&self) {
        self.lifecycle.exit_request.publish();
    }

    pub(super) fn publish_deadline_overrun(&self) {
        self.lifecycle.deadline_overrun.publish();
    }

    pub(super) fn take_deadline_overrun(&self) -> bool {
        self.lifecycle.deadline_overrun.consume()
    }

    pub(crate) fn enter_user_memory_access(&self) -> UserMemoryAccessGuard<'_> {
        self.lifecycle.user_memory_access.enter()
    }

    pub(crate) fn has_active_user_memory_access(&self) -> bool {
        self.lifecycle.user_memory_access.is_active()
    }

    /// Marks the current thread as performing a no-fault user read.
    ///
    /// `handle_page_fault` checks this marker before the thread's faultable
    /// user-memory scopes, so a no-fault read keeps its promise even when a
    /// probe exception interrupted an in-progress faultable user copy.
    pub(crate) fn enter_no_fault_user_read(&self) -> UserMemoryAccessGuard<'_> {
        self.lifecycle.no_fault_user_read.enter()
    }

    /// Returns whether a no-fault user read is in progress on this thread.
    pub(crate) fn in_no_fault_user_read(&self) -> bool {
        self.lifecycle.no_fault_user_read.is_active()
    }

    pub(super) fn interrupt(&self) {
        self.lifecycle.interrupted.publish();
    }

    pub(super) fn take_interrupt(&self) -> bool {
        self.lifecycle.interrupted.consume()
    }

    pub(super) fn interrupted(&self) -> bool {
        self.lifecycle.interrupted.is_pending()
    }

    pub(super) fn interrupt_snapshot(&self) -> InterruptSnapshot {
        self.lifecycle.interrupted.snapshot()
    }

    pub(super) fn acknowledge_interrupt(&self, snapshot: InterruptSnapshot) {
        let _advanced = self.lifecycle.interrupted.acknowledge(snapshot);
    }

    /// Returns the registered rseq area pointer.
    pub fn rseq_area(&self) -> usize {
        self.lifecycle.rseq_area.load(Ordering::SeqCst)
    }

    /// Returns the registered rseq signature.
    pub fn rseq_signature(&self) -> u32 {
        self.lifecycle.rseq_signature.load(Ordering::SeqCst)
    }

    /// Updates the registered rseq area and signature.
    pub fn set_rseq_state(&self, addr: usize, sig: u32) {
        self.lifecycle.rseq_area.store(addr, Ordering::SeqCst);
        self.lifecycle.rseq_signature.store(sig, Ordering::SeqCst);
    }

    /// Clears the registered rseq state.
    pub fn clear_rseq_state(&self) {
        self.lifecycle.rseq_area.store(0, Ordering::SeqCst);
        self.lifecycle.rseq_signature.store(0, Ordering::SeqCst);
    }

    /// Returns this thread's signal manager.
    pub fn signal(&self) -> &Arc<ThreadSignalManager> {
        &self.signals.manager
    }

    /// Defers restoration of a temporary syscall signal mask until delivery.
    pub(crate) fn defer_signal_mask_restore(&self, mask: SignalSet) {
        let previous = self
            .signals
            .deferred_mask_restore
            .lock_irqsave()
            .replace(mask);
        assert!(
            previous.is_none(),
            "one thread cannot own nested deferred signal-mask restores"
        );
        self.signals
            .deferred_mask_restore_pending
            .store(true, Ordering::Release);
    }

    /// Takes the mask that the next delivered signal frame must restore.
    pub(crate) fn take_deferred_signal_mask_restore(&self) -> Option<SignalSet> {
        if !self
            .signals
            .deferred_mask_restore_pending
            .load(Ordering::Acquire)
        {
            return None;
        }
        let restore = self.signals.deferred_mask_restore.lock_irqsave().take();
        self.signals
            .deferred_mask_restore_pending
            .store(false, Ordering::Release);
        restore
    }

    /// Tests the Linux-style return-to-user work flags without entering any
    /// signal, exit, or realtime-limit state machine.
    pub(super) fn has_user_return_work(&self) -> bool {
        // A publication can outlive its signal (consumed, ignored or masked).
        // The return path must still reconcile and acknowledge that epoch.
        self.interrupted()
            || self.signal().has_pending_signal_work()
            || self.has_exit_request()
            || self.lifecycle.deadline_overrun.is_pending()
            || self.proc_data.has_ptrace_pending_event()
            || self
                .signals
                .deferred_mask_restore_pending
                .load(Ordering::Acquire)
    }

    /// Returns the OOM score adjustment value.
    pub fn oom_score_adj(&self) -> i32 {
        self.security.oom_score_adj.load(Ordering::SeqCst)
    }

    /// Updates the OOM score adjustment value.
    pub fn set_oom_score_adj(&self, value: i32) {
        self.security.oom_score_adj.store(value, Ordering::SeqCst);
    }

    /// Returns the parent-death signal.
    pub fn pdeathsig(&self) -> u32 {
        self.security.pdeathsig.load(Ordering::Relaxed)
    }

    /// Updates the parent-death signal.
    pub fn set_pdeathsig(&self, sig: u32) {
        self.security.pdeathsig.store(sig, Ordering::Relaxed);
    }

    /// Returns whether no-new-privileges is active.
    pub fn no_new_privs(&self) -> bool {
        self.security.no_new_privs.load(Ordering::Relaxed)
    }

    /// Permanently enables no-new-privileges.
    pub fn set_no_new_privs(&self) {
        self.security.no_new_privs.store(true, Ordering::Relaxed);
    }

    /// Returns a snapshot of the seccomp state.
    pub fn seccomp_state(&self) -> Arc<SeccompState> {
        self.security.seccomp.snapshot()
    }

    /// Evaluates the immutable seccomp snapshot published for this thread.
    pub(crate) fn evaluate_seccomp(&self, uctx: &UserContext) -> SeccompDecision {
        self.security.seccomp.evaluate(uctx)
    }

    /// Tests Linux-style syscall entry work without touching its cold state.
    pub(crate) fn has_seccomp_syscall_work(&self) -> bool {
        self.work.syscall.load(Ordering::Acquire) & SYSCALL_WORK_SECCOMP != 0
    }

    fn publish_seccomp_syscall_work(&self) {
        self.work
            .syscall
            .fetch_or(SYSCALL_WORK_SECCOMP, Ordering::Release);
    }

    /// Copies the parent's final security state while its publication gate is held.
    pub(crate) fn inherit_security(&self, parent: &Thread) -> crate::StarryResult<()> {
        let state = parent.seccomp_state();
        let active = state.is_active();
        self.security.seccomp.inherit(state)?;
        if parent.no_new_privs() {
            self.set_no_new_privs();
        }
        if active {
            self.publish_seccomp_syscall_work();
        }
        Ok(())
    }

    /// Replaces inherited seccomp state.
    pub fn set_seccomp_state(&self, state: Arc<SeccompState>) {
        let active = state.is_active();
        self.security.seccomp.replace(state);
        if active {
            self.publish_seccomp_syscall_work();
        }
    }

    /// Enables strict seccomp mode.
    pub fn install_seccomp_strict(&self) -> crate::StarryResult<()> {
        self.security.seccomp.update(SeccompState::install_strict)?;
        self.publish_seccomp_syscall_work();
        Ok(())
    }

    /// Appends one seccomp filter program.
    pub fn append_seccomp_filter(&self, insns: Vec<SockFilter>) -> crate::StarryResult<()> {
        self.security
            .seccomp
            .update(move |state| state.append_filter(insns))?;
        self.publish_seccomp_syscall_work();
        Ok(())
    }

    /// Returns a credential snapshot.
    pub fn cred(&self) -> Arc<Cred> {
        self.security.cred.lock().clone()
    }

    pub(crate) fn set_cred_single(&self, new_cred: Arc<Cred>) {
        let previous = {
            let mut current = self.security.cred.lock();
            core::mem::replace(&mut *current, new_cred)
        };
        drop(previous);
    }

    /// Replaces credentials for this thread only.
    pub(crate) fn set_thread_cred(&self, new_cred: Cred) {
        self.set_cred_single(Arc::new(new_cred));
    }

    pub(crate) fn claim_fault_dump(&self, signo: u8) -> bool {
        self.trace
            .fault_dump_signo
            .compare_exchange(signo, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    pub(crate) fn set_fault_dump(&self, signo: u8) {
        self.trace.fault_dump_signo.store(signo, Ordering::Release);
    }

    pub(crate) fn clear_fault_dump(&self) {
        self.trace.fault_dump_signo.store(0, Ordering::Release);
    }

    pub(super) fn push_kretprobe(&self, instance: kprobe::retprobe::RetprobeInstance) {
        let Some(mut stack) = self.trace.kretprobe_stack.try_lock_irqsave() else {
            panic!("nested kretprobe tried to re-enter the current task stack");
        };
        if let Err(instance) = stack.try_push(instance) {
            core::mem::forget(instance);
            panic!("current task exceeded its fixed kretprobe nesting capacity");
        }
    }

    pub(super) fn pop_kretprobe(&self) -> kprobe::retprobe::RetprobeInstance {
        let Some(mut stack) = self.trace.kretprobe_stack.try_lock_irqsave() else {
            panic!("nested kretprobe tried to re-enter the current task stack");
        };
        stack.pop().expect("kretprobe instance stack underflow")
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn perf_context(&self) -> &crate::perf::task_context::ThreadPerfContext {
        &self.trace.perf
    }
}

#[cfg(axtest)]
fn inactive_one_shot_flag_consumption_is_read_only_for_test() -> bool {
    let flag = OneShotFlag::new();
    if flag.consume() {
        return false;
    }
    flag.publish();
    flag.consume() && !flag.consume() && flag.consume_rmw_count() == 1
}

#[cfg(all(test, axtest))]
mod axtests {
    #[axtest::axtest]
    fn cancelled_thread_releases_tid_before_last_identity() {
        use alloc::sync::Arc;

        use crate::task::{PidReservation, PidReservationKind, Tid};

        let namespace = crate::task::new_test_pid_namespace();
        let reservation = PidReservation::reserve(&namespace, PidReservationKind::Thread).unwrap();
        let identity = reservation.identity();
        let number = identity.root_number();
        let retired = Arc::downgrade(&identity);
        let ownership = super::ThreadPidOwnership {
            tid_lease: Some(identity.acquire_role::<Tid>().unwrap()),
            identity,
        };

        // Cancellation can retire the reservation before deferred scheduler
        // reclamation destroys the prepared thread and its final identity pin.
        drop(reservation);
        assert!(namespace.lookup(number).is_none());
        drop(ownership);
        assert!(retired.upgrade().is_none());
    }

    #[axtest::axtest]
    fn inactive_one_shot_flag_consumption_is_read_only() {
        assert!(super::inactive_one_shot_flag_consumption_is_read_only_for_test());
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};

    use super::ThreadSecurity;
    use crate::{sync::Mutex, task::SeccompStateStore};

    #[test]
    fn seccomp_reads_use_an_immutable_snapshot_store() {
        fn assert_pi_mutex<T>(_: &Mutex<T>) {}
        fn assert_seccomp_store(_: &SeccompStateStore) {}
        fn assert_security_lock_types(security: &ThreadSecurity) {
            assert_seccomp_store(&security.seccomp);
            assert_pi_mutex(&security.cred);
        }

        let _ = assert_security_lock_types as fn(&ThreadSecurity);
    }

    #[test]
    fn user_trap_slot_preserves_consistent_snapshots_and_rejects_in_progress_writes() {
        use alloc::sync::Arc;

        use super::{UserTrapSlot, UserTrapSnapshot};

        let slot = UserTrapSlot::new();
        assert_eq!(slot.load(), None);

        let snap_a = UserTrapSnapshot {
            syscall: Some((0, [11, 12, 13, 14, 15, 16])),
            sp: 0x7fff_0010,
            pc: 0x4000_0010,
        };
        let snap_b = UserTrapSnapshot {
            syscall: Some((39, [21, 22, 23, 24, 25, 26])),
            sp: 0x7fff_0020,
            pc: 0x4000_0020,
        };
        let snap_non_sys = UserTrapSnapshot {
            syscall: None,
            sp: 0x7fff_0030,
            pc: 0x4000_0030,
        };

        slot.publish_snapshot(snap_a);
        assert_eq!(slot.load(), Some(snap_a));
        slot.publish_snapshot(snap_non_sys);
        assert_eq!(slot.load(), Some(snap_non_sys));

        // Simulate an in-progress update (odd sequence): reader must return None.
        let prev = slot.seq.load(Ordering::Relaxed);
        slot.seq.store(prev.wrapping_add(1), Ordering::Release);
        assert_eq!(slot.load(), None);
        slot.seq.store(prev.wrapping_add(2), Ordering::Release);
        assert_eq!(slot.load(), Some(snap_non_sys));

        // Concurrent writer/reader stress: every observed Some(snap) must be a
        // complete snapshot (either snap_a or snap_b), never a torn mix.
        let shared = Arc::new(UserTrapSlot::new());
        let done = Arc::new(AtomicBool::new(false));
        let w_slot = Arc::clone(&shared);
        let w_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            for i in 0..200_000usize {
                w_slot.publish_snapshot(if i & 1 == 0 { snap_a } else { snap_b });
            }
            w_done.store(true, Ordering::Release);
        });

        let mut observed = 0usize;
        while !done.load(Ordering::Acquire) {
            if let Some(got) = shared.load() {
                assert!(
                    got == snap_a || got == snap_b,
                    "observed torn UserTrapSnapshot: {got:?}"
                );
                observed += 1;
            }
        }
        writer.join().unwrap();
        assert!(observed > 0);
        let final_snap = shared.load().expect("final snapshot must be readable");
        assert!(final_snap == snap_a || final_snap == snap_b);
    }

    #[test]
    fn sample_user_trap_rejects_wakeup_reblock_and_ptrace_handoff_interleavings() {
        use core::cell::Cell;

        use ax_std::os::arceos::task::thread::ThreadState;

        use super::{UserTrapSlot, UserTrapSnapshot, sample_user_trap_with};
        use crate::task::PtraceStopSnapshot;

        let snap_a = UserTrapSnapshot {
            syscall: Some((0, [1, 2, 3, 4, 5, 6])),
            sp: 0x7fff_1000,
            pc: 0x40_1000,
        };
        let snap_b = UserTrapSnapshot {
            syscall: Some((35, [7, 8, 9, 10, 11, 12])),
            sp: 0x7fff_2000,
            pc: 0x40_2000,
        };

        // 1. Stable Blocked park with unchanged park_sequence & trap_seq returns snap_a.
        let slot = UserTrapSlot::new();
        slot.publish_snapshot(snap_a);
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Absent,
                || ThreadState::Blocked,
                || 10,
                || {},
            ),
            Some(snap_a)
        );

        // 2. Controlled interleaving: A -> wake -> B -> Blocked(B) mid-sample.
        // Both pre- and post-checks observe Blocked, yet park_sequence and
        // trap_seq advanced; reader MUST return None ("running"), never stale A.
        let park_seq = Cell::new(10u64);
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Absent,
                || ThreadState::Blocked,
                || park_seq.get(),
                || {
                    slot.publish_snapshot(snap_b);
                    park_seq.set(11);
                },
            ),
            None
        );

        // 3. Controlled interleaving: spurious wake & re-block within the SAME
        // syscall (trap_seq unchanged, park_sequence incremented) -> None.
        let park_seq = Cell::new(20u64);
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Absent,
                || ThreadState::Blocked,
                || park_seq.get(),
                || park_seq.set(21),
            ),
            None
        );

        // 4. Controlled interleaving: target wakes and is Running at post-check -> None.
        let state = Cell::new(ThreadState::Blocked);
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Absent,
                || state.get(),
                || 30,
                || state.set(ThreadState::Running),
            ),
            None
        );

        // 5. Controlled interleaving: ptrace stop 1 -> Resuming -> re-stop 2,
        // and Absent -> Active mid-sample.
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Active(snap_a),
                || ThreadState::Blocked,
                || 40,
                || {},
            ),
            Some(snap_a)
        );
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Resuming,
                || ThreadState::Blocked,
                || 40,
                || {},
            ),
            None
        );
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || PtraceStopSnapshot::Active(snap_b),
                || ThreadState::Blocked,
                || 41,
                || {},
            ),
            Some(snap_b)
        );
        let ptrace_phase = Cell::new(0u8);
        assert_eq!(
            sample_user_trap_with(
                &slot,
                false,
                || {
                    if ptrace_phase.get() == 0 {
                        PtraceStopSnapshot::Absent
                    } else {
                        PtraceStopSnapshot::Active(snap_b)
                    }
                },
                || ThreadState::Blocked,
                || 42,
                || ptrace_phase.set(1),
            ),
            None
        );

        // 6. High-priority reader preempting a publisher at an odd sequence
        // number exits in O(1) with None instead of spinning.
        let odd_slot = UserTrapSlot::new();
        odd_slot.seq.store(1, Ordering::Release);
        assert_eq!(odd_slot.load_with_seq(), None);
        assert_eq!(
            sample_user_trap_with(
                &odd_slot,
                false,
                || PtraceStopSnapshot::Absent,
                || ThreadState::Blocked,
                || 50,
                || {},
            ),
            None
        );
    }
}

#[cfg(axtest)]
#[axtest::axtest]
fn thread_state_creation_returns_allocation_failure() {
    use ax_std::os::arceos::task::thread::ThreadAllocationProbe;

    use crate::task::{PidReservation, PidReservationKind, Tgid};

    let attempt = |failure| {
        let reservation =
            PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader).unwrap();
        let identity = reservation.identity();
        let tid = identity.acquire_role::<Tid>().unwrap();
        let tgid = identity.acquire_role::<Tgid>().unwrap();
        let process = crate::task::new_test_process_data(identity.clone(), tgid);
        let retired = Arc::downgrade(&process);
        let probe = ThreadAllocationProbe::fail_at(failure).unwrap();
        let result = Thread::new(
            identity,
            tid,
            process,
            None,
            Default::default(),
            Scope::new(),
        );
        let attempts = probe.attempts();
        drop(probe);
        if failure == usize::MAX {
            let thread = result.expect("private thread construction must succeed");
            let probe = ThreadAllocationProbe::fail_at(0).unwrap();
            let error = thread
                .prepare_vfork_done()
                .expect_err("vfork completion allocation failure must return ENOMEM");
            assert_eq!(error.linux_errno(), syscalls::Errno::ENOMEM);
            assert_eq!(probe.attempts(), 1);
            drop(probe);
            assert!(thread.lifecycle.vfork_done.lock_irqsave().is_none());
            thread.prepare_vfork_done().unwrap();
            drop(thread);
        } else {
            let error = result
                .err()
                .expect("thread state allocation must return ENOMEM");
            assert_eq!(error.linux_errno(), syscalls::Errno::ENOMEM);
            assert_eq!(attempts, failure + 1);
        }
        assert!(
            retired.upgrade().is_none(),
            "failed thread state retained process ownership"
        );
        drop(reservation);
        attempts
    };
    let attempts = attempt(usize::MAX);
    assert!(attempts > 0);
    for failure in 0..attempts {
        attempt(failure);
    }
}
