//! Ptrace ownership, stop records, and architecture register snapshots.

use alloc::{collections::BTreeMap, string::String, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use ax_runtime::hal::cpu::user::UserContext;
use axpoll::IoEvents;
use axpoll_set::PollSet;
use starry_signal::{SignalInfo, Signo};

use super::{
    Cred, PidIdentity, PidSnapshot, PidView, ProcessData, SyscallTrapInfo, TidNumber, UserTaskRef,
    thread::UserTrapSnapshot,
};
use crate::sync::Mutex;

/// Access mode for Linux-style `ptrace_may_access()` authorization.
///
/// Distinguishes inspection strength (`Read` vs `Attach`) and which caller
/// credentials are evaluated (`FsCreds` for procfs/VFS operations vs
/// `RealCreds` for `ptrace(2)` attach/seize).
///
/// Current StarryOS scope: enforces same-thread-group bypass, user-namespace
/// scoping of `CAP_SYS_PTRACE`, UID/GID matching, `dumpable == 1`, and
/// capability-subset checks. LSM and Yama `ptrace_scope` hooks are not yet
/// implemented in StarryOS, so `Read` and `Attach` currently share this DAC +
/// dumpable + capability core while keeping distinct modes at call sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtraceAccessMode {
    /// `PTRACE_MODE_READ_FSCREDS` (e.g. procfs magic links).
    ReadFs,
    /// `PTRACE_MODE_ATTACH_FSCREDS` (e.g. `/proc/<pid>/syscall`).
    AttachFs,
    /// `PTRACE_MODE_ATTACH_REALCREDS` (e.g. `ptrace(PTRACE_ATTACH/SEIZE)`).
    AttachReal,
}

/// Checks whether `caller` may inspect or attach to `target` under `mode`.
///
/// Ordinary callers (procfs magic links, `PTRACE_ATTACH`, `PTRACE_SEIZE`) only
/// need the boolean decision and avoid capturing `exe_path` or `pid_identity`.
pub(crate) fn ptrace_may_access(
    caller: &UserTaskRef,
    target: &UserTaskRef,
    mode: PtraceAccessMode,
) -> bool {
    let caller_thread = caller.as_thread();
    let target_thread = target.as_thread();
    if Arc::ptr_eq(&caller_thread.proc_data, &target_thread.proc_data) {
        return true;
    }
    let (target_cred, target_dumpable) = capture_target_access_facts(target_thread);
    evaluate_foreign_ptrace_access(caller_thread, &target_cred, target_dumpable, mode)
}

/// Authorizes `caller` against `target` under `mode` and returns the exact
/// [`PtraceTargetContext`] observation used to make that decision.
///
/// Reuses the exact `Arc<Cred>` and `dumpable` snapshot evaluated by the common
/// authorization rule before attaching `target_identity` and `target_image`,
/// without re-sampling credentials. Ptrace-relationship rules (such as
/// rejecting self-attach or already-traced targets) belong to `ptrace(2)`
/// itself and are intentionally excluded here so procfs readers only apply
/// credential/dumpable/namespace authorization.
pub(crate) fn ptrace_authorize_context(
    caller: &UserTaskRef,
    target: &UserTaskRef,
    mode: PtraceAccessMode,
) -> Option<PtraceTargetContext> {
    let caller_thread = caller.as_thread();
    let target_thread = target.as_thread();
    let (target_cred, target_dumpable) = capture_target_access_facts(target_thread);
    let allowed = Arc::ptr_eq(&caller_thread.proc_data, &target_thread.proc_data)
        || evaluate_foreign_ptrace_access(caller_thread, &target_cred, target_dumpable, mode);
    if !allowed {
        return None;
    }
    Some(PtraceTargetContext {
        target_identity: target_thread.pid_identity(),
        target_cred,
        target_dumpable,
        target_image: target_thread.proc_data.exe_path(),
    })
}

/// Observed security context of one exact target task at the instant
/// [`ptrace_authorize_context`] evaluated authorization.
///
/// Retaining the immutable `Arc`s (`target_identity`, `target_cred`, and
/// `target_image`) prevents heap-address reuse while a cached record holds
/// this context, so `Arc::ptr_eq` uniquely identifies the exact target thread,
/// credential generation, and exec image generation (since every `execve`
/// commit replaces `ProcessData::exe_path` with a newly allocated `Arc`).
#[derive(Clone)]
pub(crate) struct PtraceTargetContext {
    target_identity: Arc<PidIdentity>,
    target_cred: Arc<Cred>,
    target_dumpable: i32,
    target_image: Arc<String>,
}

impl PtraceTargetContext {
    /// Captures the target thread's exact identity, immutable credential
    /// snapshot, `dumpable` state, and exec image identity.
    ///
    /// Reads target credentials BEFORE `dumpable()` (SeqCst). Credential
    /// setters clear `dumpable` before publishing new credentials, so any
    /// observer that sees the new credentials is guaranteed to also observe
    /// `dumpable == 0`.
    pub(crate) fn capture(target: &UserTaskRef) -> Self {
        let target_thread = target.as_thread();
        let (target_cred, target_dumpable) = capture_target_access_facts(target_thread);
        Self {
            target_identity: target_thread.pid_identity(),
            target_cred,
            target_dumpable,
            target_image: target_thread.proc_data.exe_path(),
        }
    }

    /// Returns whether two observations belong to the exact same target
    /// security context (same thread identity, credential generation,
    /// `dumpable` state, and exec image generation).
    pub(crate) fn same_security_context(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.target_identity, &other.target_identity)
            && Arc::ptr_eq(&self.target_cred, &other.target_cred)
            && self.target_dumpable == other.target_dumpable
            && Arc::ptr_eq(&self.target_image, &other.target_image)
    }
}

/// Captures target credentials BEFORE `dumpable()` (SeqCst) so any observer
/// that sees newly published credentials also sees the cleared `dumpable`
/// flag written beforehand by credential setters.
fn capture_target_access_facts(target_thread: &super::Thread) -> (Arc<Cred>, i32) {
    let target_cred = target_thread.cred();
    let target_dumpable = target_thread.proc_data.dumpable();
    (target_cred, target_dumpable)
}

fn evaluate_foreign_ptrace_access(
    caller_thread: &super::Thread,
    target_cred: &Cred,
    target_dumpable: i32,
    mode: PtraceAccessMode,
) -> bool {
    let from = caller_thread.cred();
    let same_user_ns = Arc::ptr_eq(from.user_namespace(), target_cred.user_namespace());
    let has_cap_sys_ptrace = from.has_cap_in(
        target_cred.user_namespace(),
        linux_raw_sys::general::CAP_SYS_PTRACE,
    );
    ptrace_may_access_creds(
        &from,
        target_cred,
        same_user_ns,
        has_cap_sys_ptrace,
        target_dumpable,
        mode,
    )
}

fn ptrace_may_access_creds(
    caller: &Cred,
    target: &Cred,
    same_user_ns: bool,
    caller_has_cap_sys_ptrace: bool,
    target_dumpable: i32,
    mode: PtraceAccessMode,
) -> bool {
    if caller_has_cap_sys_ptrace {
        return true;
    }
    if !same_user_ns || target_dumpable != 1 {
        return false;
    }
    let (caller_uid, caller_gid, caller_caps) = match mode {
        PtraceAccessMode::ReadFs | PtraceAccessMode::AttachFs => {
            (caller.fsuid, caller.fsgid, caller.cap_effective)
        }
        PtraceAccessMode::AttachReal => (caller.uid, caller.gid, caller.cap_permitted),
    };
    [target.uid, target.euid, target.suid]
        .iter()
        .all(|id| *id == caller_uid)
        && [target.gid, target.egid, target.sgid]
            .iter()
            .all(|id| *id == caller_gid)
        && target.cap_permitted & !caller_caps == 0
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SyscallTraceState {
    #[default]
    None,
    Entry,
    Exit,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PtraceAttachMode {
    #[default]
    None,
    Attach,
    Seize,
}

struct PtraceStopRecord {
    stop_id: u64,
    revision: u64,
    signo: Option<Signo>,
    uctx: UserContext,
    siginfo: Option<SignalInfo>,
    kind: PtraceStopKind,
    reported: bool,
    event: u32,
    event_msg: PtraceEventMessage,
}

/// One thread's immutable wait report, captured before releasing the stop lock.
#[derive(Clone, Copy)]
pub(crate) struct PtraceWaitStop {
    pub tid: TidNumber,
    pub signo: Signo,
    pub event: u32,
    pub syscall: bool,
    pub options: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtraceWaitAction {
    Observe,
    Consume,
}

/// Boundary at which a ptrace syscall stop was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtraceSyscallPhase {
    Entry,
    Exit,
}

/// Classification of one recorded ptrace stop, owned under `ptrace.stops`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtraceStopKind {
    Signal,
    Syscall {
        phase: PtraceSyscallPhase,
        number: usize,
        original_arg0: usize,
    },
}

impl PtraceStopKind {
    pub(crate) fn syscall(phase: PtraceSyscallPhase, number: usize, original_arg0: usize) -> Self {
        Self::Syscall {
            phase,
            number,
            original_arg0,
        }
    }

    pub(crate) fn is_syscall(self) -> bool {
        matches!(self, Self::Syscall { .. })
    }
}

/// Three-state ptrace stop observation for one exact TID.
///
/// Distinguishes an active stop (`signo.is_some()`), a tracer-resumed stop
/// whose record has not yet been consumed by the tracee (`signo == None`), and
/// the absence of any stop record in `ptrace.stops`, without ever falling back
/// to the thread-group leader or any sibling thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtraceStopObservation<T> {
    /// This TID currently owns an active ptrace stop (`signo.is_some()`).
    Active(T),
    /// The tracer resumed this TID (`signo == None`), but the tracee has not
    /// yet consumed its stop record; procfs reports `running` while active-stop
    /// ptrace operations return `ESRCH`.
    Resuming,
    /// This TID has no stop record in `ptrace.stops`.
    Absent,
}

/// Compact trap-register observation projected for `/proc/<pid>/syscall`.
pub(crate) type PtraceStopSnapshot = PtraceStopObservation<UserTrapSnapshot>;

/// Identity and mutation revision of one active ptrace stop record.
///
/// Cross-lock register updates pass this token back to
/// [`ProcessData::update_ptrace_stop_user_regs_for`] so a stale snapshot from
/// before a resume, same-TID re-stop, or concurrent edit cannot overwrite a
/// newer stop record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PtraceStopToken {
    stop_id: u64,
    revision: u64,
}

/// Full register context and stop classification captured in one `stops` lock
/// acquisition for `PTRACE_GETREGS` / `PTRACE_GETREGSET` / `PTRACE_PEEKUSER`.
#[derive(Clone, Copy)]
pub(crate) struct PtraceStopRegsSnapshot {
    #[cfg(all(test, axtest))]
    pub token: PtraceStopToken,
    pub uctx: UserContext,
    pub kind: PtraceStopKind,
}

/// Failure outcome of an atomic ptrace stop register update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtraceStopUpdateError<E> {
    /// Target TID has no active ptrace stop (`Resuming` or `Absent`).
    NotActive,
    /// Target TID resumed, re-stopped, or was concurrently edited since the
    /// caller's [`PtraceStopToken`] was captured.
    StaleStop,
    /// Pure register validation failed; the stored stop record was not mutated.
    Invalid(E),
}

impl PtraceStopRecord {
    fn new(
        stop_id: u64,
        signo: Signo,
        uctx: &UserContext,
        kind: PtraceStopKind,
        pending_event: Option<PtracePendingEvent>,
    ) -> Self {
        Self {
            stop_id,
            revision: 0,
            signo: Some(signo),
            uctx: *uctx,
            siginfo: Some(SignalInfo::new_kernel(signo)),
            kind,
            reported: false,
            event: pending_event.as_ref().map_or(0, |event| event.event),
            event_msg: pending_event
                .as_ref()
                .map_or(PtraceEventMessage::Value(0), |event| event.msg.clone()),
        }
    }

    fn token(&self) -> PtraceStopToken {
        PtraceStopToken {
            stop_id: self.stop_id,
            revision: self.revision,
        }
    }

    fn trap_snapshot(&self) -> UserTrapSnapshot {
        let syscall = match self.kind {
            PtraceStopKind::Signal => None,
            PtraceStopKind::Syscall {
                number,
                original_arg0,
                ..
            } => Some(SyscallTrapInfo {
                number,
                arg0: original_arg0,
            }),
        };
        UserTrapSnapshot::from_context(&self.uctx, syscall)
    }

    fn regs_snapshot(&self) -> PtraceStopRegsSnapshot {
        PtraceStopRegsSnapshot {
            #[cfg(all(test, axtest))]
            token: self.token(),
            uctx: self.uctx,
            kind: self.kind,
        }
    }
}

#[derive(Clone)]
enum PtraceEventMessage {
    Value(usize),
    Pid(PidSnapshot),
}

struct PtracePendingEvent {
    event: u32,
    msg: PtraceEventMessage,
}

/// Pending ptrace work published to tracees returning to userspace.
///
/// A false `present` value is authoritative and keeps the ordinary untraced
/// return path lock-free, matching Linux's task-work flag gate. A true value
/// only selects the slow path; the map remains the source of truth for one
/// exact thread.
struct PtracePendingEvents {
    present: AtomicBool,
    events: Mutex<BTreeMap<TidNumber, PtracePendingEvent>>,
}

impl PtracePendingEvents {
    fn new() -> Self {
        Self {
            present: AtomicBool::new(false),
            events: Mutex::new(BTreeMap::new()),
        }
    }

    fn insert(&self, tid: TidNumber, event: PtracePendingEvent) {
        let mut events = self.events.lock();
        events.insert(tid, event);
        // The event contents become visible before userspace-return observers
        // enter the slow path.
        self.present.store(true, Ordering::Release);
    }

    fn remove(&self, tid: TidNumber) -> Option<PtracePendingEvent> {
        let mut events = self.events.lock();
        let event = events.remove(&tid);
        if events.is_empty() {
            self.present.store(false, Ordering::Release);
        }
        event
    }

    fn clear(&self) {
        let mut events = self.events.lock();
        events.clear();
        self.present.store(false, Ordering::Release);
    }

    fn contains_key(&self, tid: TidNumber) -> bool {
        if !self.present() {
            return false;
        }
        self.events.lock().contains_key(&tid)
    }

    fn event_for(&self, tid: TidNumber) -> Option<u32> {
        if !self.present() {
            return None;
        }
        self.events.lock().get(&tid).map(|pending| pending.event)
    }

    fn is_empty(&self) -> bool {
        if !self.present() {
            return true;
        }
        self.events.lock().is_empty()
    }

    fn present(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }
}

/// Ptrace state owned by one process generation.
pub(super) struct ProcessPtraceState {
    tracer_identity: Mutex<Option<Arc<PidIdentity>>>,
    traceme: AtomicBool,
    stops_present: AtomicBool,
    stops: Mutex<BTreeMap<TidNumber, PtraceStopRecord>>,
    next_stop_id: AtomicU64,
    selected_tid: AtomicU32,
    stop_event: Arc<PollSet>,
    resume_signo: Mutex<BTreeMap<TidNumber, u32>>,
    resume_signal_bypass: Mutex<BTreeMap<TidNumber, u32>>,
    exec_stop_pending: Mutex<Option<PidSnapshot>>,
    attach_mode: AtomicU8,
    singlestep_tid: AtomicU32,
    syscall_trace: Mutex<BTreeMap<TidNumber, SyscallTraceState>>,
    options: AtomicUsize,
    pending_events: PtracePendingEvents,
    ss_saved_insn: Mutex<BTreeMap<TidNumber, (usize, usize)>>,
    stop_fp_data: Mutex<BTreeMap<TidNumber, PtraceStopFpData>>,
}

impl ProcessPtraceState {
    pub(super) fn new() -> Self {
        Self {
            tracer_identity: Mutex::new(None),
            traceme: AtomicBool::new(false),
            stops_present: AtomicBool::new(false),
            stops: Mutex::new(BTreeMap::new()),
            next_stop_id: AtomicU64::new(1),
            selected_tid: AtomicU32::new(0),
            stop_event: Arc::default(),
            resume_signo: Mutex::new(BTreeMap::new()),
            resume_signal_bypass: Mutex::new(BTreeMap::new()),
            exec_stop_pending: Mutex::new(None),
            attach_mode: AtomicU8::new(PtraceAttachMode::None as u8),
            singlestep_tid: AtomicU32::new(0),
            syscall_trace: Mutex::new(BTreeMap::new()),
            options: AtomicUsize::new(0),
            pending_events: PtracePendingEvents::new(),
            ss_saved_insn: Mutex::new(BTreeMap::new()),
            stop_fp_data: Mutex::new(BTreeMap::new()),
        }
    }

    fn publish_stop(&self, tid: TidNumber, signo: Signo, uctx: &UserContext, kind: PtraceStopKind) {
        // PTRACE_EVENT_* payloads belong to event/signal stops, never syscall
        // entry/exit stops. Leaving `pending_events` intact on syscall stops
        // preserves an asynchronous `PTRACE_INTERRUPT` until the user-return
        // path delivers `PTRACE_EVENT_STOP`.
        let pending_event = match kind {
            PtraceStopKind::Signal => self.pending_events.remove(tid),
            PtraceStopKind::Syscall { .. } => None,
        };
        let stop_id = self.next_stop_id.fetch_add(1, Ordering::Relaxed);
        let stop = PtraceStopRecord::new(stop_id, signo, uctx, kind, pending_event);
        {
            let mut stops = self.stops.lock();
            stops.insert(tid, stop);
            self.stops_present.store(true, Ordering::Release);
        }
        self.selected_tid.store(tid.get(), Ordering::Release);
    }

    /// Reads one exact TID's stop record under a single `stops` lock
    /// acquisition and projects it via a module-private pure transform before
    /// releasing the lock. Never falls back to the thread-group leader.
    fn with_stop_snapshot<T>(
        &self,
        tid: TidNumber,
        project: impl FnOnce(&PtraceStopRecord) -> T,
    ) -> PtraceStopObservation<T> {
        if !self.stops_present.load(Ordering::Acquire) {
            return PtraceStopObservation::Absent;
        }
        let stops = self.stops.lock();
        let Some(stop) = stops.get(&tid) else {
            return PtraceStopObservation::Absent;
        };
        if stop.signo.is_none() {
            return PtraceStopObservation::Resuming;
        }
        PtraceStopObservation::Active(project(stop))
    }

    fn stop_trap_snapshot_for(&self, tid: TidNumber) -> PtraceStopSnapshot {
        self.with_stop_snapshot(tid, PtraceStopRecord::trap_snapshot)
    }

    fn stop_regs_snapshot_for(
        &self,
        tid: TidNumber,
    ) -> PtraceStopObservation<PtraceStopRegsSnapshot> {
        self.with_stop_snapshot(tid, PtraceStopRecord::regs_snapshot)
    }

    fn stop_kind_for(&self, tid: TidNumber) -> PtraceStopObservation<PtraceStopKind> {
        self.with_stop_snapshot(tid, |stop| stop.kind)
    }

    /// Validates and commits a pure register and syscall-metadata update for
    /// one exact active stop inside a single `stops` lock acquisition.
    ///
    /// When `expected` is provided, the commit verifies both stop identity and
    /// revision so a stale read-modify-write can never overwrite a resumed,
    /// re-stopped, or concurrently modified record. Validation runs on a local
    /// copy first, guaranteeing zero partial commit on error.
    fn update_active_stop_regs<E>(
        &self,
        tid: TidNumber,
        expected: Option<PtraceStopToken>,
        apply: impl FnOnce(&mut UserContext, &mut PtraceStopKind) -> Result<(), E>,
    ) -> Result<PtraceStopToken, PtraceStopUpdateError<E>> {
        let mut stops = self.stops.lock();
        let Some(stop) = stops.get_mut(&tid) else {
            return Err(PtraceStopUpdateError::NotActive);
        };
        if stop.signo.is_none() {
            return Err(PtraceStopUpdateError::NotActive);
        }
        if let Some(expected) = expected
            && stop.token() != expected
        {
            return Err(PtraceStopUpdateError::StaleStop);
        }
        let mut next_uctx = stop.uctx;
        let mut next_kind = stop.kind;
        apply(&mut next_uctx, &mut next_kind).map_err(PtraceStopUpdateError::Invalid)?;
        stop.uctx = next_uctx;
        stop.kind = next_kind;
        stop.revision = stop.revision.wrapping_add(1);
        Ok(stop.token())
    }

    /// Snapshots ptrace work for one syscall boundary.
    ///
    /// As in Linux's `syscall_work`, an untraced task takes a lock-free fast
    /// path. Traced tasks retain their entry/exit state across the stop; the
    /// tracer advances it only when resuming that exact syscall stop.
    pub(super) fn syscall_trace_if_active(
        &self,
        resolve_tid: impl FnOnce() -> TidNumber,
    ) -> Option<(TidNumber, SyscallTraceState)> {
        if !self.traceme.load(Ordering::Acquire)
            && self.attach_mode.load(Ordering::Acquire) == PtraceAttachMode::None as u8
        {
            return None;
        }
        let tid = resolve_tid();
        Some((
            tid,
            self.syscall_trace
                .lock()
                .get(&tid)
                .copied()
                .unwrap_or_default(),
        ))
    }

    fn has_pending_event_for(&self, tid: TidNumber) -> bool {
        self.pending_events.contains_key(tid)
    }

    fn has_pending_syscall_event_for(&self, tid: TidNumber) -> bool {
        self.pending_events
            .event_for(tid)
            .is_some_and(|event| event != crate::syscall::ptrace::PTRACE_EVENT_STOP)
    }
}

#[cfg(axtest)]
fn inactive_ptrace_syscall_gate_is_lock_free_for_test() -> bool {
    let tid_resolved = AtomicBool::new(false);
    let inactive = ProcessPtraceState::new().syscall_trace_if_active(|| {
        tid_resolved.store(true, Ordering::Release);
        TidNumber::try_from(1).unwrap()
    });
    inactive.is_none() && !tid_resolved.load(Ordering::Acquire)
}

#[cfg(axtest)]
fn inactive_ptrace_pending_event_gate_is_nonblocking_for_test() -> bool {
    let state = ProcessPtraceState::new();
    let tid = TidNumber::try_from(1).unwrap();
    // All inactive queries must complete while this task owns the real map
    // lock. A regression takes the same nonrecursive Mutex again instead of
    // relying on another CPU to run within an arbitrary number of yields.
    let _pending_events = state.pending_events.events.lock();
    !state.has_pending_event_for(tid)
        && !state.has_pending_syscall_event_for(tid)
        && state.pending_events.is_empty()
}

#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy)]
pub struct PtraceStopFpData {
    pub regs: [u64; 32],
    pub fcsr: usize,
}

#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
pub struct PtraceStopFpData {
    pub regs: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
}

#[cfg(target_arch = "loongarch64")]
#[derive(Clone, Copy)]
pub struct PtraceStopFpData {
    pub regs: [u64; 32],
    pub fp_high: [u64; 32],
    pub fp_lasx_hi0: [u64; 32],
    pub fp_lasx_hi1: [u64; 32],
    pub fcc: [u8; 8],
    pub fcsr: u32,
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
#[derive(Clone, Copy)]
pub struct PtraceStopFpData;

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
pub struct PtraceStopFpData(pub ax_cpu::registers::UserXstate);

impl ProcessData {
    /// Mark this process as traceable by its parent.
    pub fn set_ptrace_traceme(&self) {
        if let Some(parent) = self.proc.parent() {
            self.set_ptrace_tracer(&parent.identity());
        }
        self.ptrace.traceme.store(true, Ordering::Release);
    }

    pub fn clear_ptrace_traceme(&self) {
        self.ptrace.traceme.store(false, Ordering::Release);
    }

    pub fn is_ptrace_traceme(&self) -> bool {
        self.ptrace.traceme.load(Ordering::Acquire)
    }

    pub fn set_ptrace_tracer(&self, tracer: &Arc<PidIdentity>) {
        // Publish the tracer-side gate first. A waiter that still observes
        // false cannot race with an already visible tracee relationship.
        tracer.mark_ptrace_tracee_registered();
        *self.ptrace.tracer_identity.lock() = Some(tracer.clone());
    }

    pub fn clear_ptrace_tracer(&self) {
        *self.ptrace.tracer_identity.lock() = None;
    }

    pub fn ptrace_tracer_identity(&self) -> Option<Arc<PidIdentity>> {
        self.ptrace.tracer_identity.lock().clone()
    }

    /// Record that this tracee is stopped by `signo`.
    pub fn set_ptrace_stop(&self, tid: TidNumber, signo: Signo, uctx: &UserContext) {
        self.ptrace
            .publish_stop(tid, signo, uctx, PtraceStopKind::Signal);
    }

    /// Record that this tracee is stopped at a syscall entry or exit boundary.
    pub(crate) fn set_ptrace_syscall_stop(
        &self,
        tid: TidNumber,
        signo: Signo,
        uctx: &UserContext,
        phase: PtraceSyscallPhase,
        syscall_no: usize,
        original_arg0: usize,
    ) {
        self.ptrace.publish_stop(
            tid,
            signo,
            uctx,
            PtraceStopKind::syscall(phase, syscall_no, original_arg0),
        );
    }

    pub fn select_ptrace_stop(&self, tid: TidNumber) -> bool {
        if self.ptrace.stops.lock().contains_key(&tid) {
            self.ptrace.selected_tid.store(tid.get(), Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn selected_ptrace_stop_tid(&self) -> Option<TidNumber> {
        let selected = TidNumber::try_from(self.ptrace.selected_tid.load(Ordering::Acquire)).ok();
        let stops = self.ptrace.stops.lock();
        if selected.is_some_and(|tid| stops.get(&tid).is_some_and(|stop| stop.signo.is_some())) {
            selected
        } else {
            stops
                .iter()
                .find_map(|(tid, stop)| stop.signo.is_some().then_some(*tid))
        }
    }

    pub fn has_ptrace_stop(&self, tid: TidNumber) -> bool {
        self.ptrace.stops.lock().contains_key(&tid)
    }

    pub fn ptrace_stop_signo_for(&self, tid: TidNumber) -> Option<Signo> {
        self.ptrace
            .stops
            .lock()
            .get(&tid)
            .and_then(|stop| stop.signo)
    }

    /// Captures and optionally consumes one report without retaining a lock
    /// across user-memory access. An explicit TID never falls back to a sibling.
    pub(crate) fn ptrace_wait_stop(
        &self,
        exact_tid: Option<TidNumber>,
        action: PtraceWaitAction,
    ) -> Option<PtraceWaitStop> {
        let mut stops = self.ptrace.stops.lock();
        let tid = if let Some(tid) = exact_tid {
            tid
        } else if let Some((tid, _)) = stops
            .iter()
            .find(|(_, stop)| !stop.reported && stop.signo.is_some() && stop.event != 0)
        {
            *tid
        } else {
            if !self.ptrace.pending_events.is_empty() {
                return None;
            }
            *stops
                .iter()
                .find(|(_, stop)| !stop.reported && stop.signo.is_some())?
                .0
        };
        let stop = stops.get_mut(&tid)?;
        if stop.reported {
            return None;
        }
        let report = PtraceWaitStop {
            tid,
            signo: stop.signo?,
            event: stop.event,
            syscall: stop.kind.is_syscall(),
            options: self.ptrace.options.load(Ordering::Acquire),
        };
        if action == PtraceWaitAction::Consume {
            // Like Linux wait_task_stopped, claim the report before copyout.
            // A failed user write does not make the same stop reportable again.
            stop.reported = true;
        }
        self.ptrace.selected_tid.store(tid.get(), Ordering::Release);
        Some(report)
    }

    pub fn ptrace_stop_siginfo_for(&self, tid: TidNumber) -> Option<SignalInfo> {
        self.ptrace
            .stops
            .lock()
            .get(&tid)
            .and_then(|stop| stop.siginfo)
    }

    pub fn set_ptrace_stop_siginfo_for(
        &self,
        tid: TidNumber,
        signo: Signo,
        siginfo: SignalInfo,
    ) -> bool {
        let mut stops = self.ptrace.stops.lock();
        let Some(stop) = stops.get_mut(&tid) else {
            return false;
        };
        stop.signo = Some(signo);
        stop.siginfo = Some(siginfo);
        true
    }

    /// Return the current ptrace stop signal, if any.
    pub fn ptrace_stop_signo(&self) -> Option<Signo> {
        let stops = self.ptrace.stops.lock();
        stops
            .values()
            .find_map(|stop| (!stop.reported).then_some(stop.signo).flatten())
            .or_else(|| stops.values().find_map(|stop| stop.signo))
    }

    pub fn claim_ptrace_stop(&self, tid: TidNumber) -> bool {
        !self.ptrace.stops.lock().contains_key(&tid)
    }

    /// Atomically observes the compact trap snapshot for one exact TID.
    ///
    /// Distinguishes an active stop (`Active`), a tracer-resumed stop whose
    /// record has not yet been consumed by the tracee (`Resuming`), and the
    /// absence of any stop record (`Absent`), without ever falling back to the
    /// thread-group leader or any sibling thread.
    pub(crate) fn ptrace_stop_trap_snapshot_for(&self, tid: TidNumber) -> PtraceStopSnapshot {
        self.ptrace.stop_trap_snapshot_for(tid)
    }

    /// Atomically captures the full register context and stop classification
    /// for one exact TID in a single `stops` lock acquisition.
    ///
    /// Callers perform architecture ABI conversion strictly outside the lock.
    pub(crate) fn ptrace_stop_regs_snapshot_for(
        &self,
        tid: TidNumber,
    ) -> PtraceStopObservation<PtraceStopRegsSnapshot> {
        self.ptrace.stop_regs_snapshot_for(tid)
    }

    /// Atomically observes the stop classification (`Signal` vs `Syscall`) for
    /// one exact TID.
    pub(crate) fn ptrace_stop_kind_for(
        &self,
        tid: TidNumber,
    ) -> PtraceStopObservation<PtraceStopKind> {
        self.ptrace.stop_kind_for(tid)
    }

    /// Atomically validates and commits a pure register and syscall-metadata
    /// update for one exact active ptrace stop under a single `stops` lock.
    ///
    /// User-memory copies must complete outside this call. When `expected` is
    /// `Some`, the commit additionally verifies stop identity and revision so
    /// stale updates from before a resume, same-TID re-stop, or concurrent edit
    /// are rejected without partial mutation.
    pub(crate) fn update_ptrace_stop_user_regs_for<E>(
        &self,
        tid: TidNumber,
        expected: Option<PtraceStopToken>,
        apply: impl FnOnce(&mut UserContext, &mut PtraceStopKind) -> Result<(), E>,
    ) -> Result<PtraceStopToken, PtraceStopUpdateError<E>> {
        self.ptrace.update_active_stop_regs(tid, expected, apply)
    }

    pub fn resume_ptrace_stop_with_signal_for(&self, tid: TidNumber, signo: u32) {
        if let Some(stop) = self.ptrace.stops.lock().get_mut(&tid) {
            self.ptrace.resume_signo.lock().insert(tid, signo);
            stop.signo = None;
            stop.siginfo = None;
            stop.kind = PtraceStopKind::Signal;
            stop.reported = false;
            stop.event = 0;
            stop.event_msg = PtraceEventMessage::Value(0);
            stop.revision = stop.revision.wrapping_add(1);
        }
        // Ptrace stop state is updated before waking waiters.
        unsafe { self.ptrace.stop_event.wake(IoEvents::IN) };
    }

    /// Consume the signal chosen by the tracer on resume.
    pub fn take_ptrace_resume_signo_for(&self, tid: TidNumber) -> Option<Signo> {
        let signo = self.ptrace.resume_signo.lock().remove(&tid).unwrap_or(0);
        Signo::from_repr(signo as u8)
    }

    pub fn set_ptrace_resume_signal_bypass_for(&self, tid: TidNumber, signo: Signo) {
        self.ptrace
            .resume_signal_bypass
            .lock()
            .insert(tid, signo as u32);
    }

    pub fn take_ptrace_resume_signal_bypass_for(&self, tid: TidNumber, signo: Signo) -> bool {
        let mut bypass = self.ptrace.resume_signal_bypass.lock();
        if bypass.get(&tid).copied() == Some(signo as u32) {
            bypass.remove(&tid);
            true
        } else {
            false
        }
    }

    pub fn take_ptrace_stop_user_context_for(&self, tid: TidNumber) -> Option<UserContext> {
        let uctx = {
            let mut stops = self.ptrace.stops.lock();
            let uctx = stops.remove(&tid).map(|stop| stop.uctx);
            if stops.is_empty() {
                self.ptrace.stops_present.store(false, Ordering::Release);
            }
            uctx
        };
        if uctx.is_some() && self.ptrace.selected_tid.load(Ordering::Acquire) == tid.get() {
            self.ptrace.selected_tid.store(0, Ordering::Release);
        }
        uctx
    }

    /// Cancel the current ptrace stop and discard its saved registers.
    pub fn clear_ptrace_stop(&self) {
        {
            let mut stops = self.ptrace.stops.lock();
            stops.clear();
            self.ptrace.stops_present.store(false, Ordering::Release);
        }
        self.ptrace.selected_tid.store(0, Ordering::Release);
        self.ptrace.resume_signo.lock().clear();
        self.ptrace.resume_signal_bypass.lock().clear();
        self.ptrace.pending_events.clear();
        self.ptrace.singlestep_tid.store(0, Ordering::Release);
        self.ptrace.syscall_trace.lock().clear();
        self.ptrace.ss_saved_insn.lock().clear();
        self.ptrace.stop_fp_data.lock().clear();
        // Ptrace stop state is cleared before waking waiters.
        unsafe { self.ptrace.stop_event.wake(IoEvents::IN) };
    }

    pub fn set_ptrace_exec_stop_pending(&self, former_tid: PidSnapshot) {
        *self.ptrace.exec_stop_pending.lock() = Some(former_tid);
    }

    pub fn take_ptrace_exec_stop_pending(&self) -> Option<PidSnapshot> {
        self.ptrace.exec_stop_pending.lock().take()
    }

    /// Returns the readiness source for ptrace-stop state changes.
    pub(crate) fn ptrace_stop_event(&self) -> &PollSet {
        &self.ptrace.stop_event
    }

    pub(crate) fn set_ptrace_attach_mode(&self, mode: PtraceAttachMode) {
        self.ptrace.attach_mode.store(mode as u8, Ordering::Release);
    }

    pub fn clear_ptrace_attached(&self) {
        self.set_ptrace_attach_mode(PtraceAttachMode::None);
    }

    pub(crate) fn ptrace_attach_mode(&self) -> PtraceAttachMode {
        match self.ptrace.attach_mode.load(Ordering::Acquire) {
            value if value == PtraceAttachMode::Attach as u8 => PtraceAttachMode::Attach,
            value if value == PtraceAttachMode::Seize as u8 => PtraceAttachMode::Seize,
            _ => PtraceAttachMode::None,
        }
    }

    pub fn is_ptrace_attached(&self) -> bool {
        self.ptrace_attach_mode() != PtraceAttachMode::None
    }

    pub fn is_ptrace_seized(&self) -> bool {
        self.ptrace_attach_mode() == PtraceAttachMode::Seize
    }

    pub fn set_ptrace_singlestep_for(&self, tid: TidNumber, val: bool) {
        self.ptrace
            .singlestep_tid
            .store(if val { tid.get() } else { 0 }, Ordering::Release);
    }

    pub fn is_ptrace_singlestep_for(&self, tid: TidNumber) -> bool {
        self.ptrace.singlestep_tid.load(Ordering::Acquire) == tid.get()
    }

    /// Returns whether any thread has a pending single-step setup.
    ///
    /// This is only a lock-free slow-path selector. The stored TID remains the
    /// source of truth and must be compared after resolving the current
    /// thread's root-namespace TID.
    pub fn has_ptrace_singlestep_work(&self) -> bool {
        self.ptrace.singlestep_tid.load(Ordering::Acquire) != 0
    }

    pub fn set_ptrace_syscall_trace_for(&self, tid: TidNumber, trace: bool) {
        self.set_ptrace_syscall_trace_state_for(
            tid,
            if trace {
                SyscallTraceState::Entry
            } else {
                SyscallTraceState::None
            },
        );
    }

    pub fn set_ptrace_syscall_trace_state_for(&self, tid: TidNumber, state: SyscallTraceState) {
        let mut traces = self.ptrace.syscall_trace.lock();
        if matches!(state, SyscallTraceState::None) {
            traces.remove(&tid);
        } else {
            traces.insert(tid, state);
        }
    }

    /// Returns the next syscall boundary at which `tid` must stop.
    pub fn ptrace_syscall_trace_state_for(&self, tid: TidNumber) -> SyscallTraceState {
        self.ptrace
            .syscall_trace
            .lock()
            .get(&tid)
            .copied()
            .unwrap_or_default()
    }

    /// Advances syscall tracing to the opposite boundary.
    pub fn advance_ptrace_syscall_trace_for(&self, tid: TidNumber) {
        let mut traces = self.ptrace.syscall_trace.lock();
        let next = match traces.get(&tid).copied() {
            Some(SyscallTraceState::Entry) => SyscallTraceState::Exit,
            Some(SyscallTraceState::Exit) | Some(SyscallTraceState::None) | None => {
                SyscallTraceState::Entry
            }
        };
        traces.insert(tid, next);
    }

    pub fn set_ptrace_options(&self, opts: usize) {
        self.ptrace.options.store(opts, Ordering::Release);
    }

    pub fn ptrace_options(&self) -> usize {
        self.ptrace.options.load(Ordering::Acquire)
    }

    pub fn ptrace_event_msg_for(&self, tid: TidNumber, view: &PidView) -> usize {
        self.ptrace
            .stops
            .lock()
            .get(&tid)
            .map_or(0, |stop| match &stop.event_msg {
                PtraceEventMessage::Value(value) => *value,
                PtraceEventMessage::Pid(snapshot) => view
                    .visible_snapshot_number(snapshot)
                    .map_or(0, |number| number.get() as usize),
            })
    }

    pub fn set_ptrace_pending_event(&self, tid: TidNumber, event: u32, msg: usize) {
        self.ptrace.pending_events.insert(
            tid,
            PtracePendingEvent {
                event,
                msg: PtraceEventMessage::Value(msg),
            },
        );
    }

    pub fn set_ptrace_pending_pid_event(&self, tid: TidNumber, event: u32, pid: PidSnapshot) {
        self.ptrace.pending_events.insert(
            tid,
            PtracePendingEvent {
                event,
                msg: PtraceEventMessage::Pid(pid),
            },
        );
    }

    pub fn has_ptrace_pending_event_for(&self, tid: TidNumber) -> bool {
        self.ptrace.has_pending_event_for(tid)
    }

    /// Returns whether `tid` has a syscall-produced ptrace event pending
    /// (e.g. `PTRACE_EVENT_CLONE`/`FORK`/`VFORK`/`VFORK_DONE`), excluding
    /// asynchronous `PTRACE_EVENT_STOP` requests delivered on return to user.
    pub fn has_ptrace_pending_syscall_event_for(&self, tid: TidNumber) -> bool {
        self.ptrace.has_pending_syscall_event_for(tid)
    }

    pub fn clear_ptrace_pending_events(&self) {
        self.ptrace.pending_events.clear();
    }

    /// Returns whether any thread has pending ptrace event work.
    ///
    /// A true result selects the per-TID map lookup; it does not imply that
    /// the current thread owns the event.
    pub fn has_ptrace_pending_event(&self) -> bool {
        self.ptrace.pending_events.present()
    }

    #[cfg(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "loongarch64"
    ))]
    pub fn set_ptrace_ss_saved_insn_for(&self, tid: TidNumber, saved: Option<(usize, usize)>) {
        let mut saved_insns = self.ptrace.ss_saved_insn.lock();
        if let Some(saved) = saved {
            saved_insns.insert(tid, saved);
        } else {
            saved_insns.remove(&tid);
        }
    }

    #[cfg(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "loongarch64"
    ))]
    pub fn take_ptrace_ss_saved_insn_for(&self, tid: TidNumber) -> Option<(usize, usize)> {
        self.ptrace.ss_saved_insn.lock().remove(&tid)
    }

    #[cfg(target_arch = "riscv64")]
    pub fn save_current_fp_for_ptrace(&self, tid: TidNumber) {
        let mut fp = ax_cpu::registers::FpState::default();
        fp.save();
        fp.fs = riscv::register::sstatus::read().fs();
        self.ptrace.stop_fp_data.lock().insert(
            tid,
            PtraceStopFpData {
                regs: fp.fp,
                fcsr: fp.fcsr,
            },
        );
    }

    #[cfg(target_arch = "aarch64")]
    pub fn save_current_fp_for_ptrace(&self, tid: TidNumber) {
        let mut fp = ax_cpu::registers::FpState::default();
        fp.save();
        self.ptrace.stop_fp_data.lock().insert(
            tid,
            PtraceStopFpData {
                regs: fp.regs,
                fpcr: fp.fpcr,
                fpsr: fp.fpsr,
            },
        );
    }

    #[cfg(target_arch = "loongarch64")]
    pub fn save_current_fp_for_ptrace(&self, tid: TidNumber) {
        let mut fp = ax_cpu::registers::FpuState::default();
        fp.save();
        self.ptrace.stop_fp_data.lock().insert(
            tid,
            PtraceStopFpData {
                regs: fp.fp,
                fp_high: fp.fp_high,
                fp_lasx_hi0: fp.fp_lasx_hi0,
                fp_lasx_hi1: fp.fp_lasx_hi1,
                fcc: fp.fcc,
                fcsr: fp.fcsr,
            },
        );
    }

    #[cfg(not(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "loongarch64",
        target_arch = "x86_64"
    )))]
    pub fn save_current_fp_for_ptrace(&self, _tid: TidNumber) {}

    #[cfg(target_arch = "x86_64")]
    pub fn save_current_fp_for_ptrace(&self, tid: TidNumber) {
        let state = ax_runtime::thread::capture_current_user_fp_state()
            .expect("ptrace stop must snapshot FPU state from ordinary current task context");
        self.ptrace
            .stop_fp_data
            .lock()
            .insert(tid, PtraceStopFpData(state));
    }

    #[cfg(target_arch = "riscv64")]
    pub fn restore_current_fp_for_ptrace(&self, tid: TidNumber, uctx: &mut UserContext) {
        let Some(fp) = self.ptrace.stop_fp_data.lock().remove(&tid) else {
            return;
        };

        let fp_state = ax_cpu::registers::FpState {
            fp: fp.regs,
            fcsr: fp.fcsr,
            fs: riscv::register::sstatus::FS::Dirty,
        };

        unsafe {
            riscv::register::sstatus::set_fs(riscv::register::sstatus::FS::Dirty);
        }
        fp_state.restore();
        uctx.sstatus.set_fs(riscv::register::sstatus::FS::Dirty);
    }

    #[cfg(target_arch = "aarch64")]
    pub fn restore_current_fp_for_ptrace(&self, tid: TidNumber, _uctx: &mut UserContext) {
        let Some(fp) = self.ptrace.stop_fp_data.lock().remove(&tid) else {
            return;
        };

        let fp_state = ax_cpu::registers::FpState {
            regs: fp.regs,
            fpcr: fp.fpcr,
            fpsr: fp.fpsr,
        };

        fp_state.restore();
    }

    #[cfg(target_arch = "loongarch64")]
    pub fn restore_current_fp_for_ptrace(&self, tid: TidNumber, _uctx: &mut UserContext) {
        let Some(fp) = self.ptrace.stop_fp_data.lock().remove(&tid) else {
            return;
        };

        let fp_state = ax_cpu::registers::FpuState {
            fp: fp.regs,
            fp_high: fp.fp_high,
            fp_lasx_hi0: fp.fp_lasx_hi0,
            fp_lasx_hi1: fp.fp_lasx_hi1,
            fcc: fp.fcc,
            fcsr: fp.fcsr,
        };

        fp_state.restore();
    }

    #[cfg(not(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "loongarch64",
        target_arch = "x86_64"
    )))]
    pub fn restore_current_fp_for_ptrace(&self, _tid: TidNumber, _uctx: &mut UserContext) {}

    #[cfg(target_arch = "x86_64")]
    pub fn restore_current_fp_for_ptrace(&self, tid: TidNumber, _uctx: &mut UserContext) {
        let Some(PtraceStopFpData(state)) = self.ptrace.stop_fp_data.lock().remove(&tid) else {
            return;
        };
        ax_runtime::thread::replace_current_user_fp_state(state)
            .expect("ptrace resume must restore FPU state in ordinary current task context");
    }

    pub fn ptrace_stop_fp_data_for(&self, tid: TidNumber) -> Option<PtraceStopFpData> {
        self.ptrace.stop_fp_data.lock().get(&tid).copied()
    }

    pub fn set_ptrace_stop_fp_data_for(&self, tid: TidNumber, data: PtraceStopFpData) -> bool {
        self.ptrace.stop_fp_data.lock().insert(tid, data).is_some()
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::{ProcessPtraceState, PtraceAccessMode, ptrace_may_access_creds};
    use crate::{sync::Mutex, task::Cred};

    #[test]
    fn ptrace_heap_registries_use_sleepable_pi_locks() {
        fn assert_pi_mutex<T>(_: &Mutex<T>) {}
        fn assert_ptrace_lock_types(state: &ProcessPtraceState) {
            assert_pi_mutex(&state.stops);
            assert_pi_mutex(&state.resume_signo);
            assert_pi_mutex(&state.resume_signal_bypass);
            assert_pi_mutex(&state.syscall_trace);
            assert_pi_mutex(&state.pending_events.events);
            assert_pi_mutex(&state.ss_saved_insn);
            assert_pi_mutex(&state.stop_fp_data);
        }

        let _ = assert_ptrace_lock_types as fn(&ProcessPtraceState);
    }

    #[test]
    fn inactive_syscall_gate_does_not_resolve_tid() {
        let state = ProcessPtraceState::new();
        assert!(
            state
                .syscall_trace_if_active(|| panic!("inactive ptrace work resolved a tid"))
                .is_none()
        );
    }

    fn unprivileged_cred(uid: u32, gid: u32) -> Cred {
        let mut cred = Cred::root();
        cred.uid = uid;
        cred.euid = uid;
        cred.suid = uid;
        cred.fsuid = uid;
        cred.gid = gid;
        cred.egid = gid;
        cred.sgid = gid;
        cred.fsgid = gid;
        cred.cap_permitted = 0;
        cred.cap_effective = 0;
        cred.cap_inheritable = 0;
        cred
    }

    #[test]
    fn ptrace_access_policy_enforces_dumpable_uids_caps_and_cred_source() {
        let root = Cred::root();
        let user_a = unprivileged_cred(1000, 1000);
        let user_b = unprivileged_cred(1001, 1001);

        // Same UID/GID + dumpable == 1 succeeds without CAP_SYS_PTRACE.
        assert!(ptrace_may_access_creds(
            &user_a,
            &user_a,
            true,
            false,
            1,
            PtraceAccessMode::AttachFs,
        ));
        // Same UID/GID + dumpable == 0 fails without CAP_SYS_PTRACE, succeeds with it.
        assert!(!ptrace_may_access_creds(
            &user_a,
            &user_a,
            true,
            false,
            0,
            PtraceAccessMode::AttachFs,
        ));
        assert!(ptrace_may_access_creds(
            &root,
            &user_a,
            true,
            true,
            0,
            PtraceAccessMode::AttachFs,
        ));
        // Cross-UID fails for unprivileged caller.
        assert!(!ptrace_may_access_creds(
            &user_b,
            &user_a,
            true,
            false,
            1,
            PtraceAccessMode::ReadFs,
        ));
        // FsCreds checks fsuid/fsgid while RealCreds checks real uid/gid.
        let mut split_cred = unprivileged_cred(1000, 1000);
        split_cred.fsuid = 1001;
        split_cred.fsgid = 1001;
        assert!(!ptrace_may_access_creds(
            &split_cred,
            &user_a,
            true,
            false,
            1,
            PtraceAccessMode::AttachFs,
        ));
        assert!(ptrace_may_access_creds(
            &split_cred,
            &user_a,
            true,
            false,
            1,
            PtraceAccessMode::AttachReal,
        ));
        // Foreign userns without CAP_SYS_PTRACE over target's userns is denied; with it, allowed.
        assert!(!ptrace_may_access_creds(
            &root,
            &user_a,
            false,
            false,
            1,
            PtraceAccessMode::AttachFs,
        ));
        assert!(ptrace_may_access_creds(
            &root,
            &user_a,
            false,
            true,
            1,
            PtraceAccessMode::AttachFs,
        ));
        // Target holding permitted capabilities missing from caller is denied.
        let mut privileged_target = unprivileged_cred(1000, 1000);
        privileged_target.cap_permitted = 1 << 12; // CAP_NET_ADMIN
        assert!(!ptrace_may_access_creds(
            &user_a,
            &privileged_target,
            true,
            false,
            1,
            PtraceAccessMode::AttachFs,
        ));
    }

    #[test]
    fn inactive_pending_event_gates_are_lock_free() {
        use crate::task::TidNumber;

        let state = ProcessPtraceState::new();
        let tid = TidNumber::try_from(7).unwrap();
        // Taking `pending_events.events` panics without an initialized ax-task
        // runtime, so these assertions prove both inactive gates stay lock-free.
        assert!(!state.pending_events.present());
        assert!(!state.has_pending_event_for(tid));
        assert!(!state.has_pending_syscall_event_for(tid));
    }
}

#[cfg(all(test, axtest))]
mod axtests {
    use ax_runtime::hal::cpu::user::UserContext;
    use starry_signal::Signo;

    use super::{
        ProcessPtraceState, PtraceStopKind, PtraceStopObservation, PtraceStopSnapshot,
        PtraceStopUpdateError, PtraceSyscallPhase,
    };
    use crate::task::TidNumber;

    #[axtest::axtest]
    fn syscall_stop_is_fully_classified_when_published() {
        let state = ProcessPtraceState::new();
        let tid = TidNumber::try_from(1).unwrap();
        let uctx = UserContext::new(0, 0.into(), 0);

        state.publish_stop(
            tid,
            Signo::SIGTRAP,
            &uctx,
            PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 39, 0x1234),
        );

        let PtraceStopObservation::Active(snap) = state.stop_regs_snapshot_for(tid) else {
            panic!("expected active syscall stop snapshot");
        };
        assert_eq!(
            snap.kind,
            PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 39, 0x1234)
        );
    }

    #[axtest::axtest]
    fn ptrace_stop_lifecycle_and_same_tid_restop_reject_stale_writeback() {
        let state = ProcessPtraceState::new();
        let tid = TidNumber::try_from(20).unwrap();
        let sibling = TidNumber::try_from(21).unwrap();

        // Stop A: syscall entry stop for syscall 57 with distinct SP/PC/args.
        let mut uctx_a = UserContext::new(0x401000, 0x7000_1000usize.into(), 0);
        uctx_a.set_sysno(57);
        uctx_a.set_arg0(0xaaaa);
        uctx_a.set_arg1(0x1111);
        let kind_a = PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 57, 0xaaaa);
        state.publish_stop(tid, Signo::SIGTRAP, &uctx_a, kind_a);

        // Exact TID isolation: sibling must stay Absent on both projections.
        assert!(matches!(
            state.stop_trap_snapshot_for(sibling),
            PtraceStopObservation::Absent
        ));
        assert!(matches!(
            state.stop_regs_snapshot_for(sibling),
            PtraceStopObservation::Absent
        ));

        let PtraceStopObservation::Active(snap_a) = state.stop_regs_snapshot_for(tid) else {
            panic!("expected Active stop A");
        };
        assert_eq!(snap_a.kind, kind_a);
        assert_eq!(snap_a.uctx.ip(), 0x401000);
        assert_eq!(snap_a.uctx.sp(), 0x7000_1000);

        // Active -> Resuming -> Absent on both projections; write-back rejected while Resuming/Absent.
        state.stops.lock().get_mut(&tid).unwrap().signo = None;
        assert_eq!(
            state.stop_trap_snapshot_for(tid),
            PtraceStopObservation::Resuming
        );
        assert!(matches!(
            state.stop_regs_snapshot_for(tid),
            PtraceStopObservation::Resuming
        ));
        assert_eq!(
            state.update_active_stop_regs::<()>(tid, Some(snap_a.token), |_, _| Ok(())),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert_eq!(
            state.update_active_stop_regs::<()>(tid, None, |_, _| Ok(())),
            Err(PtraceStopUpdateError::NotActive)
        );

        state.stops.lock().remove(&tid);
        assert_eq!(
            state.stop_trap_snapshot_for(tid),
            PtraceStopObservation::Absent
        );
        assert!(matches!(
            state.stop_regs_snapshot_for(tid),
            PtraceStopObservation::Absent
        ));

        // Same-TID re-stop B: distinct syscall 63, SP/PC, args, and stop_id.
        let mut uctx_b = UserContext::new(0x402000, 0x7000_2000usize.into(), 0);
        uctx_b.set_sysno(63);
        uctx_b.set_arg0(0xbbbb);
        uctx_b.set_arg1(0x2222);
        let kind_b = PtraceStopKind::syscall(PtraceSyscallPhase::Exit, 63, 0xbbbb);
        state.publish_stop(tid, Signo::SIGTRAP, &uctx_b, kind_b);

        let PtraceStopObservation::Active(snap_b) = state.stop_regs_snapshot_for(tid) else {
            panic!("expected Active stop B");
        };
        assert_ne!(snap_b.token, snap_a.token);
        assert_eq!(snap_b.kind, kind_b);
        assert_eq!(snap_b.uctx.ip(), 0x402000);
        assert_eq!(snap_b.uctx.sp(), 0x7000_2000);

        // Stale write-back carrying stop A's token MUST fail and leave stop B completely intact.
        assert_eq!(
            state.update_active_stop_regs::<()>(tid, Some(snap_a.token), |uctx, kind| {
                *uctx = uctx_a;
                *kind = kind_a;
                Ok(())
            }),
            Err(PtraceStopUpdateError::StaleStop)
        );
        let PtraceStopObservation::Active(after_stale) = state.stop_regs_snapshot_for(tid) else {
            panic!("stop B must remain Active after stale write rejection");
        };
        assert_eq!(after_stale.kind, kind_b);
        assert_eq!(after_stale.uctx.ip(), 0x402000);
        assert_eq!(after_stale.uctx.arg0(), 0xbbbb);

        // Validation failure inside update_active_stop_regs must perform ZERO partial commit.
        assert_eq!(
            state.update_active_stop_regs(tid, Some(snap_b.token), |uctx, kind| {
                uctx.set_arg0(0xdead);
                *kind = PtraceStopKind::Signal;
                Err(42u32)
            }),
            Err(PtraceStopUpdateError::Invalid(42u32))
        );
        let PtraceStopObservation::Active(after_invalid) = state.stop_regs_snapshot_for(tid) else {
            panic!("stop B must remain Active after invalid write rejection");
        };
        assert_eq!(after_invalid.token, snap_b.token);
        assert_eq!(after_invalid.kind, kind_b);
        assert_eq!(after_invalid.uctx.arg0(), 0xbbbb);

        // Valid write-back advances revision so a concurrent retry with snap_b.token is rejected.
        let new_token = state
            .update_active_stop_regs::<()>(tid, Some(snap_b.token), |uctx, _| {
                uctx.set_retval(0x4242);
                Ok(())
            })
            .unwrap();
        assert_ne!(new_token, snap_b.token);
        assert_eq!(
            state.update_active_stop_regs::<()>(tid, Some(snap_b.token), |uctx, _| {
                uctx.set_retval(0x9999);
                Ok(())
            }),
            Err(PtraceStopUpdateError::StaleStop)
        );
        let PtraceStopObservation::Active(final_b) = state.stop_regs_snapshot_for(tid) else {
            panic!("stop B must remain Active after valid update");
        };
        assert_eq!(final_b.token, new_token);
        assert_eq!(final_b.uctx.retval(), 0x4242);
        assert_eq!(final_b.kind, kind_b);
    }

    #[axtest::axtest]
    fn ptrace_stop_trap_snapshot_uses_exact_tid_and_preserves_orig_syscall() {
        let state = ProcessPtraceState::new();
        let leader = TidNumber::try_from(10).unwrap();
        let worker = TidNumber::try_from(11).unwrap();

        // Untraced fast path: before any stop is recorded, `stops_present` is false.
        assert!(!state.stops_present.load(core::sync::atomic::Ordering::Acquire));
        assert_eq!(
            state.stop_trap_snapshot_for(leader),
            PtraceStopSnapshot::Absent
        );

        // 1. Entry stop: nr and arg0 come from pre-execution values and update on SETREGSET.
        let mut entry_uctx = UserContext::new(0x401000, 0x7000_1000usize.into(), 0);
        entry_uctx.set_sysno(57);
        entry_uctx.set_arg0(0x1111);
        entry_uctx.set_arg1(0x2222);
        state.publish_stop(
            leader,
            Signo::SIGTRAP,
            &entry_uctx,
            PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 57, 0x1111),
        );

        // Sibling TID must never fall back to leader's stop record.
        assert_eq!(
            state.stop_trap_snapshot_for(worker),
            PtraceStopSnapshot::Absent
        );

        let PtraceStopSnapshot::Active(entry_snap) = state.stop_trap_snapshot_for(leader) else {
            panic!("expected active entry stop snapshot");
        };
        assert_eq!(entry_snap.sp, 0x7000_1000);
        assert_eq!(entry_snap.pc, 0x401000);
        assert_eq!(entry_snap.syscall.map(|(nr, args)| (nr, args[0], args[1])), Some((57, 0x1111, 0x2222)));

        // Simulate entry SETREGSET changing arg0 and syscall number under stops lock.
        {
            let mut stops = state.stops.lock();
            let stop = stops.get_mut(&leader).unwrap();
            stop.uctx.set_sysno(58);
            stop.uctx.set_arg0(0x3333);
            if let PtraceStopKind::Syscall {
                phase: PtraceSyscallPhase::Entry,
                number,
                original_arg0,
            } = &mut stop.kind
            {
                *number = 58;
                *original_arg0 = stop.uctx.arg0();
            }
        }
        let PtraceStopSnapshot::Active(patched_entry) = state.stop_trap_snapshot_for(leader) else {
            panic!("expected active patched entry stop snapshot");
        };
        assert_eq!(
            patched_entry.syscall.map(|(nr, args)| (nr, args[0])),
            Some((58, 0x3333))
        );

        // 2. Exit stop: retval overwrites return register (rax on x86_64, x0/a0 on
        // aarch64/riscv64/loongarch64). Both syscall number AND original arg0 must remain
        // preserved even if a tracer rewrites the return register at the exit stop.
        let mut exit_uctx = UserContext::new(0x401004, 0x7000_1000usize.into(), 0);
        exit_uctx.set_sysno(58);
        exit_uctx.set_arg0(0x3333);
        exit_uctx.set_arg1(0x2222);
        exit_uctx.set_retval((-9isize) as usize);
        state.publish_stop(
            leader,
            Signo::SIGTRAP,
            &exit_uctx,
            PtraceStopKind::syscall(PtraceSyscallPhase::Exit, 58, 0x3333),
        );

        let PtraceStopSnapshot::Active(exit_snap) = state.stop_trap_snapshot_for(leader) else {
            panic!("expected active exit stop snapshot");
        };
        assert_eq!(exit_snap.sp, 0x7000_1000);
        assert_eq!(exit_snap.pc, 0x401004);
        assert_eq!(
            exit_snap.syscall.map(|(nr, args)| (nr, args[0], args[1])),
            Some((58, 0x3333, 0x2222))
        );

        // Modifying retval at exit stop must NOT clobber preserved original_arg0 on
        // overlapping architectures (and leaves rdi intact on x86_64).
        {
            let mut stops = state.stops.lock();
            let stop = stops.get_mut(&leader).unwrap();
            stop.uctx.set_retval(0x4242);
        }
        let PtraceStopSnapshot::Active(exit_after_set) = state.stop_trap_snapshot_for(leader) else {
            panic!("expected active exit stop after retval update");
        };
        assert_eq!(
            exit_after_set.syscall.map(|(nr, args)| (nr, args[0])),
            Some((58, 0x3333))
        );

        // 3. Signal stop reports `-1` (`syscall == None`) with the stop's SP/PC.
        let sig_uctx = UserContext::new(0x402000, 0x7000_2000usize.into(), 0);
        state.publish_stop(worker, Signo::SIGSTOP, &sig_uctx, PtraceStopKind::Signal);
        let PtraceStopSnapshot::Active(sig_snap) = state.stop_trap_snapshot_for(worker) else {
            panic!("expected active signal stop snapshot");
        };
        assert_eq!(sig_snap.syscall, None);
        assert_eq!(sig_snap.sp, 0x7000_2000);
        assert_eq!(sig_snap.pc, 0x402000);

        // 4. Resume handoff: once tracer clears `signo`, state MUST be `Resuming` (never
        // `Absent`, so procfs reports `running` instead of falling back to a stale trap)
        // until the tracee removes the stop record.
        state.stops.lock().get_mut(&leader).unwrap().signo = None;
        assert_eq!(
            state.stop_trap_snapshot_for(leader),
            PtraceStopSnapshot::Resuming
        );
        state.stops.lock().remove(&leader);
        assert_eq!(
            state.stop_trap_snapshot_for(leader),
            PtraceStopSnapshot::Absent
        );
    }

    #[axtest::axtest]
    fn inactive_ptrace_syscall_gate_is_lock_free() {
        assert!(super::inactive_ptrace_syscall_gate_is_lock_free_for_test());
    }

    #[axtest::axtest]
    fn inactive_ptrace_pending_event_gate_is_nonblocking() {
        assert!(super::inactive_ptrace_pending_event_gate_is_nonblocking_for_test());
    }

    #[axtest::axtest]
    fn syscall_stop_preserves_async_ptrace_event_stop() {
        use super::{PtraceEventMessage, PtracePendingEvent};
        use crate::syscall::ptrace::{PTRACE_EVENT_CLONE, PTRACE_EVENT_STOP};

        let state = ProcessPtraceState::new();
        let tid = TidNumber::try_from(12).unwrap();
        let other_tid = TidNumber::try_from(13).unwrap();
        let uctx = UserContext::new(0x401000, 0x7000_1000usize.into(), 0);

        state.pending_events.insert(
            tid,
            PtracePendingEvent {
                event: PTRACE_EVENT_STOP,
                msg: PtraceEventMessage::Value(0),
            },
        );
        assert!(state.has_pending_event_for(tid));
        assert!(!state.has_pending_syscall_event_for(tid));
        assert!(!state.has_pending_event_for(other_tid));

        // Syscall entry/exit stops must not steal an asynchronous PTRACE_EVENT_STOP.
        state.publish_stop(
            tid,
            Signo::SIGTRAP,
            &uctx,
            PtraceStopKind::syscall(PtraceSyscallPhase::Exit, 0, 0),
        );
        assert_eq!(state.stops.lock().get(&tid).unwrap().event, 0);
        assert!(state.has_pending_event_for(tid));

        // Event/signal stop on the user-return path consumes PTRACE_EVENT_STOP.
        state.publish_stop(tid, Signo::SIGTRAP, &uctx, PtraceStopKind::Signal);
        assert_eq!(
            state.stops.lock().get(&tid).unwrap().event,
            PTRACE_EVENT_STOP
        );
        assert!(!state.has_pending_event_for(tid));

        // Syscall-produced ptrace events (e.g. PTRACE_EVENT_CLONE) remain
        // classified as syscall events and clear cleanly on detach.
        state.pending_events.insert(
            tid,
            PtracePendingEvent {
                event: PTRACE_EVENT_CLONE,
                msg: PtraceEventMessage::Value(42),
            },
        );
        assert!(state.has_pending_event_for(tid));
        assert!(state.has_pending_syscall_event_for(tid));

        state.pending_events.clear();
        assert!(!state.pending_events.present());
        assert!(!state.has_pending_event_for(tid));
        assert!(!state.has_pending_syscall_event_for(tid));
    }
}
