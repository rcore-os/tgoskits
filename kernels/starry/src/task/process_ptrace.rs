//! Ptrace ownership, stop records, and architecture register snapshots.

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use ax_cpu::user::UserContext;
use ax_std::os::arceos::task::sync::WaitQueue;

use super::{
    Cred, PidIdentity, PidIdentityId, PidSnapshot, PidView, ProcessData, SyscallTrapInfo,
    TidNumber, UserTaskRef, thread::UserTrapSnapshot,
};
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
use ax_memory_addr::VirtAddr;
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
use crate::mm::{AddressSpaceId, MappingId};
use crate::{
    signal::{SignalInfo, Signo},
    sync::Mutex,
};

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

/// Opaque token identifying one installed ptrace relation instance for a thread.
///
/// Re-attaching the same TID allocates a fresh token so stale stop publishers,
/// stale waiters, or stale cleanup paths from a prior detached or exited tracer
/// cannot affect the new relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PtraceRelationToken(u64);

/// Outcome of atomically committing a ptrace stop under `traced_threads -> stops`.
pub(crate) enum PtraceStopCommit {
    /// The stop was published for the expected relation; notify this tracer
    /// after releasing all ptrace locks.
    Committed(Arc<PidIdentity>),
    /// Another stop record still occupies this TID's slot; wait and retry.
    Busy,
    /// The relation was detached, exited, or replaced before commit; abort
    /// without publishing a stop, consuming pending events, or storing FP data.
    Aborted,
}

/// Outcome of inspecting a newly started thread's inherited initial ptrace stop
/// in a single `traced_threads -> stops` critical section.
pub(crate) enum InitialPtraceStop {
    /// No initial stop record needs handling for this thread.
    None,
    /// The initial stop is still active (`signo == Some(_)`) for this thread's
    /// current relation; notify `tracer` and wait on `relation_id`.
    Stopped {
        relation_id: PtraceRelationToken,
        signo: Signo,
        tracer: Arc<PidIdentity>,
    },
    /// The tracer already resumed or detached the initial stop
    /// (`signo == None`) before this thread first ran; consume and restore the
    /// saved context for `relation_id` so register edits take effect and the
    /// stop slot is cleared before the first syscall.
    Resumed { relation_id: PtraceRelationToken },
}

/// Mode for resuming one stopped tracee thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtraceResumeMode {
    Cont,
    Singlestep,
    Syscall,
}

struct PtraceStopPayload<'a> {
    relation_id: PtraceRelationToken,
    signo: Signo,
    uctx: &'a UserContext,
    kind: PtraceStopKind,
    fp_data: Option<PtraceStopFpData>,
}

struct PtraceStopRecord {
    stop_id: u64,
    relation_id: PtraceRelationToken,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PtraceStopToken {
    stop_id: u64,
    revision: u64,
}

/// Combined relation and stop-instance token captured during an authorized
/// active-stop check under `traced_threads -> stops`.
///
/// Cross-lock operations pass this token back on commit so a stale call from
/// before a resume, same-TID re-stop, detach/re-attach, or concurrent edit
/// cannot read or mutate a newer stop record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PtraceVerifiedStopToken {
    relation: PtraceRelationToken,
    stop: PtraceStopToken,
}

/// Full register context and stop classification captured in one
/// `traced_threads -> stops` critical section.
#[derive(Clone, Copy)]
pub(crate) struct PtraceStopRegsSnapshot {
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
        relation_id: PtraceRelationToken,
        signo: Signo,
        uctx: &UserContext,
        kind: PtraceStopKind,
        pending_event: Option<PtracePendingEvent>,
    ) -> Self {
        Self {
            stop_id,
            relation_id,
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

    #[cfg(axtest)]
    fn is_empty(&self) -> bool {
        if !self.present() {
            return true;
        }
        self.events.lock().is_empty()
    }

    #[inline]
    fn present(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }
}

/// Mutually exclusive per-thread resume tracing mode owned by one
/// [`PtraceThreadRelation`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PtraceThreadTraceMode {
    #[default]
    None,
    Syscall(SyscallTraceState),
    Singlestep,
}

/// Authorized ptrace relationship bound to one exact thread [`PidIdentity`].
#[derive(Clone)]
pub(crate) struct PtraceThreadRelation {
    relation_id: PtraceRelationToken,
    identity: Arc<PidIdentity>,
    tracer: Arc<PidIdentity>,
    mode: PtraceAttachMode,
    traceme: bool,
    options: usize,
    trace_mode: PtraceThreadTraceMode,
}

/// Stable MM mapping identity for a software single-step breakpoint slot.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtraceSinglestepMappingId {
    pub(crate) space_id: AddressSpaceId,
    pub(crate) mapping_id: MappingId,
    pub(crate) source_offset: usize,
}

/// Lifecycle state of a planted software single-step breakpoint record.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtraceSinglestepState {
    /// Software breakpoint is currently planted at `addr` in `mapping`.
    Armed,
    /// Original instruction has already been written back at `addr` in
    /// `mapping`; only instruction-cache synchronization still needs retry.
    SyncPending,
}

/// Per-thread software single-step breakpoint occupancy record.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtraceSinglestepBreakpoint {
    pub(crate) addr: usize,
    pub(crate) orig_insn: usize,
    pub(crate) mapping: PtraceSinglestepMappingId,
    pub(crate) state: PtraceSinglestepState,
}

/// Lazily mapped 4 KiB user-RX page holding 16-byte out-of-line step slots
/// (`[orig_insn, break_insn]`) for stepping a thread past another thread's
/// active temporary software single-step breakpoint.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtraceXolPage {
    pub(crate) space_id: AddressSpaceId,
    pub(crate) mapping_id: MappingId,
    pub(crate) base: VirtAddr,
    pub(crate) used_slots: [u64; 4],
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl PtraceXolPage {
    pub(crate) const SLOT_SIZE: usize = 16;

    pub(crate) fn alloc_slot(&mut self) -> Option<(usize, VirtAddr)> {
        for (word_idx, word) in self.used_slots.iter_mut().enumerate() {
            if *word != u64::MAX {
                let bit = (!*word).trailing_zeros() as usize;
                *word |= 1u64 << bit;
                let slot_index = word_idx * 64 + bit;
                let va = VirtAddr::from_usize(self.base.as_usize() + slot_index * Self::SLOT_SIZE);
                return Some((slot_index, va));
            }
        }
        None
    }

    pub(crate) fn free_slot(&mut self, slot_index: usize) {
        let word_idx = slot_index / 64;
        let bit = slot_index % 64;
        if let Some(word) = self.used_slots.get_mut(word_idx) {
            *word &= !(1u64 << bit);
        }
    }
}

/// Active per-thread out-of-line execution state across one `uctx.enter()`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtraceXolStep {
    pub(crate) space_id: AddressSpaceId,
    pub(crate) slot_index: usize,
    pub(crate) slot_va: VirtAddr,
    pub(crate) trap_va: VirtAddr,
    pub(crate) orig_pc: usize,
    pub(crate) return_pc: usize,
    pub(crate) stop_after_step: bool,
}

/// Per-process software single-step breakpoint table and XOL step state,
/// serialized under the single existing `ss_saved_insn` leaf mutex (`aspace ->
/// ss_saved_insn`).
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) struct PtraceSinglestepTable {
    pub(crate) breakpoints: BTreeMap<TidNumber, PtraceSinglestepBreakpoint>,
    pub(crate) xol_page: Option<PtraceXolPage>,
    pub(crate) xol_steps: BTreeMap<TidNumber, PtraceXolStep>,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl PtraceSinglestepTable {
    fn new() -> Self {
        Self {
            breakpoints: BTreeMap::new(),
            xol_page: None,
            xol_steps: BTreeMap::new(),
        }
    }

    pub(crate) fn release_xol_step(&mut self, tid: TidNumber) -> Option<PtraceXolStep> {
        let step = self.xol_steps.remove(&tid)?;
        if let Some(page) = self.xol_page.as_mut()
            && page.space_id == step.space_id
        {
            page.free_slot(step.slot_index);
        }
        Some(step)
    }
}

/// Ptrace state owned by one process generation.
///
/// Strict lock order across all methods:
/// `traced_threads` -> `stops` -> leaf per-TID maps (`resume_signo`,
/// `resume_signal_bypass`, `pending_events`, `ss_saved_insn`,
/// `stop_fp_data`). Software single-step breakpoint acquisition and release
/// lock `aspace` -> `ss_saved_insn` and never acquire `aspace` while holding
/// `traced_threads` or `stops`. All wakes, signals, notifications, and
/// blocking waits run strictly after releasing every lock.
pub(super) struct ProcessPtraceState {
    /// Lock-free fast-path gate indicating whether any thread in this process
    /// currently belongs to an authorized ptrace relationship.
    traced_present: AtomicBool,
    /// Lock-free fast-path gate indicating whether any thread in this process
    /// currently has `PtraceThreadTraceMode::Singlestep` armed.
    singlestep_present: AtomicBool,
    /// Lock-free fast-path gate indicating whether any thread in this process
    /// currently has `PtraceThreadTraceMode::Syscall(_)` armed.
    syscall_trace_present: AtomicBool,
    traced_threads: Mutex<BTreeMap<TidNumber, PtraceThreadRelation>>,
    next_relation_id: AtomicU64,
    stops_present: AtomicBool,
    stops: Mutex<BTreeMap<TidNumber, PtraceStopRecord>>,
    next_stop_id: AtomicU64,
    selected_tid: AtomicU32,
    stop_event: WaitQueue,
    resume_signo: Mutex<BTreeMap<TidNumber, u32>>,
    resume_signal_bypass: Mutex<BTreeMap<TidNumber, u32>>,
    exec_stop_pending: Mutex<Option<PidSnapshot>>,
    pending_events: PtracePendingEvents,
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    ss_saved_insn_present: AtomicBool,
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    xol_steps_present: AtomicBool,
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    ss_saved_insn: Mutex<PtraceSinglestepTable>,
    stop_fp_data: Mutex<BTreeMap<TidNumber, PtraceStopFpData>>,
}

impl ProcessPtraceState {
    pub(super) fn new() -> Self {
        Self {
            traced_present: AtomicBool::new(false),
            singlestep_present: AtomicBool::new(false),
            syscall_trace_present: AtomicBool::new(false),
            traced_threads: Mutex::new(BTreeMap::new()),
            next_relation_id: AtomicU64::new(1),
            stops_present: AtomicBool::new(false),
            stops: Mutex::new(BTreeMap::new()),
            next_stop_id: AtomicU64::new(1),
            selected_tid: AtomicU32::new(0),
            stop_event: WaitQueue::new(),
            resume_signo: Mutex::new(BTreeMap::new()),
            resume_signal_bypass: Mutex::new(BTreeMap::new()),
            exec_stop_pending: Mutex::new(None),
            pending_events: PtracePendingEvents::new(),
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            ss_saved_insn_present: AtomicBool::new(false),
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            xol_steps_present: AtomicBool::new(false),
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            ss_saved_insn: Mutex::new(PtraceSinglestepTable::new()),
            stop_fp_data: Mutex::new(BTreeMap::new()),
        }
    }

    fn alloc_relation_token(&self) -> PtraceRelationToken {
        PtraceRelationToken(self.next_relation_id.fetch_add(1, Ordering::Relaxed))
    }

    fn sync_trace_gates_locked(&self, traced: &BTreeMap<TidNumber, PtraceThreadRelation>) {
        let mut any_singlestep = false;
        let mut any_syscall = false;
        for rel in traced.values() {
            match rel.trace_mode {
                PtraceThreadTraceMode::Singlestep => any_singlestep = true,
                PtraceThreadTraceMode::Syscall(state) if state != SyscallTraceState::None => {
                    any_syscall = true;
                }
                PtraceThreadTraceMode::None | PtraceThreadTraceMode::Syscall(_) => {}
            }
        }
        self.traced_present
            .store(!traced.is_empty(), Ordering::Release);
        self.singlestep_present
            .store(any_singlestep, Ordering::Release);
        self.syscall_trace_present
            .store(any_syscall, Ordering::Release);
    }

    fn clear_tid_runtime_state(&self, tid: TidNumber) -> bool {
        let removed_stop = {
            let mut stops = self.stops.lock();
            let removed = stops.remove(&tid).is_some();
            if stops.is_empty() {
                self.stops_present.store(false, Ordering::Release);
            }
            removed
        };
        if removed_stop {
            let _ = self.selected_tid.compare_exchange(
                tid.get(),
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.resume_signo.lock().remove(&tid);
        self.resume_signal_bypass.lock().remove(&tid);
        self.pending_events.remove(tid);
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        if self.xol_steps_present.load(Ordering::Acquire) {
            let mut table = self.ss_saved_insn.lock();
            let _ = table.release_xol_step(tid);
            self.xol_steps_present
                .store(!table.xol_steps.is_empty(), Ordering::Release);
        }
        self.stop_fp_data.lock().remove(&tid);
        removed_stop
    }

    fn rename_tid_runtime_state(&self, old_tid: TidNumber, new_tid: TidNumber) {
        if old_tid == new_tid {
            return;
        }
        {
            let mut stops = self.stops.lock();
            if let Some(stop) = stops.remove(&old_tid) {
                stops.insert(new_tid, stop);
                self.stops_present.store(true, Ordering::Release);
            }
        }
        let _ = self.selected_tid.compare_exchange(
            old_tid.get(),
            new_tid.get(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        {
            let mut resume = self.resume_signo.lock();
            if let Some(sig) = resume.remove(&old_tid) {
                resume.insert(new_tid, sig);
            }
        }
        {
            let mut bypass = self.resume_signal_bypass.lock();
            if let Some(sig) = bypass.remove(&old_tid) {
                bypass.insert(new_tid, sig);
            }
        }
        if let Some(event) = self.pending_events.remove(old_tid) {
            self.pending_events.insert(new_tid, event);
        }
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        {
            let mut table = self.ss_saved_insn.lock();
            if let Some(insn) = table.breakpoints.remove(&old_tid) {
                table.breakpoints.insert(new_tid, insn);
            }
            if let Some(step) = table.xol_steps.remove(&old_tid) {
                table.xol_steps.insert(new_tid, step);
            }
        }
        {
            let mut fp = self.stop_fp_data.lock();
            if let Some(data) = fp.remove(&old_tid) {
                fp.insert(new_tid, data);
            }
        }
    }

    fn publish_stop_locked(
        &self,
        stops: &mut BTreeMap<TidNumber, PtraceStopRecord>,
        tid: TidNumber,
        payload: PtraceStopPayload<'_>,
    ) {
        // PTRACE_EVENT_* payloads belong to event/signal stops, never syscall
        // entry/exit stops. Leaving `pending_events` intact on syscall stops
        // preserves an asynchronous `PTRACE_INTERRUPT` until the user-return
        // path delivers `PTRACE_EVENT_STOP`.
        let pending_event = match payload.kind {
            PtraceStopKind::Signal => self.pending_events.remove(tid),
            PtraceStopKind::Syscall { .. } => None,
        };
        match payload.fp_data {
            Some(fp) => {
                self.stop_fp_data.lock().insert(tid, fp);
            }
            None => {
                self.stop_fp_data.lock().remove(&tid);
            }
        }
        let stop_id = self.next_stop_id.fetch_add(1, Ordering::Relaxed);
        let stop = PtraceStopRecord::new(
            stop_id,
            payload.relation_id,
            payload.signo,
            payload.uctx,
            payload.kind,
            pending_event,
        );
        stops.insert(tid, stop);
        self.stops_present.store(true, Ordering::Release);
        self.selected_tid.store(tid.get(), Ordering::Release);
    }

    #[cfg(all(test, axtest))]
    fn publish_stop(&self, tid: TidNumber, signo: Signo, uctx: &UserContext, kind: PtraceStopKind) {
        let mut stops = self.stops.lock();
        self.publish_stop_locked(
            &mut stops,
            tid,
            PtraceStopPayload {
                relation_id: PtraceRelationToken(0),
                signo,
                uctx,
                kind,
                fp_data: None,
            },
        );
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

    /// Snapshots ptrace work for one syscall boundary.
    ///
    /// As in Linux's `syscall_work`, an untraced process takes a lock-free fast
    /// path. When any thread in the process is traced, only threads whose exact
    /// [`PidIdentity`] belongs to the authorized trace relationship enter
    /// syscall tracing; untraced siblings stay unaffected.
    /// Lock-free hot-path gate for `ReturnReason::Syscall` in `task/user.rs`:
    /// only enters `traced_threads` when at least one thread in this process
    /// currently has `PtraceThreadTraceMode::Syscall(_)` armed, so untraced
    /// siblings (and `PTRACE_CONT` tracees) pay zero mutex locks per syscall.
    #[inline]
    pub(super) fn syscall_trace_if_active(
        &self,
        resolve_target: impl FnOnce() -> (TidNumber, Arc<PidIdentity>),
    ) -> Option<(TidNumber, SyscallTraceState)> {
        if !self.syscall_trace_present.load(Ordering::Acquire) {
            return None;
        }
        let (tid, identity) = resolve_target();
        self.syscall_trace_if_active_slow(tid, &identity)
    }

    #[cold]
    #[inline(never)]
    fn syscall_trace_if_active_slow(
        &self,
        tid: TidNumber,
        identity: &Arc<PidIdentity>,
    ) -> Option<(TidNumber, SyscallTraceState)> {
        let traced = self.traced_threads.lock();
        let rel = traced.get(&tid)?;
        if !Arc::ptr_eq(&rel.identity, identity) {
            return None;
        }
        match rel.trace_mode {
            PtraceThreadTraceMode::Syscall(state) if state != SyscallTraceState::None => {
                Some((tid, state))
            }
            PtraceThreadTraceMode::None
            | PtraceThreadTraceMode::Singlestep
            | PtraceThreadTraceMode::Syscall(_) => None,
        }
    }

    /// Checks whether one exact traced thread currently has a pending
    /// single-step resume request, taking a lock-free fast path when no thread
    /// in the process has single-step armed.
    #[inline]
    pub(super) fn singlestep_if_active(
        &self,
        resolve_target: impl FnOnce() -> (TidNumber, Arc<PidIdentity>),
    ) -> Option<TidNumber> {
        if !self.singlestep_present.load(Ordering::Acquire) {
            return None;
        }
        let (tid, identity) = resolve_target();
        self.singlestep_if_active_slow(tid, &identity)
    }

    #[cold]
    #[inline(never)]
    fn singlestep_if_active_slow(
        &self,
        tid: TidNumber,
        identity: &Arc<PidIdentity>,
    ) -> Option<TidNumber> {
        let traced = self.traced_threads.lock();
        traced
            .get(&tid)
            .is_some_and(|rel| {
                Arc::ptr_eq(&rel.identity, identity)
                    && rel.trace_mode == PtraceThreadTraceMode::Singlestep
            })
            .then_some(tid)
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
        unreachable!("lock-free fast path must not resolve target when untraced");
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

/// Qualification snapshot binding a clone/fork/vfork ptrace inheritance and
/// its parent event to one specific installation of the parent's relation.
#[derive(Clone)]
pub(crate) struct PtraceCloneInheritance {
    parent_identity: Arc<PidIdentity>,
    parent_relation: PtraceThreadRelation,
    option_flag: usize,
    event: u32,
}

impl ProcessData {
    /// Marks one exact thread identity as traceable by this process's parent
    /// (`PTRACE_TRACEME`). Returns `false` if this process has no parent, if
    /// the parent is exiting, or if `target` is already traced.
    pub(crate) fn set_ptrace_traceme_for(&self, target: &Arc<PidIdentity>) -> bool {
        let Some(parent) = self.proc.parent() else {
            return false;
        };
        let tracer = parent.identity();
        let tid = TidNumber::from(target.root_number());
        // Publish the tracer-side gate first. A waiter or tracer-exit scan that
        // still observes false cannot race with an already visible relationship.
        tracer.mark_ptrace_tracee_registered();
        let mut traced = self.ptrace.traced_threads.lock();
        if tracer.is_ptrace_tracer_exiting() {
            return false;
        }
        if traced
            .get(&tid)
            .is_some_and(|entry| Arc::ptr_eq(&entry.identity, target))
        {
            return false;
        }
        let relation_id = self.ptrace.alloc_relation_token();
        traced.insert(
            tid,
            PtraceThreadRelation {
                relation_id,
                identity: target.clone(),
                tracer,
                mode: PtraceAttachMode::None,
                traceme: true,
                options: 0,
                trace_mode: PtraceThreadTraceMode::None,
            },
        );
        self.ptrace.sync_trace_gates_locked(&traced);
        true
    }

    /// Installs an authorized `PTRACE_ATTACH` or `PTRACE_SEIZE` relationship
    /// bound to one exact thread identity. Returns `false` if `tracer` is
    /// exiting or if `target` is already traced.
    pub(crate) fn attach_ptrace_thread(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        mode: PtraceAttachMode,
        options: usize,
    ) -> bool {
        let tid = TidNumber::from(target.root_number());
        // Publish the tracer-side gate first. A waiter or tracer-exit scan that
        // still observes false cannot race with an already visible relationship.
        tracer.mark_ptrace_tracee_registered();
        let mut traced = self.ptrace.traced_threads.lock();
        if tracer.is_ptrace_tracer_exiting() {
            return false;
        }
        if traced
            .get(&tid)
            .is_some_and(|entry| Arc::ptr_eq(&entry.identity, target))
        {
            return false;
        }
        let relation_id = self.ptrace.alloc_relation_token();
        traced.insert(
            tid,
            PtraceThreadRelation {
                relation_id,
                identity: target.clone(),
                tracer: tracer.clone(),
                mode,
                traceme: false,
                options,
                trace_mode: PtraceThreadTraceMode::None,
            },
        );
        self.ptrace.sync_trace_gates_locked(&traced);
        true
    }

    /// Captures the parent's current relation installation token and options
    /// when `option_flag` enables clone/fork/vfork event reporting and tracing
    /// inheritance. Does not queue the parent event yet; event publication and
    /// child inheritance commit atomically together in
    /// [`Self::commit_ptrace_clone_inheritance`].
    pub(crate) fn prepare_ptrace_clone_inheritance(
        &self,
        parent: &Arc<PidIdentity>,
        option_flag: usize,
        event: u32,
    ) -> Option<PtraceCloneInheritance> {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return None;
        }
        let tid = TidNumber::from(parent.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let rel = traced.get(&tid)?;
        if !Arc::ptr_eq(&rel.identity, parent)
            || (option_flag != 0 && rel.options & option_flag == 0)
            || rel.tracer.is_ptrace_tracer_exiting()
        {
            return None;
        }
        Some(PtraceCloneInheritance {
            parent_identity: parent.clone(),
            parent_relation: rel.clone(),
            option_flag,
            event,
        })
    }

    /// Atomically validates `inheritance` against the parent's current relation
    /// token, queues the parent's clone/fork/vfork event, and installs the
    /// child's inherited relation and initial `SIGSTOP` stop.
    ///
    /// - For `CLONE_THREAD` (`core::ptr::eq(self, child_proc)`), parent token
    ///   validation, child relation insertion, child initial stop publication,
    ///   and parent pending-event queuing happen inside a single
    ///   `traced_threads -> stops` critical section.
    /// - For `fork`/`vfork` (distinct `ProcessData`), the child must already be
    ///   published in the process table and not yet activated. We install the
    ///   child relation and stop under `child_proc`'s `traced_threads -> stops`,
    ///   issue a `SeqCst` fence against concurrent `detach_live_tracees_of`,
    ///   then re-validate the parent's relation token and tracer exit state
    ///   under `self.traced_threads` to queue the parent event. If validation
    ///   fails, the child is rolled back strictly by its newly allocated
    ///   `child_token` without disturbing any newer attachment.
    pub(crate) fn commit_ptrace_clone_inheritance(
        &self,
        inheritance: &PtraceCloneInheritance,
        child_proc: &ProcessData,
        child: &Arc<PidIdentity>,
        initial_uctx: &UserContext,
    ) -> bool {
        if core::ptr::eq(self, child_proc) {
            let parent_tid = TidNumber::from(inheritance.parent_identity.root_number());
            let child_tid = TidNumber::from(child.root_number());
            let mut traced = self.ptrace.traced_threads.lock();
            let Some(parent_rel) = traced.get(&parent_tid) else {
                return false;
            };
            if !Arc::ptr_eq(&parent_rel.identity, &inheritance.parent_identity)
                || parent_rel.relation_id != inheritance.parent_relation.relation_id
                || (inheritance.option_flag != 0
                    && parent_rel.options & inheritance.option_flag == 0)
                || parent_rel.tracer.is_ptrace_tracer_exiting()
            {
                return false;
            }
            if traced.contains_key(&child_tid) {
                return false;
            }
            let tracer = parent_rel.tracer.clone();
            let mode = parent_rel.mode;
            let traceme = parent_rel.traceme;
            let options = parent_rel.options;
            let child_token = self.ptrace.alloc_relation_token();
            traced.insert(
                child_tid,
                PtraceThreadRelation {
                    relation_id: child_token,
                    identity: child.clone(),
                    tracer,
                    mode,
                    traceme,
                    options,
                    trace_mode: PtraceThreadTraceMode::None,
                },
            );
            self.ptrace.sync_trace_gates_locked(&traced);
            let mut stops = self.ptrace.stops.lock();
            self.ptrace.publish_stop_locked(
                &mut stops,
                child_tid,
                PtraceStopPayload {
                    relation_id: child_token,
                    signo: Signo::SIGSTOP,
                    uctx: initial_uctx,
                    kind: PtraceStopKind::Signal,
                    fp_data: None,
                },
            );
            self.ptrace.pending_events.insert(
                parent_tid,
                PtracePendingEvent {
                    event: inheritance.event,
                    msg: PtraceEventMessage::Pid(child.snapshot()),
                },
            );
            return true;
        }

        let Some(child_token) = child_proc.install_inherited_ptrace_child_stopped(
            child,
            &inheritance.parent_relation,
            initial_uctx,
        ) else {
            return false;
        };
        // Pair with `close_ptrace_tracer_for_exit()` (`SeqCst`) before the
        // tracer-exit `processes()` snapshot: either we observe exit below and
        // roll back `child_token`, or the exit scan observes `child_proc` with
        // `child_token` already installed.
        core::sync::atomic::fence(Ordering::SeqCst);
        if self.commit_ptrace_clone_parent_event(inheritance, child) {
            true
        } else {
            child_proc.rollback_inherited_ptrace_child(child, child_token);
            false
        }
    }

    fn install_inherited_ptrace_child_stopped(
        &self,
        child: &Arc<PidIdentity>,
        parent_relation: &PtraceThreadRelation,
        initial_uctx: &UserContext,
    ) -> Option<PtraceRelationToken> {
        let tid = TidNumber::from(child.root_number());
        parent_relation.tracer.mark_ptrace_tracee_registered();
        let mut traced = self.ptrace.traced_threads.lock();
        if parent_relation.tracer.is_ptrace_tracer_exiting() || traced.contains_key(&tid) {
            return None;
        }
        let relation_id = self.ptrace.alloc_relation_token();
        traced.insert(
            tid,
            PtraceThreadRelation {
                relation_id,
                identity: child.clone(),
                tracer: parent_relation.tracer.clone(),
                mode: parent_relation.mode,
                traceme: parent_relation.traceme,
                options: parent_relation.options,
                trace_mode: PtraceThreadTraceMode::None,
            },
        );
        self.ptrace.sync_trace_gates_locked(&traced);
        let mut stops = self.ptrace.stops.lock();
        self.ptrace.publish_stop_locked(
            &mut stops,
            tid,
            PtraceStopPayload {
                relation_id,
                signo: Signo::SIGSTOP,
                uctx: initial_uctx,
                kind: PtraceStopKind::Signal,
                fp_data: None,
            },
        );
        Some(relation_id)
    }

    fn commit_ptrace_clone_parent_event(
        &self,
        inheritance: &PtraceCloneInheritance,
        child: &Arc<PidIdentity>,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let parent_tid = TidNumber::from(inheritance.parent_identity.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get(&parent_tid) else {
            return false;
        };
        if !Arc::ptr_eq(&rel.identity, &inheritance.parent_identity)
            || rel.relation_id != inheritance.parent_relation.relation_id
            || (inheritance.option_flag != 0 && rel.options & inheritance.option_flag == 0)
            || rel.tracer.is_ptrace_tracer_exiting()
        {
            return false;
        }
        self.ptrace.pending_events.insert(
            parent_tid,
            PtracePendingEvent {
                event: inheritance.event,
                msg: PtraceEventMessage::Pid(child.snapshot()),
            },
        );
        true
    }

    fn rollback_inherited_ptrace_child(
        &self,
        child: &Arc<PidIdentity>,
        expected_relation: PtraceRelationToken,
    ) {
        let tid = TidNumber::from(child.root_number());
        let woke = {
            let mut traced = self.ptrace.traced_threads.lock();
            let matches = traced.get(&tid).is_some_and(|entry| {
                Arc::ptr_eq(&entry.identity, child) && entry.relation_id == expected_relation
            });
            if !matches {
                return;
            }
            let woke = self.ptrace.clear_tid_runtime_state(tid);
            traced.remove(&tid);
            self.ptrace.sync_trace_gates_locked(&traced);
            woke
        };
        if woke {
            // Ptrace stop state is cleared before waking waiters.
            self.ptrace.stop_event.notify_all();
        }
    }

    /// Transfers a traced non-leader thread's relationship and runtime ptrace
    /// state onto the leader identity during `execve`'s `de_thread()` inside a
    /// single `traced_threads` lock acquisition.
    pub(crate) fn rename_ptraced_thread(
        &self,
        old_identity: &Arc<PidIdentity>,
        new_identity: &Arc<PidIdentity>,
    ) {
        let old_tid = TidNumber::from(old_identity.root_number());
        let new_tid = TidNumber::from(new_identity.root_number());
        let mut traced = self.ptrace.traced_threads.lock();
        let matches_old = traced
            .get(&old_tid)
            .is_some_and(|entry| Arc::ptr_eq(&entry.identity, old_identity));
        if matches_old {
            let mut rel = traced.remove(&old_tid).expect("checked entry exists");
            rel.identity = new_identity.clone();
            traced.insert(new_tid, rel);
            self.ptrace.rename_tid_runtime_state(old_tid, new_tid);
        }
    }

    /// Returns whether `target` currently belongs to an authorized ptrace
    /// relationship on this process.
    pub(crate) fn is_thread_ptraced(&self, target: &Arc<PidIdentity>) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        self.ptrace
            .traced_threads
            .lock()
            .get(&tid)
            .is_some_and(|entry| Arc::ptr_eq(&entry.identity, target))
    }

    /// Returns whether `target` is currently traced by `tracer`.
    pub(crate) fn is_thread_ptraced_by(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        self.ptrace
            .traced_threads
            .lock()
            .get(&tid)
            .is_some_and(|entry| {
                Arc::ptr_eq(&entry.identity, target) && Arc::ptr_eq(&entry.tracer, tracer)
            })
    }

    /// Returns the tracer process identity for one exact thread, if traced.
    pub(crate) fn ptrace_tracer_for_thread(
        &self,
        target: &Arc<PidIdentity>,
    ) -> Option<Arc<PidIdentity>> {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return None;
        }
        let tid = TidNumber::from(target.root_number());
        self.ptrace
            .traced_threads
            .lock()
            .get(&tid)
            .filter(|entry| Arc::ptr_eq(&entry.identity, target))
            .map(|entry| entry.tracer.clone())
    }

    /// Updates ptrace options for one exact thread traced by `tracer`.
    /// Atomically verifies that `target` is stopped under `tracer`, validates
    /// `options`, and commits the new option bits inside `traced_threads -> stops`.
    pub(crate) fn set_ptrace_options_for_stopped_thread<E>(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        validate: impl FnOnce() -> Result<usize, E>,
    ) -> Result<(), PtraceStopUpdateError<E>> {
        if !self.ptrace.traced_present.load(Ordering::Acquire)
            || !self.ptrace.stops_present.load(Ordering::Acquire)
        {
            return Err(PtraceStopUpdateError::NotActive);
        }
        let tid = TidNumber::from(target.root_number());
        let mut traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get_mut(&tid) else {
            return Err(PtraceStopUpdateError::NotActive);
        };
        if !Arc::ptr_eq(&rel.identity, target) || !Arc::ptr_eq(&rel.tracer, tracer) {
            return Err(PtraceStopUpdateError::NotActive);
        }
        let stops = self.ptrace.stops.lock();
        let Some(stop) = stops.get(&tid) else {
            return Err(PtraceStopUpdateError::NotActive);
        };
        if stop.relation_id != rel.relation_id || stop.signo.is_none() {
            return Err(PtraceStopUpdateError::NotActive);
        }
        drop(stops);
        let opts = validate().map_err(PtraceStopUpdateError::Invalid)?;
        rel.options = opts;
        self.ptrace.selected_tid.store(tid.get(), Ordering::Release);
        Ok(())
    }

    /// Returns whether any thread in this process is currently traced.
    #[inline]
    pub(crate) fn has_any_ptraced_thread(&self) -> bool {
        self.ptrace.traced_present.load(Ordering::Acquire)
    }

    /// Returns whether any thread in this process is traced by `tracer_id`.
    pub(crate) fn has_ptrace_tracer_id(&self, tracer_id: PidIdentityId) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        self.ptrace
            .traced_threads
            .lock()
            .values()
            .any(|entry| entry.tracer.id() == tracer_id)
    }

    /// Returns any active tracer identity on this process (for final zombie
    /// metadata when the last thread exits).
    pub(crate) fn ptrace_any_tracer_identity(&self) -> Option<Arc<PidIdentity>> {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return None;
        }
        self.ptrace
            .traced_threads
            .lock()
            .values()
            .next()
            .map(|entry| entry.tracer.clone())
    }

    /// Captures the active relation token for `target` before preparing a
    /// ptrace stop, or returns `None` if `target` is untraced.
    pub(crate) fn prepare_ptrace_stop_for(
        &self,
        target: &Arc<PidIdentity>,
    ) -> Option<PtraceRelationToken> {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return None;
        }
        let tid = TidNumber::from(target.root_number());
        self.ptrace
            .traced_threads
            .lock()
            .get(&tid)
            .filter(|entry| Arc::ptr_eq(&entry.identity, target))
            .map(|entry| entry.relation_id)
    }

    /// Returns whether `expected` is still the active installed relation for
    /// `target`.
    pub(crate) fn is_ptrace_relation_active(
        &self,
        target: &Arc<PidIdentity>,
        expected: PtraceRelationToken,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        self.ptrace
            .traced_threads
            .lock()
            .get(&tid)
            .is_some_and(|entry| {
                Arc::ptr_eq(&entry.identity, target) && entry.relation_id == expected
            })
    }

    /// Atomically verifies `(target, expected_relation)` and publishes a ptrace
    /// stop (including pending-event consumption and FP snapshot installation)
    /// under the fixed `traced_threads -> stops` lock order.
    ///
    /// If the relation was detached, exited, or replaced before commit, returns
    /// [`PtraceStopCommit::Aborted`] without mutating `stops`, `pending_events`,
    /// or `stop_fp_data`.
    pub(crate) fn commit_ptrace_stop_for(
        &self,
        target: &Arc<PidIdentity>,
        expected_relation: PtraceRelationToken,
        signo: Signo,
        uctx: &UserContext,
        kind: PtraceStopKind,
        fp_data: Option<PtraceStopFpData>,
    ) -> PtraceStopCommit {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return PtraceStopCommit::Aborted;
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get(&tid) else {
            return PtraceStopCommit::Aborted;
        };
        if !Arc::ptr_eq(&rel.identity, target) || rel.relation_id != expected_relation {
            return PtraceStopCommit::Aborted;
        }
        let mut stops = self.ptrace.stops.lock();
        if stops.contains_key(&tid) {
            return PtraceStopCommit::Busy;
        }
        self.ptrace.publish_stop_locked(
            &mut stops,
            tid,
            PtraceStopPayload {
                relation_id: expected_relation,
                signo,
                uctx,
                kind,
                fp_data,
            },
        );
        PtraceStopCommit::Committed(rel.tracer.clone())
    }

    /// Atomically inspects whether `target` owns an inherited initial ptrace
    /// stop when the thread first enters its run loop under the unified
    /// `traced_threads -> stops` lock order, distinguishing no record, still
    /// stopped, and already resumed/detached awaiting context consumption.
    pub(crate) fn inspect_initial_ptrace_stop_for(
        &self,
        target: &Arc<PidIdentity>,
    ) -> InitialPtraceStop {
        if !self.ptrace.stops_present.load(Ordering::Acquire) {
            return InitialPtraceStop::None;
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let stops = self.ptrace.stops.lock();
        let Some(stop) = stops.get(&tid) else {
            return InitialPtraceStop::None;
        };
        if let Some(signo) = stop.signo {
            let Some(rel) = traced.get(&tid) else {
                return InitialPtraceStop::None;
            };
            if !Arc::ptr_eq(&rel.identity, target) || stop.relation_id != rel.relation_id {
                return InitialPtraceStop::None;
            }
            return InitialPtraceStop::Stopped {
                relation_id: rel.relation_id,
                signo,
                tracer: rel.tracer.clone(),
            };
        }
        // `stop.signo` is `None`: the tracer resumed or detached the initial
        // stop before the child first ran. Never consume a stop belonging to a
        // different `PidIdentity` at this TID.
        if let Some(rel) = traced.get(&tid)
            && !Arc::ptr_eq(&rel.identity, target)
        {
            return InitialPtraceStop::None;
        }
        InitialPtraceStop::Resumed {
            relation_id: stop.relation_id,
        }
    }

    fn with_verified_active_stop<R>(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
        project: impl FnOnce(TidNumber, PtraceVerifiedStopToken, &PtraceStopRecord) -> R,
    ) -> Option<R> {
        if !self.ptrace.traced_present.load(Ordering::Acquire)
            || !self.ptrace.stops_present.load(Ordering::Acquire)
        {
            return None;
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let rel = traced.get(&tid)?;
        if !Arc::ptr_eq(&rel.identity, target) || !Arc::ptr_eq(&rel.tracer, tracer) {
            return None;
        }
        if let Some(expected) = expected
            && rel.relation_id != expected.relation
        {
            return None;
        }
        let stops = self.ptrace.stops.lock();
        let stop = stops.get(&tid)?;
        if stop.relation_id != rel.relation_id || stop.signo.is_none() {
            return None;
        }
        let token = PtraceVerifiedStopToken {
            relation: rel.relation_id,
            stop: stop.token(),
        };
        if let Some(expected) = expected
            && token != expected
        {
            return None;
        }
        self.ptrace.selected_tid.store(tid.get(), Ordering::Release);
        Some(project(tid, token, stop))
    }

    fn with_verified_active_stop_mut<R, E>(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
        mutate: impl FnOnce(TidNumber, &mut PtraceStopRecord) -> Result<R, PtraceStopUpdateError<E>>,
    ) -> Result<(PtraceVerifiedStopToken, R), PtraceStopUpdateError<E>> {
        if !self.ptrace.traced_present.load(Ordering::Acquire)
            || !self.ptrace.stops_present.load(Ordering::Acquire)
        {
            return Err(PtraceStopUpdateError::NotActive);
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get(&tid) else {
            return Err(PtraceStopUpdateError::NotActive);
        };
        if !Arc::ptr_eq(&rel.identity, target) || !Arc::ptr_eq(&rel.tracer, tracer) {
            return Err(PtraceStopUpdateError::NotActive);
        }
        if let Some(expected) = expected
            && rel.relation_id != expected.relation
        {
            return Err(PtraceStopUpdateError::StaleStop);
        }
        let mut stops = self.ptrace.stops.lock();
        let Some(stop) = stops.get_mut(&tid) else {
            return Err(PtraceStopUpdateError::NotActive);
        };
        if stop.relation_id != rel.relation_id || stop.signo.is_none() {
            return Err(PtraceStopUpdateError::NotActive);
        }
        if let Some(expected) = expected
            && stop.token() != expected.stop
        {
            return Err(PtraceStopUpdateError::StaleStop);
        }
        let out = mutate(tid, stop)?;
        stop.revision = stop.revision.wrapping_add(1);
        let token = PtraceVerifiedStopToken {
            relation: rel.relation_id,
            stop: stop.token(),
        };
        self.ptrace.selected_tid.store(tid.get(), Ordering::Release);
        Ok((token, out))
    }

    /// Atomically verifies that `target` is traced by `tracer` and currently
    /// owns an active stop for that exact relation under `traced_threads -> stops`,
    /// returning the verified relation + stop token.
    pub(crate) fn verify_stopped_ptrace_thread(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
    ) -> Option<PtraceVerifiedStopToken> {
        self.with_verified_active_stop(target, tracer, None, |_tid, token, _stop| token)
    }

    /// Atomically validates `PTRACE_INTERRUPT` ownership and queues
    /// `PTRACE_EVENT_STOP` under `traced_threads -> stops`. Returns `Ok(true)`
    /// when the caller must wake the target thread outside all ptrace locks, or
    /// `Ok(false)` when the target is already stopped under this relation.
    pub(crate) fn queue_ptrace_interrupt_for(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
    ) -> Result<bool, crate::Errno> {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return Err(crate::Errno::ESRCH);
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get(&tid) else {
            return Err(crate::Errno::ESRCH);
        };
        if !Arc::ptr_eq(&rel.identity, target) || !Arc::ptr_eq(&rel.tracer, tracer) {
            return Err(crate::Errno::ESRCH);
        }
        if rel.mode != PtraceAttachMode::Seize {
            return Err(crate::Errno::EIO);
        }
        let stops = self.ptrace.stops.lock();
        if stops
            .get(&tid)
            .is_some_and(|stop| stop.relation_id == rel.relation_id && stop.signo.is_some())
        {
            return Ok(false);
        }
        self.ptrace.pending_events.insert(
            tid,
            PtracePendingEvent {
                event: crate::syscall::ptrace::PTRACE_EVENT_STOP,
                msg: PtraceEventMessage::Value(0),
            },
        );
        Ok(true)
    }

    /// Atomically checks that `target` is traced with `option_flag` (or any
    /// option if `option_flag == 0`) and queues a value-payload pending event
    /// under `traced_threads`.
    pub(crate) fn queue_ptrace_event_if_option(
        &self,
        target: &Arc<PidIdentity>,
        option_flag: usize,
        event: u32,
        msg: usize,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get(&tid) else {
            return false;
        };
        if !Arc::ptr_eq(&rel.identity, target)
            || (option_flag != 0 && rel.options & option_flag == 0)
        {
            return false;
        }
        self.ptrace.pending_events.insert(
            tid,
            PtracePendingEvent {
                event,
                msg: PtraceEventMessage::Value(msg),
            },
        );
        true
    }

    /// Atomically checks that `target` is traced with `option_flag` and queues
    /// a PID-payload pending event under `traced_threads`.
    pub(crate) fn queue_ptrace_pid_event_if_option(
        &self,
        target: &Arc<PidIdentity>,
        option_flag: usize,
        event: u32,
        pid: PidSnapshot,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        let Some(rel) = traced.get(&tid) else {
            return false;
        };
        if !Arc::ptr_eq(&rel.identity, target)
            || (option_flag != 0 && rel.options & option_flag == 0)
        {
            return false;
        }
        self.ptrace.pending_events.insert(
            tid,
            PtracePendingEvent {
                event,
                msg: PtraceEventMessage::Pid(pid),
            },
        );
        true
    }

    /// Atomically validates ownership and resumes one stopped thread under
    /// `traced_threads -> stops`, waking `stop_event` only after releasing locks.
    pub(crate) fn resume_ptrace_thread(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        mode: PtraceResumeMode,
        signo: u32,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire)
            || !self.ptrace.stops_present.load(Ordering::Acquire)
        {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        let resumed = {
            let mut traced = self.ptrace.traced_threads.lock();
            let Some(rel) = traced.get_mut(&tid) else {
                return false;
            };
            if !Arc::ptr_eq(&rel.identity, target) || !Arc::ptr_eq(&rel.tracer, tracer) {
                return false;
            }
            let mut stops = self.ptrace.stops.lock();
            let Some(stop) = stops.get_mut(&tid) else {
                return false;
            };
            if stop.relation_id != rel.relation_id || stop.signo.is_none() {
                return false;
            }
            rel.trace_mode = match mode {
                PtraceResumeMode::Cont => PtraceThreadTraceMode::None,
                PtraceResumeMode::Singlestep => PtraceThreadTraceMode::Singlestep,
                PtraceResumeMode::Syscall => {
                    let next = if stop.kind.is_syscall() {
                        match rel.trace_mode {
                            PtraceThreadTraceMode::Syscall(SyscallTraceState::Entry) => {
                                SyscallTraceState::Exit
                            }
                            PtraceThreadTraceMode::Syscall(
                                SyscallTraceState::Exit | SyscallTraceState::None,
                            )
                            | PtraceThreadTraceMode::None
                            | PtraceThreadTraceMode::Singlestep => SyscallTraceState::Entry,
                        }
                    } else {
                        SyscallTraceState::Entry
                    };
                    PtraceThreadTraceMode::Syscall(next)
                }
            };
            self.ptrace.sync_trace_gates_locked(&traced);
            self.ptrace.resume_signo.lock().insert(tid, signo);
            stop.signo = None;
            stop.siginfo = None;
            stop.kind = PtraceStopKind::Signal;
            stop.reported = false;
            stop.event = 0;
            stop.event_msg = PtraceEventMessage::Value(0);
            stop.revision = stop.revision.wrapping_add(1);
            true
        };
        if resumed {
            if !matches!(mode, PtraceResumeMode::Singlestep) {
                self.cancel_ptrace_singlestep_breakpoint_for(tid);
            }
            // Ptrace stop state is updated before waking waiters.
            self.ptrace.stop_event.notify_all();
        }
        resumed
    }

    /// Detaches one exact stopped thread traced by `tracer`, completing all
    /// per-TID state cleanup and stop release inside `traced_threads -> stops`
    /// before cancelling any software single-step breakpoint and waking
    /// `stop_event` outside ptrace locks.
    pub(crate) fn detach_ptrace_thread(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        signo: u32,
    ) -> bool {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return false;
        }
        let tid = TidNumber::from(target.root_number());
        let detached = {
            let mut traced = self.ptrace.traced_threads.lock();
            let Some(rel) = traced.get(&tid) else {
                return false;
            };
            if !Arc::ptr_eq(&rel.identity, target) || !Arc::ptr_eq(&rel.tracer, tracer) {
                return false;
            }
            let rel_id = rel.relation_id;
            let mut stops = self.ptrace.stops.lock();
            let Some(stop) = stops.get_mut(&tid) else {
                return false;
            };
            if stop.relation_id != rel_id || stop.signo.is_none() {
                return false;
            }
            self.ptrace.pending_events.remove(tid);
            self.ptrace.resume_signo.lock().insert(tid, signo);
            stop.signo = None;
            stop.siginfo = None;
            stop.kind = PtraceStopKind::Signal;
            stop.reported = false;
            stop.event = 0;
            stop.event_msg = PtraceEventMessage::Value(0);
            stop.revision = stop.revision.wrapping_add(1);
            drop(stops);
            traced.remove(&tid);
            self.ptrace.sync_trace_gates_locked(&traced);
            true
        };
        if detached {
            self.cancel_ptrace_singlestep_breakpoint_for(tid);
            // Ptrace relation and stop state are updated before waking waiters.
            self.ptrace.stop_event.notify_all();
        }
        detached
    }

    /// Removes one exiting thread from this process's ptrace table and clears
    /// its per-thread runtime state under `traced_threads -> stops` so a
    /// concurrent attach cannot race with cleanup.
    pub(crate) fn remove_ptraced_thread(&self, target: &Arc<PidIdentity>) {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        let has_saved_ss = self.ptrace.ss_saved_insn_present.load(Ordering::Acquire)
            || self.ptrace.xol_steps_present.load(Ordering::Acquire);
        #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
        let has_saved_ss = false;
        if !self.ptrace.traced_present.load(Ordering::Acquire)
            && !self.ptrace.stops_present.load(Ordering::Acquire)
            && !has_saved_ss
        {
            return;
        }
        let tid = TidNumber::from(target.root_number());
        let (woke, cancel_ss) = {
            let mut traced = self.ptrace.traced_threads.lock();
            let removed_rel = traced
                .get(&tid)
                .is_some_and(|entry| Arc::ptr_eq(&entry.identity, target));
            if removed_rel {
                traced.remove(&tid);
                self.ptrace.sync_trace_gates_locked(&traced);
            }
            if removed_rel || !traced.contains_key(&tid) {
                (self.ptrace.clear_tid_runtime_state(tid), true)
            } else {
                (false, false)
            }
        };
        if cancel_ss {
            self.cancel_ptrace_singlestep_breakpoint_for(tid);
        }
        if woke {
            // Ptrace stop state is cleared before waking waiters.
            self.ptrace.stop_event.notify_all();
        }
    }

    /// Detaches every thread in this process currently traced by `tracer`
    /// (called on tracer exit), completing all per-TID stop/runtime cleanup
    /// inside `traced_threads -> stops` before releasing any software
    /// single-step breakpoints and waking waiters strictly outside locks.
    pub(crate) fn detach_all_ptraced_threads_of(&self, tracer: &Arc<PidIdentity>) {
        if !self.ptrace.traced_present.load(Ordering::Acquire) {
            return;
        }
        let (woke_any, tids) = {
            let mut traced = self.ptrace.traced_threads.lock();
            let tids: Vec<TidNumber> = traced
                .iter()
                .filter_map(|(tid, entry)| Arc::ptr_eq(&entry.tracer, tracer).then_some(*tid))
                .collect();
            let mut woke = false;
            for &tid in &tids {
                woke |= self.ptrace.clear_tid_runtime_state(tid);
                traced.remove(&tid);
            }
            self.ptrace.sync_trace_gates_locked(&traced);
            (woke, tids)
        };
        self.cancel_ptrace_singlestep_breakpoints_for(&tids);
        if woke_any {
            // Ptrace stop state is cleared before waking waiters.
            self.ptrace.stop_event.notify_all();
        }
    }

    /// Clears only one thread's stop and runtime state if its stop still
    /// belongs to `expected_relation`.
    pub(crate) fn clear_ptrace_stop_for_relation(
        &self,
        tid: TidNumber,
        expected_relation: PtraceRelationToken,
    ) {
        let (woke, cancel_ss) = {
            let mut traced = self.ptrace.traced_threads.lock();
            let matches_rel = self
                .ptrace
                .stops
                .lock()
                .get(&tid)
                .is_some_and(|stop| stop.relation_id == expected_relation);
            if matches_rel {
                if let Some(rel) = traced.get_mut(&tid)
                    && rel.relation_id == expected_relation
                {
                    rel.trace_mode = PtraceThreadTraceMode::None;
                    self.ptrace.sync_trace_gates_locked(&traced);
                }
                (self.ptrace.clear_tid_runtime_state(tid), true)
            } else {
                (false, false)
            }
        };
        if cancel_ss {
            self.cancel_ptrace_singlestep_breakpoint_for(tid);
        }
        if woke {
            // Ptrace stop state is cleared before waking waiters.
            self.ptrace.stop_event.notify_all();
        }
    }

    /// Returns whether the stop published under `expected_relation` has been
    /// released (resumed, cleared, or superseded).
    pub(crate) fn ptrace_stop_released_for(
        &self,
        tid: TidNumber,
        expected_relation: PtraceRelationToken,
    ) -> bool {
        if !self.ptrace.stops_present.load(Ordering::Acquire) {
            return true;
        }
        let stops = self.ptrace.stops.lock();
        match stops.get(&tid) {
            None => true,
            Some(stop) => stop.relation_id != expected_relation || stop.signo.is_none(),
        }
    }

    /// Atomically consumes a tracer-resumed stop's context, FP snapshot, and
    /// resume signal iff the stop still belongs to `expected_relation`.
    pub(crate) fn take_ptrace_stop_resume_state_for(
        &self,
        tid: TidNumber,
        expected_relation: PtraceRelationToken,
    ) -> Option<(UserContext, Option<PtraceStopFpData>, Option<Signo>)> {
        let mut stops = self.ptrace.stops.lock();
        let matches = stops
            .get(&tid)
            .is_some_and(|stop| stop.relation_id == expected_relation && stop.signo.is_none());
        if !matches {
            return None;
        }
        let uctx = stops.remove(&tid).expect("checked entry exists").uctx;
        if stops.is_empty() {
            self.ptrace.stops_present.store(false, Ordering::Release);
        }
        let _ = self.ptrace.selected_tid.compare_exchange(
            tid.get(),
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let fp_data = self.ptrace.stop_fp_data.lock().remove(&tid);
        let signo = self.ptrace.resume_signo.lock().remove(&tid).unwrap_or(0);
        Some((uctx, fp_data, Signo::from_repr(signo as u8)))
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
        if !self.ptrace.stops_present.load(Ordering::Acquire) {
            return false;
        }
        self.ptrace.stops.lock().contains_key(&tid)
    }

    /// Captures and optionally consumes one report owned by `tracer` under the
    /// unified `traced_threads -> stops` lock order (no temporary allocations,
    /// and never exposes a stop from a different tracer or relation generation).
    pub(crate) fn ptrace_wait_stop_for_tracer(
        &self,
        tracer: &Arc<PidIdentity>,
        exact_tid: Option<TidNumber>,
        action: PtraceWaitAction,
    ) -> Option<PtraceWaitStop> {
        if !self.ptrace.traced_present.load(Ordering::Acquire)
            || !self.ptrace.stops_present.load(Ordering::Acquire)
        {
            return None;
        }
        let traced = self.ptrace.traced_threads.lock();
        let mut stops = self.ptrace.stops.lock();
        let (tid, options) = if let Some(tid) = exact_tid {
            let rel = traced.get(&tid)?;
            if !Arc::ptr_eq(&rel.tracer, tracer) {
                return None;
            }
            let stop = stops.get(&tid)?;
            if stop.relation_id != rel.relation_id || stop.reported || stop.signo.is_none() {
                return None;
            }
            (tid, rel.options)
        } else {
            let mut event_match = None;
            let mut plain_match = None;
            let mut has_pending = false;
            for (&tid, rel) in traced.iter() {
                if !Arc::ptr_eq(&rel.tracer, tracer) {
                    continue;
                }
                if let Some(stop) = stops.get(&tid)
                    && stop.relation_id == rel.relation_id
                    && !stop.reported
                    && stop.signo.is_some()
                {
                    if stop.event != 0 {
                        event_match = Some((tid, rel.options));
                        break;
                    }
                    if plain_match.is_none() {
                        plain_match = Some((tid, rel.options));
                    }
                }
                if !has_pending && self.ptrace.has_pending_event_for(tid) {
                    has_pending = true;
                }
            }
            if let Some(found) = event_match {
                found
            } else if has_pending {
                return None;
            } else {
                plain_match?
            }
        };

        let stop = stops.get_mut(&tid)?;
        let report = PtraceWaitStop {
            tid,
            signo: stop.signo?,
            event: stop.event,
            syscall: stop.kind.is_syscall(),
            options,
        };
        if action == PtraceWaitAction::Consume {
            // Like Linux wait_task_stopped, claim the report before copyout.
            // A failed user write does not make the same stop reportable again.
            stop.reported = true;
        }
        self.ptrace.selected_tid.store(tid.get(), Ordering::Release);
        Some(report)
    }

    /// Atomically validates `(target, tracer)` ownership and active stop under
    /// `traced_threads -> stops` and projects the stop `SignalInfo`.
    pub(crate) fn ptrace_stop_siginfo_for_tracer(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
    ) -> Option<SignalInfo> {
        self.with_verified_active_stop(target, tracer, None, |_tid, _token, stop| stop.siginfo)
            .flatten()
    }

    /// Atomically validates `(target, tracer)` ownership, active stop, and any
    /// caller-captured [`PtraceVerifiedStopToken`] under `traced_threads -> stops`
    /// before updating `siginfo` and advancing `stop.revision`.
    pub(crate) fn set_ptrace_stop_siginfo_for_tracer(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
        signo: Signo,
        siginfo: SignalInfo,
    ) -> Result<PtraceVerifiedStopToken, PtraceStopUpdateError<()>> {
        self.with_verified_active_stop_mut(target, tracer, expected, |_tid, stop| {
            stop.signo = Some(signo);
            stop.siginfo = Some(siginfo);
            Ok(())
        })
        .map(|(token, ())| token)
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

    /// Atomically verifies `(target, tracer)` ownership, active stop, and any
    /// caller-captured [`PtraceVerifiedStopToken`] under `traced_threads -> stops`,
    /// projecting the full register context and stop classification.
    ///
    /// Callers perform architecture ABI conversion strictly outside the lock.
    pub(crate) fn ptrace_stop_regs_snapshot_for_tracer(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
    ) -> Option<(PtraceVerifiedStopToken, PtraceStopRegsSnapshot)> {
        self.with_verified_active_stop(target, tracer, expected, |_tid, token, stop| {
            (token, stop.regs_snapshot())
        })
    }

    /// Atomically validates `(target, tracer)` ownership, active stop, and any
    /// caller-captured [`PtraceVerifiedStopToken`] under `traced_threads -> stops`,
    /// then commits a pure register and syscall-metadata update.
    ///
    /// User-memory copies must complete outside this call. Validation runs on a
    /// local copy first so errors perform zero partial mutation; successful
    /// commits advance `stop.revision`.
    pub(crate) fn update_ptrace_stop_user_regs_for_tracer<E>(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
        apply: impl FnOnce(&mut UserContext, &mut PtraceStopKind) -> Result<(), E>,
    ) -> Result<PtraceVerifiedStopToken, PtraceStopUpdateError<E>> {
        self.with_verified_active_stop_mut(target, tracer, expected, |_tid, stop| {
            let mut next_uctx = stop.uctx;
            let mut next_kind = stop.kind;
            apply(&mut next_uctx, &mut next_kind).map_err(PtraceStopUpdateError::Invalid)?;
            stop.uctx = next_uctx;
            stop.kind = next_kind;
            Ok(())
        })
        .map(|(token, ())| token)
    }

    /// Atomically verifies `(target, tracer)` ownership, active stop, and any
    /// caller-captured [`PtraceVerifiedStopToken`] under
    /// `traced_threads -> stops -> stop_fp_data`, returning the saved FP state.
    pub(crate) fn ptrace_stop_fp_data_for_tracer(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
    ) -> Option<(PtraceVerifiedStopToken, PtraceStopFpData)> {
        self.with_verified_active_stop(target, tracer, expected, |tid, token, _stop| {
            self.ptrace
                .stop_fp_data
                .lock()
                .get(&tid)
                .copied()
                .map(|fp| (token, fp))
        })
        .flatten()
    }

    /// Atomically validates `(target, tracer)` ownership, active stop, and any
    /// caller-captured [`PtraceVerifiedStopToken`] under
    /// `traced_threads -> stops -> stop_fp_data`, then updates an **existing**
    /// FP entry in place without ever inserting/resurrecting a removed entry.
    ///
    /// User-memory copies must complete outside this call. Validation runs on a
    /// local copy first; successful commits advance `stop.revision`.
    pub(crate) fn update_ptrace_stop_fp_data_for_tracer<E>(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        expected: Option<PtraceVerifiedStopToken>,
        apply: impl FnOnce(&mut PtraceStopFpData) -> Result<(), E>,
    ) -> Result<PtraceVerifiedStopToken, PtraceStopUpdateError<E>> {
        self.with_verified_active_stop_mut(target, tracer, expected, |tid, _stop| {
            let mut fp_map = self.ptrace.stop_fp_data.lock();
            let Some(existing) = fp_map.get_mut(&tid) else {
                return Err(PtraceStopUpdateError::NotActive);
            };
            let mut next = *existing;
            apply(&mut next).map_err(PtraceStopUpdateError::Invalid)?;
            *existing = next;
            Ok(())
        })
        .map(|(token, ())| token)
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

    /// Cancel all ptrace stops in this process and discard saved registers.
    pub fn clear_ptrace_stop(&self) {
        {
            let mut traced = self.ptrace.traced_threads.lock();
            for rel in traced.values_mut() {
                rel.trace_mode = PtraceThreadTraceMode::None;
            }
            self.ptrace.sync_trace_gates_locked(&traced);
            let mut stops = self.ptrace.stops.lock();
            stops.clear();
            self.ptrace.stops_present.store(false, Ordering::Release);
            self.ptrace.selected_tid.store(0, Ordering::Release);
            self.ptrace.resume_signo.lock().clear();
            self.ptrace.resume_signal_bypass.lock().clear();
            self.ptrace.pending_events.clear();
            self.ptrace.stop_fp_data.lock().clear();
        }
        self.cancel_all_ptrace_singlestep_breakpoints();
        // Ptrace stop state is cleared before waking waiters.
        self.ptrace.stop_event.notify_all();
    }

    pub fn set_ptrace_exec_stop_pending(&self, former_tid: PidSnapshot) {
        *self.ptrace.exec_stop_pending.lock() = Some(former_tid);
    }

    pub fn take_ptrace_exec_stop_pending(&self) -> Option<PidSnapshot> {
        self.ptrace.exec_stop_pending.lock().take()
    }

    /// Returns the readiness source for ptrace-stop state changes.
    pub(crate) fn ptrace_stop_event(&self) -> &WaitQueue {
        &self.ptrace.stop_event
    }

    /// Checks whether the current thread has a pending per-thread single-step
    /// request, using `traced_present` as a lock-free untraced fast path.
    #[inline]
    pub(crate) fn singlestep_if_active(
        &self,
        resolve_target: impl FnOnce() -> (TidNumber, Arc<PidIdentity>),
    ) -> Option<TidNumber> {
        self.ptrace.singlestep_if_active(resolve_target)
    }

    /// Clears a pending single-step request for one exact thread identity
    /// without affecting any sibling thread or any non-singlestep mode.
    pub(crate) fn clear_ptrace_singlestep_for(&self, target: &Arc<PidIdentity>) {
        if !self.ptrace.singlestep_present.load(Ordering::Acquire) {
            return;
        }
        let tid = TidNumber::from(target.root_number());
        let mut traced = self.ptrace.traced_threads.lock();
        if let Some(rel) = traced.get_mut(&tid)
            && Arc::ptr_eq(&rel.identity, target)
            && rel.trace_mode == PtraceThreadTraceMode::Singlestep
        {
            rel.trace_mode = PtraceThreadTraceMode::None;
            self.ptrace.sync_trace_gates_locked(&traced);
        }
    }

    /// Returns the next syscall boundary at which `target` must stop.
    #[cfg(axtest)]
    #[inline]
    pub(crate) fn ptrace_syscall_trace_state_for(
        &self,
        target: &Arc<PidIdentity>,
    ) -> SyscallTraceState {
        if !self.ptrace.syscall_trace_present.load(Ordering::Acquire) {
            return SyscallTraceState::None;
        }
        let tid = TidNumber::from(target.root_number());
        let traced = self.ptrace.traced_threads.lock();
        traced
            .get(&tid)
            .filter(|rel| Arc::ptr_eq(&rel.identity, target))
            .map_or(SyscallTraceState::None, |rel| match rel.trace_mode {
                PtraceThreadTraceMode::Syscall(state) => state,
                PtraceThreadTraceMode::None | PtraceThreadTraceMode::Singlestep => {
                    SyscallTraceState::None
                }
            })
    }

    /// Atomically verifies `(target, tracer)` ownership and active stop under
    /// `traced_threads -> stops` and formats `PTRACE_GETEVENTMSG`.
    pub(crate) fn ptrace_event_msg_for_tracer(
        &self,
        target: &Arc<PidIdentity>,
        tracer: &Arc<PidIdentity>,
        view: &PidView,
    ) -> Option<usize> {
        self.with_verified_active_stop(target, tracer, None, |_tid, _token, stop| {
            match &stop.event_msg {
                PtraceEventMessage::Value(value) => *value,
                PtraceEventMessage::Pid(snapshot) => view
                    .visible_snapshot_number(snapshot)
                    .map_or(0, |number| number.get() as usize),
            }
        })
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

    /// Returns whether any thread has pending ptrace event work.
    ///
    /// A true result selects the per-TID map lookup; it does not imply that
    /// the current thread owns the event.
    #[inline]
    pub fn has_ptrace_pending_event(&self) -> bool {
        self.ptrace.pending_events.present()
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub(crate) fn has_any_ptrace_ss_saved_insn(&self) -> bool {
        self.ptrace.ss_saved_insn_present.load(Ordering::Acquire)
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub(crate) fn has_any_ptrace_xol_step(&self) -> bool {
        self.ptrace.xol_steps_present.load(Ordering::Acquire)
    }

    /// Runs `f` with exclusive access to the software single-step breakpoint
    /// table and XOL state, keeping fast-path presence flags synchronized.
    ///
    /// Callers modifying instruction memory MUST already hold the process
    /// `aspace` lock so lock order stays strictly `aspace -> ss_saved_insn`
    /// and never hold `ss_saved_insn` across `aspace` I/O.
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub(crate) fn with_ptrace_singlestep_table<R>(
        &self,
        f: impl FnOnce(&mut PtraceSinglestepTable) -> R,
    ) -> R {
        let mut table = self.ptrace.ss_saved_insn.lock();
        let result = f(&mut table);
        self.ptrace
            .ss_saved_insn_present
            .store(!table.breakpoints.is_empty(), Ordering::Release);
        self.ptrace
            .xol_steps_present
            .store(!table.xol_steps.is_empty(), Ordering::Release);
        result
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub(crate) fn with_ptrace_ss_saved_insns<R>(
        &self,
        f: impl FnOnce(&mut BTreeMap<TidNumber, PtraceSinglestepBreakpoint>) -> R,
    ) -> R {
        self.with_ptrace_singlestep_table(|table| f(&mut table.breakpoints))
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub(crate) fn take_ptrace_xol_step(&self, tid: TidNumber) -> Option<PtraceXolStep> {
        if !self.has_any_ptrace_xol_step() {
            return None;
        }
        self.with_ptrace_singlestep_table(|table| table.release_xol_step(tid))
    }

    fn cancel_ptrace_singlestep_breakpoint_for(&self, tid: TidNumber) {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        crate::syscall::ptrace_cancel_singlestep_breakpoint(self, tid);
        #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
        let _ = tid;
    }

    fn cancel_ptrace_singlestep_breakpoints_for(&self, tids: &[TidNumber]) {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        crate::syscall::ptrace_cancel_singlestep_breakpoints(self, tids);
        #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
        let _ = tids;
    }

    fn cancel_all_ptrace_singlestep_breakpoints(&self) {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        crate::syscall::ptrace_cancel_all_singlestep_breakpoints(self);
    }

    #[cfg(axtest)]
    pub(crate) fn ptrace_stop_fp_data_for(&self, tid: TidNumber) -> Option<PtraceStopFpData> {
        self.ptrace.stop_fp_data.lock().get(&tid).copied()
    }
}

/// Captures the current thread's FP/SIMD register state strictly outside all
/// ptrace locks so an aborted stop commit never leaks an FP entry.
#[cfg(target_arch = "riscv64")]
pub(crate) fn capture_current_fp_for_ptrace() -> Option<PtraceStopFpData> {
    let mut fp = ax_cpu::registers::FpState::default();
    fp.save();
    fp.fs = riscv::register::sstatus::read().fs();
    Some(PtraceStopFpData {
        regs: fp.fp,
        fcsr: fp.fcsr,
    })
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn capture_current_fp_for_ptrace() -> Option<PtraceStopFpData> {
    let mut fp = ax_cpu::registers::FpState::default();
    fp.save();
    Some(PtraceStopFpData {
        regs: fp.regs,
        fpcr: fp.fpcr,
        fpsr: fp.fpsr,
    })
}

#[cfg(target_arch = "loongarch64")]
pub(crate) fn capture_current_fp_for_ptrace() -> Option<PtraceStopFpData> {
    let mut fp = ax_cpu::registers::FpuState::default();
    fp.save();
    Some(PtraceStopFpData {
        regs: fp.fp,
        fp_high: fp.fp_high,
        fp_lasx_hi0: fp.fp_lasx_hi0,
        fp_lasx_hi1: fp.fp_lasx_hi1,
        fcc: fp.fcc,
        fcsr: fp.fcsr,
    })
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn capture_current_fp_for_ptrace() -> Option<PtraceStopFpData> {
    let state = ax_runtime::thread::capture_current_user_fp_state()
        .expect("ptrace stop must snapshot FPU state from ordinary current task context");
    Some(PtraceStopFpData(state))
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
pub(crate) fn capture_current_fp_for_ptrace() -> Option<PtraceStopFpData> {
    None
}

/// Restores a previously captured FP/SIMD snapshot onto the current thread
/// outside all ptrace locks.
#[cfg(target_arch = "riscv64")]
pub(crate) fn restore_ptrace_fp_data(fp: PtraceStopFpData, uctx: &mut UserContext) {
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
pub(crate) fn restore_ptrace_fp_data(fp: PtraceStopFpData, _uctx: &mut UserContext) {
    let fp_state = ax_cpu::registers::FpState {
        regs: fp.regs,
        fpcr: fp.fpcr,
        fpsr: fp.fpsr,
    };
    fp_state.restore();
}

#[cfg(target_arch = "loongarch64")]
pub(crate) fn restore_ptrace_fp_data(fp: PtraceStopFpData, _uctx: &mut UserContext) {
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

#[cfg(target_arch = "x86_64")]
pub(crate) fn restore_ptrace_fp_data(PtraceStopFpData(state): PtraceStopFpData, _uctx: &mut UserContext) {
    ax_runtime::thread::replace_current_user_fp_state(state)
        .expect("ptrace resume must restore FPU state in ordinary current task context");
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
pub(crate) fn restore_ptrace_fp_data(_fp: PtraceStopFpData, _uctx: &mut UserContext) {}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::{ProcessPtraceState, PtraceAccessMode, ptrace_may_access_creds};
    use crate::{sync::Mutex, task::Cred};

    #[test]
    fn ptrace_heap_registries_use_sleepable_pi_locks() {
        fn assert_pi_mutex<T>(_: &Mutex<T>) {}
        fn assert_ptrace_lock_types(state: &ProcessPtraceState) {
            assert_pi_mutex(&state.traced_threads);
            assert_pi_mutex(&state.stops);
            assert_pi_mutex(&state.resume_signo);
            assert_pi_mutex(&state.resume_signal_bypass);
            assert_pi_mutex(&state.pending_events.events);
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            assert_pi_mutex(&state.ss_saved_insn);
            assert_pi_mutex(&state.stop_fp_data);
        }

        let _ = assert_ptrace_lock_types as fn(&ProcessPtraceState);
    }

    #[test]
    fn inactive_syscall_and_singlestep_gates_do_not_resolve_tid() {
        let state = ProcessPtraceState::new();
        assert!(
            state
                .syscall_trace_if_active(|| panic!("inactive ptrace work resolved a tid"))
                .is_none()
        );
        assert!(
            state
                .singlestep_if_active(|| panic!("inactive singlestep resolved a tid"))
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
        // runtime, so these assertions prove inactive gates stay lock-free.
        assert!(!state.pending_events.present());
        assert!(!state.has_pending_event_for(tid));
        assert!(!state.has_pending_syscall_event_for(tid));
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        {
            assert!(
                !state
                    .ss_saved_insn_present
                    .load(core::sync::atomic::Ordering::Acquire)
            );
            assert!(
                !state
                    .xol_steps_present
                    .load(core::sync::atomic::Ordering::Acquire)
            );
        }
    }
}

#[cfg(all(test, axtest))]
mod axtests {
    use alloc::sync::Arc;

    use ax_cpu::user::UserContext;

    use super::{
        InitialPtraceStop, ProcessPtraceState, PtraceStopCommit, PtraceStopFpData, PtraceStopKind,
        PtraceStopObservation, PtraceStopRecord, PtraceStopSnapshot, PtraceStopUpdateError,
        PtraceSyscallPhase, SyscallTraceState,
    };
    use crate::{
        signal::{SignalInfo, Signo},
        task::{PidIdentity, ProcessData, TidNumber},
    };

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

        let PtraceStopObservation::Active(snap) =
            state.with_stop_snapshot(tid, PtraceStopRecord::regs_snapshot)
        else {
            panic!("expected active syscall stop snapshot");
        };
        assert_eq!(
            snap.kind,
            PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 39, 0x1234)
        );
    }

    fn make_test_fp_data(tag: u64) -> PtraceStopFpData {
        #[cfg(target_arch = "x86_64")]
        {
            let mut fp = super::capture_current_fp_for_ptrace().expect("x86_64 fp snapshot");
            let mut fx = *fp.0.fxsave_area();
            fx.xmm[0] = tag;
            assert!(fp.0.replace_fxsave_area(fx));
            fp
        }
        #[cfg(target_arch = "riscv64")]
        {
            let mut regs = [0u64; 32];
            regs[0] = tag;
            PtraceStopFpData { regs, fcsr: 0 }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut regs = [0u128; 32];
            regs[0] = u128::from(tag);
            PtraceStopFpData {
                regs,
                fpcr: 0,
                fpsr: 0,
            }
        }
        #[cfg(target_arch = "loongarch64")]
        {
            let mut regs = [0u64; 32];
            regs[0] = tag;
            PtraceStopFpData {
                regs,
                fp_high: [0; 32],
                fp_lasx_hi0: [0; 32],
                fp_lasx_hi1: [0; 32],
                fcc: [0; 8],
                fcsr: 0,
            }
        }
        #[cfg(not(any(
            target_arch = "riscv64",
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "x86_64"
        )))]
        {
            let _ = tag;
            PtraceStopFpData
        }
    }

    fn read_test_fp_tag(fp: PtraceStopFpData) -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            fp.0.fxsave_area().xmm[0]
        }
        #[cfg(target_arch = "riscv64")]
        {
            fp.regs[0]
        }
        #[cfg(target_arch = "aarch64")]
        {
            fp.regs[0] as u64
        }
        #[cfg(target_arch = "loongarch64")]
        {
            fp.regs[0]
        }
        #[cfg(not(any(
            target_arch = "riscv64",
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "x86_64"
        )))]
        {
            let _ = fp;
            0
        }
    }

    #[axtest::axtest]
    fn ptrace_stop_lifecycle_and_same_tid_restop_reject_stale_writeback() {
        use crate::task::{
            PtraceAttachMode, PtraceResumeMode, PtraceStopCommit, new_test_pid_namespace,
            new_test_process_data, new_test_process_identity,
        };

        let namespace = new_test_pid_namespace();
        let (target_id, target_tgid) = new_test_process_identity(&namespace);
        let (tracer_a, tracer_a_tgid) = new_test_process_identity(&namespace);
        let (tracer_b, tracer_b_tgid) = new_test_process_identity(&namespace);
        let tid = TidNumber::from(target_id.root_number());
        let data = new_test_process_data(target_id.clone(), target_tgid);

        // Initially Absent on both trap and tracer-verified projections.
        assert_eq!(
            data.ptrace_stop_trap_snapshot_for(tid),
            PtraceStopObservation::Absent
        );
        assert!(data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .is_none());
        assert!(data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, None)
            .is_none());

        assert!(data.attach_ptrace_thread(&target_id, &tracer_a, PtraceAttachMode::Seize, 0));
        let rel_a = data.prepare_ptrace_stop_for(&target_id).unwrap();

        // Stop A: syscall entry 39 with distinct SP/PC, args, and FP tag.
        let mut uctx_a = UserContext::new(0x401000, 0x7000_1000usize.into(), 0);
        uctx_a.set_sysno(39);
        uctx_a.set_arg0(0xaaaa);
        uctx_a.set_arg1(0x1111);
        let kind_a = PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 39, 0xaaaa);
        let fp_a = make_test_fp_data(0x1111_aaaa);
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &target_id,
                rel_a,
                Signo::SIGTRAP,
                &uctx_a,
                kind_a,
                Some(fp_a),
            ),
            PtraceStopCommit::Committed(_)
        ));

        let token_a = data
            .verify_stopped_ptrace_thread(&target_id, &tracer_a)
            .expect("stop A must verify for tracer_a");
        let (regs_tok_a, snap_a) = data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, Some(token_a))
            .expect("stop A regs snapshot must succeed");
        assert_eq!(regs_tok_a, token_a);
        assert_eq!(snap_a.kind, kind_a);
        assert_eq!(snap_a.uctx.ip(), 0x401000);
        assert_eq!(snap_a.uctx.sp(), 0x7000_1000);
        let (fp_tok_a, got_fp_a) = data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, Some(token_a))
            .expect("stop A fp snapshot must succeed");
        assert_eq!(fp_tok_a, token_a);
        assert_eq!(read_test_fp_tag(got_fp_a), 0x1111_aaaa);

        // Resume A -> Resuming rejects reads/writes; then tracee consumes stop & FP.
        assert!(data.resume_ptrace_thread(&target_id, &tracer_a, PtraceResumeMode::Cont, 0));
        assert_eq!(
            data.ptrace_stop_trap_snapshot_for(tid),
            PtraceStopObservation::Resuming
        );
        assert!(data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .is_none());
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_a),
                |_, _| Ok(()),
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_a),
                |fp| {
                    *fp = make_test_fp_data(0xdead_0001);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );

        // Tracee takes resume state (removing both stop record and FP entry).
        let (_resumed_uctx, taken_fp, _) = data
            .take_ptrace_stop_resume_state_for(tid, rel_a)
            .expect("tracee must consume stop A");
        assert_eq!(read_test_fp_tag(taken_fp.expect("FP must be taken")), 0x1111_aaaa);
        assert!(data.ptrace_stop_fp_data_for(tid).is_none());

        // Late FP write-back after FP was taken MUST fail AND MUST NOT resurrect stop_fp_data.
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_a),
                |fp| {
                    *fp = make_test_fp_data(0xdead_0002);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                None,
                |fp| {
                    *fp = make_test_fp_data(0xdead_0003);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert!(
            data.ptrace_stop_fp_data_for(tid).is_none(),
            "failed late FP write-back must never resurrect stop_fp_data"
        );

        // Same-TID re-stop B under same relation: distinct syscall 63, SP/PC, args, FP, stop_id.
        let mut uctx_b = UserContext::new(0x402000, 0x7000_2000usize.into(), 0);
        uctx_b.set_sysno(63);
        uctx_b.set_arg0(0xbbbb);
        uctx_b.set_arg1(0x2222);
        let kind_b = PtraceStopKind::syscall(PtraceSyscallPhase::Exit, 63, 0xbbbb);
        let fp_b = make_test_fp_data(0x2222_bbbb);
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &target_id,
                rel_a,
                Signo::SIGTRAP,
                &uctx_b,
                kind_b,
                Some(fp_b),
            ),
            PtraceStopCommit::Committed(_)
        ));

        let (token_b, snap_b) = data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B regs snapshot must succeed");
        assert_ne!(token_b, token_a);
        assert_eq!(snap_b.kind, kind_b);
        assert_eq!(snap_b.uctx.ip(), 0x402000);
        assert_eq!(snap_b.uctx.sp(), 0x7000_2000);

        // Stale read and write-back carrying stop A's token MUST fail and leave stop B intact.
        assert!(data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, Some(token_a))
            .is_none());
        assert!(data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, Some(token_a))
            .is_none());
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_a),
                |uctx, kind| {
                    *uctx = uctx_a;
                    *kind = kind_a;
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::StaleStop)
        );
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_a),
                |fp| {
                    *fp = make_test_fp_data(0xdead_0004);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::StaleStop)
        );
        let (after_stale_tok, after_stale) = data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B must remain Active after stale write rejection");
        assert_eq!(after_stale_tok, token_b);
        assert_eq!(after_stale.kind, kind_b);
        assert_eq!(after_stale.uctx.ip(), 0x402000);
        assert_eq!(after_stale.uctx.arg0(), 0xbbbb);
        let (_, after_stale_fp) = data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B FP must remain intact");
        assert_eq!(read_test_fp_tag(after_stale_fp), 0x2222_bbbb);

        // Validation failure inside GPR and FP updates must perform ZERO partial commit.
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer(
                &target_id,
                &tracer_a,
                Some(token_b),
                |uctx, kind| {
                    uctx.set_arg0(0xdead);
                    *kind = PtraceStopKind::Signal;
                    Err(42u32)
                },
            ),
            Err(PtraceStopUpdateError::Invalid(42u32))
        );
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer(
                &target_id,
                &tracer_a,
                Some(token_b),
                |fp| {
                    *fp = make_test_fp_data(0xdead_0005);
                    Err(99u32)
                },
            ),
            Err(PtraceStopUpdateError::Invalid(99u32))
        );
        let (after_invalid_tok, after_invalid) = data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B must remain Active after invalid write rejection");
        assert_eq!(after_invalid_tok, token_b);
        assert_eq!(after_invalid.kind, kind_b);
        assert_eq!(after_invalid.uctx.arg0(), 0xbbbb);
        let (_, after_invalid_fp) = data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B FP must remain intact after invalid write");
        assert_eq!(read_test_fp_tag(after_invalid_fp), 0x2222_bbbb);

        // Valid GPR write-back advances revision; valid FP write-back advances revision again.
        let token_b2 = data
            .update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_b),
                |uctx, _| {
                    uctx.set_retval(0x4242);
                    Ok(())
                },
            )
            .unwrap();
        assert_ne!(token_b2, token_b);
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_b),
                |uctx, _| {
                    uctx.set_retval(0x9999);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::StaleStop)
        );
        let token_b3 = data
            .update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_b2),
                |fp| {
                    *fp = make_test_fp_data(0x3333_cccc);
                    Ok(())
                },
            )
            .unwrap();
        assert_ne!(token_b3, token_b2);
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_b2),
                |fp| {
                    *fp = make_test_fp_data(0xdead_0006);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::StaleStop)
        );
        let (final_b_tok, final_b) = data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B must remain Active after valid updates");
        assert_eq!(final_b_tok, token_b3);
        assert_eq!(final_b.uctx.retval(), 0x4242);
        assert_eq!(final_b.kind, kind_b);
        let (_, final_b_fp) = data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, None)
            .expect("stop B FP must reflect committed value");
        assert_eq!(read_test_fp_tag(final_b_fp), 0x3333_cccc);

        // Detach tracer_a, consume stop B, re-attach tracer_b, and commit stop C.
        assert!(data.detach_ptrace_thread(&target_id, &tracer_a, 0));
        assert!(data.take_ptrace_stop_resume_state_for(tid, rel_a).is_some());
        assert!(data.ptrace_stop_fp_data_for(tid).is_none());
        assert!(data.attach_ptrace_thread(&target_id, &tracer_b, PtraceAttachMode::Seize, 0));
        let rel_b = data.prepare_ptrace_stop_for(&target_id).unwrap();
        assert_ne!(rel_b, rel_a);
        let mut uctx_c = UserContext::new(0x403000, 0x7000_3000usize.into(), 0);
        uctx_c.set_arg0(0xcccc);
        let fp_c = make_test_fp_data(0x4444_dddd);
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &target_id,
                rel_b,
                Signo::SIGSTOP,
                &uctx_c,
                PtraceStopKind::Signal,
                Some(fp_c),
            ),
            PtraceStopCommit::Committed(_)
        ));

        // Old tracer_a (with stale token OR without token) MUST NOT read or mutate stop C.
        assert!(data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, Some(token_b3))
            .is_none());
        assert!(data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_a, None)
            .is_none());
        assert!(data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, Some(token_b3))
            .is_none());
        assert!(data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_a, None)
            .is_none());
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_a,
                Some(token_b3),
                |uctx, _| {
                    uctx.set_arg0(0xbad1);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_a,
                None,
                |uctx, _| {
                    uctx.set_arg0(0xbad2);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_a,
                None,
                |fp| {
                    *fp = make_test_fp_data(0xbad3);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        // Even tracer_b presenting tracer_a's stale token MUST be rejected.
        assert_eq!(
            data.update_ptrace_stop_user_regs_for_tracer::<()>(
                &target_id,
                &tracer_b,
                Some(token_b3),
                |uctx, _| {
                    uctx.set_arg0(0xbad4);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::StaleStop)
        );
        // Stop C remains untouched and writable by tracer_b.
        let (_, snap_c) = data
            .ptrace_stop_regs_snapshot_for_tracer(&target_id, &tracer_b, None)
            .expect("tracer_b must read stop C");
        assert_eq!(snap_c.uctx.arg0(), 0xcccc);
        let (_, got_fp_c) = data
            .ptrace_stop_fp_data_for_tracer(&target_id, &tracer_b, None)
            .expect("tracer_b must read stop C FP");
        assert_eq!(read_test_fp_tag(got_fp_c), 0x4444_dddd);

        // Clean up active stop with no FP entry: late FP update on a no-FP stop fails without inserting.
        assert!(data.detach_ptrace_thread(&target_id, &tracer_b, 0));
        assert!(data.take_ptrace_stop_resume_state_for(tid, rel_b).is_some());
        assert!(data.attach_ptrace_thread(&target_id, &tracer_b, PtraceAttachMode::Seize, 0));
        let rel_b2 = data.prepare_ptrace_stop_for(&target_id).unwrap();
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &target_id,
                rel_b2,
                Signo::SIGSTOP,
                &uctx_c,
                PtraceStopKind::Signal,
                None,
            ),
            PtraceStopCommit::Committed(_)
        ));
        assert_eq!(
            data.update_ptrace_stop_fp_data_for_tracer::<()>(
                &target_id,
                &tracer_b,
                None,
                |fp| {
                    *fp = make_test_fp_data(0xbad5);
                    Ok(())
                },
            ),
            Err(PtraceStopUpdateError::NotActive)
        );
        assert!(data.ptrace_stop_fp_data_for(tid).is_none());

        data.remove_ptraced_thread(&target_id);
        tracer_a.mark_task_exited().complete();
        tracer_a_tgid.release();
        tracer_b.mark_task_exited().complete();
        tracer_b_tgid.release();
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

    #[axtest::axtest]
    fn per_tid_ptrace_membership_isolates_siblings_and_cleans_up_lifecycle() {
        use crate::task::{
            PtraceAttachMode, PtraceStopCommit, PtraceWaitAction, TidNumber,
            new_test_pid_namespace, new_test_process_data, new_test_process_identity,
        };

        let namespace = new_test_pid_namespace();
        let (leader_id, leader_tgid) = new_test_process_identity(&namespace);
        let (worker_id, worker_tgid) = new_test_process_identity(&namespace);
        let (child_id, child_tgid) = new_test_process_identity(&namespace);
        let (tracer_id, tracer_tgid) = new_test_process_identity(&namespace);
        let (other_tracer_id, other_tracer_tgid) = new_test_process_identity(&namespace);

        let leader_tid = TidNumber::from(leader_id.root_number());
        let worker_tid = TidNumber::from(worker_id.root_number());
        let child_tid = TidNumber::from(child_id.root_number());

        const TEST_PTRACE_O_TRACECLONE: usize = 1 << 3;
        let data = new_test_process_data(leader_id.clone(), leader_tgid);
        let uctx = UserContext::new(0x401000, 0x7000_1000usize.into(), 0);

        // 1. Seizing the leader authorizes ONLY the leader's PidIdentity.
        assert!(data.attach_ptrace_thread(
            &leader_id,
            &tracer_id,
            PtraceAttachMode::Seize,
            TEST_PTRACE_O_TRACECLONE,
        ));
        assert!(data.is_thread_ptraced(&leader_id));
        assert!(data.is_thread_ptraced_by(&leader_id, &tracer_id));
        assert!(!data.is_thread_ptraced_by(&leader_id, &other_tracer_id));
        assert_eq!(
            data.queue_ptrace_interrupt_for(&worker_id, &tracer_id),
            Err(crate::Errno::ESRCH)
        );
        // Untraced sibling in the same ProcessData must NOT be traced.
        assert!(!data.is_thread_ptraced(&worker_id));
        assert!(!data.is_thread_ptraced_by(&worker_id, &tracer_id));
        assert!(data.ptrace_tracer_for_thread(&worker_id).is_none());
        // Merely attaching a sibling must keep per-mode fast-path gates false
        // so untraced siblings and PTRACE_CONT tracees take zero mutex locks.
        assert!(
            data.ptrace
                .syscall_trace_if_active(|| {
                    panic!("unarmed syscall trace gate must not resolve tid")
                })
                .is_none()
        );
        assert!(
            data.singlestep_if_active(|| {
                panic!("unarmed singlestep gate must not resolve tid")
            })
            .is_none()
        );
        assert!(data.has_any_ptraced_thread());

        // 2. Inherited tracing atomically registers child_id and publishes its initial stop.
        let inheritance = data
            .prepare_ptrace_clone_inheritance(
                &leader_id,
                crate::syscall::ptrace::PTRACE_O_TRACECLONE,
                crate::syscall::ptrace::PTRACE_EVENT_CLONE,
            )
            .expect("leader with PTRACE_O_TRACECLONE must prepare inheritance");
        assert!(data.commit_ptrace_clone_inheritance(&inheritance, &data, &child_id, &uctx));
        assert!(data.is_thread_ptraced_by(&child_id, &tracer_id));
        assert!(matches!(
            data.inspect_initial_ptrace_stop_for(&child_id),
            InitialPtraceStop::Stopped { .. }
        ));
        assert!(data.has_ptrace_pending_event_for(leader_tid));
        assert!(
            data.ptrace_wait_stop_for_tracer(&other_tracer_id, Some(child_tid), PtraceWaitAction::Observe)
                .is_none()
        );
        assert!(
            data.ptrace_wait_stop_for_tracer(&tracer_id, Some(child_tid), PtraceWaitAction::Observe)
                .is_some()
        );

        // 3. Detaching the leader removes ONLY the leader without disturbing child_id.
        let leader_rel = data.prepare_ptrace_stop_for(&leader_id).unwrap();
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &leader_id,
                leader_rel,
                Signo::SIGTRAP,
                &uctx,
                PtraceStopKind::Signal,
                None,
            ),
            PtraceStopCommit::Committed(_)
        ));
        assert!(data.detach_ptrace_thread(&leader_id, &tracer_id, 0));
        assert!(!data.is_thread_ptraced(&leader_id));
        assert!(data.is_thread_ptraced_by(&child_id, &tracer_id));
        assert!(data.has_any_ptraced_thread());
        assert!(matches!(
            data.inspect_initial_ptrace_stop_for(&child_id),
            InitialPtraceStop::Stopped { .. }
        ));
        // Consume the leader's resuming stop record just as wait_ptrace_resume does.
        assert!(data.take_ptrace_stop_resume_state_for(leader_tid, leader_rel).is_some());

        // 4. Thread exit removes an exiting traced thread and clears traced_present.
        data.remove_ptraced_thread(&child_id);
        assert!(!data.is_thread_ptraced(&child_id));
        assert!(!data.has_any_ptraced_thread());
        assert!(!data.has_ptrace_stop(child_tid));

        // 5. Tracer exit detaches all threads owned by that tracer without
        // disturbing another tracer's thread in the same process.
        assert!(data.attach_ptrace_thread(
            &leader_id,
            &tracer_id,
            PtraceAttachMode::Attach,
            0,
        ));
        assert!(data.attach_ptrace_thread(
            &worker_id,
            &other_tracer_id,
            PtraceAttachMode::Seize,
            0,
        ));
        let leader_rel2 = data.prepare_ptrace_stop_for(&leader_id).unwrap();
        let worker_rel = data.prepare_ptrace_stop_for(&worker_id).unwrap();
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &leader_id,
                leader_rel2,
                Signo::SIGSTOP,
                &uctx,
                PtraceStopKind::Signal,
                None,
            ),
            PtraceStopCommit::Committed(_)
        ));
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &worker_id,
                worker_rel,
                Signo::SIGSTOP,
                &uctx,
                PtraceStopKind::Signal,
                None,
            ),
            PtraceStopCommit::Committed(_)
        ));
        data.detach_all_ptraced_threads_of(&tracer_id);
        assert!(!data.is_thread_ptraced(&leader_id));
        assert!(!data.has_ptrace_stop(leader_tid));
        assert!(data.is_thread_ptraced_by(&worker_id, &other_tracer_id));
        assert!(matches!(
            data.inspect_initial_ptrace_stop_for(&worker_id),
            InitialPtraceStop::Stopped { .. }
        ));
        data.detach_all_ptraced_threads_of(&other_tracer_id);
        assert!(!data.has_any_ptraced_thread());
        assert!(!data.has_ptrace_stop(worker_tid));

        // 6. Per-TID single-step intent isolation: resuming threads A and B
        //    concurrently with PTRACE_SINGLESTEP preserves both intents,
        //    completing either one leaves the other active (in both orders),
        //    mode changes/detach on A do not disturb B, and inherited children
        //    do not inherit the parent's one-shot single-step intent.
        assert!(data.attach_ptrace_thread(
            &leader_id,
            &tracer_id,
            PtraceAttachMode::Seize,
            TEST_PTRACE_O_TRACECLONE,
        ));
        assert!(data.attach_ptrace_thread(
            &worker_id,
            &tracer_id,
            PtraceAttachMode::Seize,
            0,
        ));
        let stop_both = |data: &crate::task::ProcessData| {
            let rel_a = data.prepare_ptrace_stop_for(&leader_id).unwrap();
            let rel_b = data.prepare_ptrace_stop_for(&worker_id).unwrap();
            assert!(matches!(
                data.commit_ptrace_stop_for(
                    &leader_id,
                    rel_a,
                    Signo::SIGTRAP,
                    &uctx,
                    PtraceStopKind::Signal,
                    None,
                ),
                PtraceStopCommit::Committed(_)
            ));
            assert!(matches!(
                data.commit_ptrace_stop_for(
                    &worker_id,
                    rel_b,
                    Signo::SIGTRAP,
                    &uctx,
                    PtraceStopKind::Signal,
                    None,
                ),
                PtraceStopCommit::Committed(_)
            ));
            (rel_a, rel_b)
        };

        // Order 1: resume A then B with SINGLESTEP; complete A first -> B stays active.
        let (ss_rel_a, ss_rel_b) = stop_both(&data);
        assert!(data.resume_ptrace_thread(
            &leader_id,
            &tracer_id,
            crate::task::PtraceResumeMode::Singlestep,
            0,
        ));
        assert!(data.resume_ptrace_thread(
            &worker_id,
            &tracer_id,
            crate::task::PtraceResumeMode::Singlestep,
            0,
        ));
        assert!(data.take_ptrace_stop_resume_state_for(leader_tid, ss_rel_a).is_some());
        assert!(data.take_ptrace_stop_resume_state_for(worker_tid, ss_rel_b).is_some());
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            Some(worker_tid)
        );
        assert_eq!(
            data.singlestep_if_active(|| (child_tid, child_id.clone())),
            None
        );
        // Inherited child cloned while parent A has pending Singlestep must NOT inherit it.
        let inherit_ss = data
            .prepare_ptrace_clone_inheritance(
                &leader_id,
                TEST_PTRACE_O_TRACECLONE,
                crate::syscall::ptrace::PTRACE_EVENT_CLONE,
            )
            .expect("leader must prepare clone inheritance");
        assert!(data.commit_ptrace_clone_inheritance(&inherit_ss, &data, &child_id, &uctx));
        assert_eq!(
            data.singlestep_if_active(|| (child_tid, child_id.clone())),
            None
        );
        data.remove_ptraced_thread(&child_id);
        // Complete A: only A clears; B remains active.
        data.clear_ptrace_singlestep_for(&leader_id);
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            Some(worker_tid)
        );
        data.clear_ptrace_singlestep_for(&worker_id);
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            None
        );

        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        assert_shared_singlestep_breakpoints_on_mapped_code(
            &data,
            &leader_id,
            &worker_id,
            &tracer_id,
            &uctx,
        );
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert_hardware_singlestep_thread_isolation(&data, leader_tid, worker_tid, &uctx);

        // Order 2 (swapped): resume B then A with SINGLESTEP; complete B first -> A stays active.
        let (ss_rel_a2, ss_rel_b2) = stop_both(&data);
        assert!(data.resume_ptrace_thread(
            &worker_id,
            &tracer_id,
            crate::task::PtraceResumeMode::Singlestep,
            0,
        ));
        assert!(data.resume_ptrace_thread(
            &leader_id,
            &tracer_id,
            crate::task::PtraceResumeMode::Singlestep,
            0,
        ));
        assert!(data.take_ptrace_stop_resume_state_for(worker_tid, ss_rel_b2).is_some());
        assert!(data.take_ptrace_stop_resume_state_for(leader_tid, ss_rel_a2).is_some());
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            Some(worker_tid)
        );
        data.clear_ptrace_singlestep_for(&worker_id);
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            None
        );
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );
        // Resuming B with SYSCALL or detaching B must not disturb A's Singlestep.
        let rel_b3 = data.prepare_ptrace_stop_for(&worker_id).unwrap();
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &worker_id,
                rel_b3,
                Signo::SIGTRAP,
                &uctx,
                PtraceStopKind::Signal,
                None,
            ),
            PtraceStopCommit::Committed(_)
        ));
        assert!(data.resume_ptrace_thread(
            &worker_id,
            &tracer_id,
            crate::task::PtraceResumeMode::Syscall,
            0,
        ));
        assert!(data.take_ptrace_stop_resume_state_for(worker_tid, rel_b3).is_some());
        assert_eq!(
            data.ptrace_syscall_trace_state_for(&worker_id),
            SyscallTraceState::Entry
        );
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );
        data.remove_ptraced_thread(&worker_id);
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );
        data.remove_ptraced_thread(&leader_id);
        assert!(!data.has_any_ptraced_thread());

        worker_id.mark_task_exited().complete();
        worker_tgid.release();
        child_id.mark_task_exited().complete();
        child_tgid.release();
        tracer_id.mark_task_exited().complete();
        tracer_tgid.release();
        other_tracer_id.mark_task_exited().complete();
        other_tracer_tgid.release();
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn assert_hardware_singlestep_thread_isolation(
        data: &ProcessData,
        leader_tid: TidNumber,
        worker_tid: TidNumber,
        base_uctx: &UserContext,
    ) {
        use crate::syscall::ptrace::ptrace_setup_singlestep;

        let mut uctx_a = *base_uctx;
        let mut uctx_b = *base_uctx;
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        assert!(uctx_a.has_interruptible_user_return_mode());
        #[cfg(target_arch = "aarch64")]
        {
            assert!(uctx_a.is_single_step_enabled());
            assert!(!uctx_b.is_single_step_enabled());
            assert_eq!(uctx_a.user_visible_spsr(), base_uctx.user_visible_spsr());
        }
        #[cfg(target_arch = "x86_64")]
        {
            assert_ne!(uctx_a.rflags & (1 << 8), 0);
            assert_eq!(uctx_b.rflags & (1 << 8), 0);
        }
        assert!(uctx_a.clear_single_step_after_debug());
        assert!(!uctx_a.clear_single_step_after_debug());
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);
        assert!(uctx_b.clear_single_step_after_debug());
        assert!(!uctx_a.clear_single_step_after_debug());
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    fn assert_shared_singlestep_breakpoints_on_mapped_code(
        data: &ProcessData,
        leader_id: &Arc<PidIdentity>,
        worker_id: &Arc<PidIdentity>,
        tracer_id: &Arc<PidIdentity>,
        base_uctx: &UserContext,
    ) {
        use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
        use ax_mm::paging::MappingFlags;

        use crate::{
            StarryError,
            mm::{MappingOperation, MappingPermissions},
            sync::Mutex,
            syscall::ptrace::{
                PtraceReturnPrep, PtraceXolReturnAction, SINGLESTEP_BREAKPOINT_INSN,
                SINGLESTEP_BREAKPOINT_LEN, ptrace_complete_singlestep_breakpoint_if_at_ip,
                ptrace_complete_singlestep_breakpoint_if_at_ip_with, ptrace_handle_xol_return,
                ptrace_is_foreign_singlestep_breakpoint_at_ip, ptrace_prepare_return_to_user,
                ptrace_setup_singlestep,
            },
            task::PtraceResumeMode,
        };

        fn assert_pi_mutex<T>(_: &Mutex<T>) {}
        assert_pi_mutex(&data.ptrace.ss_saved_insn);

        #[cfg(target_arch = "riscv64")]
        const STEP_INSN: u32 = 0x0000_0013; // 4-byte NOP (next PC = pc + 4)
        #[cfg(target_arch = "riscv64")]
        const ORIG_TARGET_INSN: u32 = 0x0010_0513; // ADDI a0, x0, 1
        #[cfg(target_arch = "riscv64")]
        const ORIG_SLOT: usize = (ORIG_TARGET_INSN as u16) as usize;
        #[cfg(target_arch = "riscv64")]
        const ALT_TARGET_INSN: u32 = 0x0020_0593; // ADDI a1, x0, 2 (distinct low 16 bits)
        #[cfg(target_arch = "riscv64")]
        const ALT_SLOT: usize = (ALT_TARGET_INSN as u16) as usize;
        #[cfg(target_arch = "riscv64")]
        const PCREL_TARGET_INSN: u32 = 0x0000_1517; // AUIPC a0, 1 (a0 = pc + 0x1000)
        #[cfg(target_arch = "riscv64")]
        const PCREL_SLOT: usize = (PCREL_TARGET_INSN as u16) as usize;
        #[cfg(target_arch = "riscv64")]
        const PCREL_DELTA: usize = 0x1000;

        #[cfg(target_arch = "loongarch64")]
        const STEP_INSN: u32 = 0x0340_0000; // NOP (next PC = pc + 4)
        #[cfg(target_arch = "loongarch64")]
        const ORIG_TARGET_INSN: u32 = 0x0280_0404; // ADDI.W r4, r0, 1
        #[cfg(target_arch = "loongarch64")]
        const ORIG_SLOT: usize = ORIG_TARGET_INSN as usize;
        #[cfg(target_arch = "loongarch64")]
        const ALT_TARGET_INSN: u32 = 0x0280_0804; // ADDI.W r4, r0, 2
        #[cfg(target_arch = "loongarch64")]
        const ALT_SLOT: usize = ALT_TARGET_INSN as usize;
        #[cfg(target_arch = "loongarch64")]
        const PCREL_TARGET_INSN: u32 = 0x1800_0084; // PCADDI r4, 4 (r4 = pc + 16)
        #[cfg(target_arch = "loongarch64")]
        const PCREL_SLOT: usize = PCREL_TARGET_INSN as usize;
        #[cfg(target_arch = "loongarch64")]
        const PCREL_DELTA: usize = 16;

        let leader_tid = TidNumber::from(leader_id.root_number());
        let worker_tid = TidNumber::from(worker_id.root_number());

        let flags =
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE | MappingFlags::USER;
        let perms = MappingPermissions {
            current: flags,
            reported: flags,
            maximum: flags,
        };

        let code_va = {
            let aspace = data.pin_aspace().expect("test process must have aspace");
            let mut aspace = aspace.lock();
            let va = aspace
                .find_free_area(
                    aspace.base(),
                    PAGE_SIZE_4K,
                    VirtAddrRange::new(aspace.base(), aspace.end()),
                    PAGE_SIZE_4K,
                )
                .expect("allocate user code page");
            aspace
                .map_with_permissions(
                    va,
                    PAGE_SIZE_4K,
                    perms,
                    true,
                    MappingOperation::new_alloc(va, PAGE_SIZE_4K, "[ptrace-ss-test]"),
                )
                .expect("map user code page");
            va
        };

        let pc = code_va.as_usize();
        let target_x = pc + 4;
        let native_pc = pc + 0x20;
        let native_x = native_pc + 4;

        let write_u32 = |addr: usize, word: u32| {
            let aspace = data.pin_aspace().expect("test aspace");
            let mut aspace = aspace.lock();
            aspace
                .write(VirtAddr::from_usize(addr), &word.to_ne_bytes())
                .expect("write instruction word");
        };
        let write_slot = |addr: usize, slot: usize| {
            let aspace = data.pin_aspace().expect("test aspace");
            let mut aspace = aspace.lock();
            #[cfg(target_arch = "riscv64")]
            aspace
                .write(VirtAddr::from_usize(addr), &(slot as u16).to_ne_bytes())
                .expect("write 16-bit slot");
            #[cfg(target_arch = "loongarch64")]
            aspace
                .write(VirtAddr::from_usize(addr), &(slot as u32).to_ne_bytes())
                .expect("write 32-bit slot");
        };
        let read_slot = |addr: usize| -> usize {
            let aspace = data.pin_aspace().expect("test aspace");
            let aspace = aspace.lock();
            #[cfg(target_arch = "riscv64")]
            {
                let mut bytes = [0u8; core::mem::size_of::<u16>()];
                aspace
                    .read(VirtAddr::from_usize(addr), &mut bytes)
                    .expect("read 16-bit slot");
                usize::from(u16::from_ne_bytes(bytes))
            }
            #[cfg(target_arch = "loongarch64")]
            {
                let mut bytes = [0u8; core::mem::size_of::<u32>()];
                aspace
                    .read(VirtAddr::from_usize(addr), &mut bytes)
                    .expect("read 32-bit slot");
                u32::from_ne_bytes(bytes) as usize
            }
        };

        write_u32(pc, STEP_INSN);
        write_u32(target_x, ORIG_TARGET_INSN);
        write_u32(native_pc, STEP_INSN);
        write_slot(native_x, SINGLESTEP_BREAKPOINT_INSN);

        let resume_with = |target: &Arc<PidIdentity>, mode: PtraceResumeMode| {
            let tid = TidNumber::from(target.root_number());
            let rel = data.prepare_ptrace_stop_for(target).unwrap();
            assert!(matches!(
                data.commit_ptrace_stop_for(
                    target,
                    rel,
                    Signo::SIGTRAP,
                    base_uctx,
                    PtraceStopKind::Signal,
                    None,
                ),
                PtraceStopCommit::Committed(_)
            ));
            assert!(data.resume_ptrace_thread(target, tracer_id, mode, 0));
            assert!(data.take_ptrace_stop_resume_state_for(tid, rel).is_some());
        };

        // Order AB: both A and B occupy target_x; A completes first -> BRK stays;
        // B completes second -> original instruction restored.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        resume_with(worker_id, PtraceResumeMode::Singlestep);
        let mut uctx_a = *base_uctx;
        let mut uctx_b = *base_uctx;
        uctx_a.set_ip(pc);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        // Re-setup on A while B shares target_x must preserve the planted breakpoint.
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_a.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_a,
        ));
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            Some(worker_tid)
        );
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(data.has_any_ptrace_ss_saved_insn());

        // With B still frozen armed at target_x, resuming A with PTRACE_CONT
        // must step A over B's temporary breakpoint out-of-line without
        // removing B's breakpoint or delivering a duplicate SIGTRAP.
        assert!(ptrace_is_foreign_singlestep_breakpoint_at_ip(
            data, leader_tid, &uctx_a
        ));
        assert_eq!(
            ptrace_prepare_return_to_user(data, leader_id, leader_tid, &mut uctx_a, false),
            PtraceReturnPrep::XolArmed
        );
        let xol_slot_va = uctx_a.ip();
        assert_ne!(xol_slot_va, target_x);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        {
            let aspace = data.pin_aspace().expect("test aspace");
            let aspace = aspace.lock();
            let mut copied = [0u8; 4];
            aspace
                .read(VirtAddr::from_usize(xol_slot_va), &mut copied)
                .expect("read XOL slot original insn");
            assert_eq!(u32::from_ne_bytes(copied), ORIG_TARGET_INSN);
        }
        assert_eq!(read_slot(xol_slot_va + 4), SINGLESTEP_BREAKPOINT_INSN);
        uctx_a.set_ip(xol_slot_va + 4);
        assert_eq!(
            ptrace_handle_xol_return(
                data,
                leader_id,
                leader_tid,
                &mut uctx_a,
                ax_cpu::user::ExceptionKind::Breakpoint,
                false,
            ),
            PtraceXolReturnAction::Continue
        );
        assert_eq!(uctx_a.ip(), target_x + 4);
        assert!(!data.has_any_ptrace_xol_step());
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        // Resuming A at target_x with another PTRACE_SINGLESTEP while B stays
        // armed must step A once via XOL and produce exactly one stop at X+4.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_a.set_ip(target_x);
        assert_eq!(
            ptrace_prepare_return_to_user(data, leader_id, leader_tid, &mut uctx_a, true),
            PtraceReturnPrep::XolArmed
        );
        let xol_step_va = uctx_a.ip();
        assert_ne!(xol_step_va, target_x);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        uctx_a.set_ip(xol_step_va + 4);
        assert_eq!(
            ptrace_handle_xol_return(
                data,
                leader_id,
                leader_tid,
                &mut uctx_a,
                ax_cpu::user::ExceptionKind::Breakpoint,
                false,
            ),
            PtraceXolReturnAction::SingleStepStop
        );
        assert_eq!(uctx_a.ip(), target_x + 4);
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );
        assert!(!data.has_any_ptrace_xol_step());
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_b.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            worker_id,
            &mut uctx_b,
        ));
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            None
        );
        assert_eq!(read_slot(target_x), ORIG_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());

        // Order BA: both A and B occupy target_x; B completes first -> BRK stays;
        // A completes second -> original instruction restored.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        resume_with(worker_id, PtraceResumeMode::Singlestep);
        uctx_a.set_ip(pc);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_b.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            worker_id,
            &mut uctx_b,
        ));
        assert_eq!(
            data.singlestep_if_active(|| (worker_tid, worker_id.clone())),
            None
        );
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(data.has_any_ptrace_ss_saved_insn());

        // Order BA mirror: with A still frozen armed at target_x, resume B
        // with PTRACE_CONT over a PC-relative instruction? First verify normal
        // XOL CONT for B, then verify B's completion leaves A intact.
        assert_eq!(
            ptrace_prepare_return_to_user(data, worker_id, worker_tid, &mut uctx_b, false),
            PtraceReturnPrep::XolArmed
        );
        let b_xol_va = uctx_b.ip();
        assert_ne!(b_xol_va, target_x);
        uctx_b.set_ip(b_xol_va + 4);
        assert_eq!(
            ptrace_handle_xol_return(
                data,
                worker_id,
                worker_tid,
                &mut uctx_b,
                ax_cpu::user::ExceptionKind::Breakpoint,
                false,
            ),
            PtraceXolReturnAction::Continue
        );
        assert_eq!(uctx_b.ip(), target_x + 4);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_a.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_a,
        ));
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );
        assert_eq!(read_slot(target_x), ORIG_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());

        // Cancellation path: resuming B with Syscall drops only B's occupancy
        // while keeping BRK for A; resuming A with Cont restores original insn.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        resume_with(worker_id, PtraceResumeMode::Singlestep);
        uctx_a.set_ip(pc);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        resume_with(worker_id, PtraceResumeMode::Syscall);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(data.has_any_ptrace_ss_saved_insn());

        resume_with(leader_id, PtraceResumeMode::Cont);
        assert_eq!(read_slot(target_x), ORIG_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());

        // PC-relative instruction at target_x with B frozen armed: resuming A
        // with CONT or SINGLESTEP emulates the PC-relative instruction in place
        // with the original PC, updating the destination register and PC while
        // keeping B's temporary breakpoint armed.
        write_u32(target_x, PCREL_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        resume_with(worker_id, PtraceResumeMode::Singlestep);
        uctx_a = *base_uctx;
        uctx_b = *base_uctx;
        uctx_a.set_ip(pc);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);
        uctx_a.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_a,
        ));
        assert_eq!(
            ptrace_prepare_return_to_user(data, leader_id, leader_tid, &mut uctx_a, false),
            PtraceReturnPrep::NoForeignBreakpoint
        );
        assert_eq!(uctx_a.ip(), target_x + 4);
        assert_eq!(uctx_a.arg0(), target_x.wrapping_add(PCREL_DELTA));
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_a = *base_uctx;
        uctx_a.set_ip(target_x);
        assert_eq!(
            ptrace_prepare_return_to_user(data, leader_id, leader_tid, &mut uctx_a, true),
            PtraceReturnPrep::EmulatedStepStop
        );
        assert_eq!(uctx_a.ip(), target_x + 4);
        assert_eq!(uctx_a.arg0(), target_x.wrapping_add(PCREL_DELTA));
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_b.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            worker_id,
            &mut uctx_b,
        ));
        assert_eq!(read_slot(target_x), PCREL_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        write_u32(target_x, ORIG_TARGET_INSN);

        // Control: native BRK with no internal holder must neither acquire an
        // internal occupancy nor be overwritten on breakpoint arrival or
        // treated as a foreign temporary breakpoint.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        let mut uctx_native = *base_uctx;
        uctx_native.set_ip(native_pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_native);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        assert_eq!(read_slot(native_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_native.set_ip(native_x);
        assert!(!ptrace_is_foreign_singlestep_breakpoint_at_ip(
            data,
            leader_tid,
            &uctx_native,
        ));
        assert_eq!(
            ptrace_prepare_return_to_user(data, leader_id, leader_tid, &mut uctx_native, false),
            PtraceReturnPrep::NoForeignBreakpoint
        );
        assert!(!ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_native,
        ));
        assert_eq!(read_slot(native_x), SINGLESTEP_BREAKPOINT_INSN);
        data.clear_ptrace_singlestep_for(leader_id);

        let remap_code_page = |label: &'static str| {
            let aspace = data.pin_aspace().expect("test aspace");
            let mut aspace = aspace.lock();
            aspace
                .unmap(code_va, PAGE_SIZE_4K)
                .expect("unmap old code page");
            aspace
                .map_with_permissions(
                    code_va,
                    PAGE_SIZE_4K,
                    perms,
                    true,
                    MappingOperation::new_alloc(code_va, PAGE_SIZE_4K, label),
                )
                .expect("map replacement code page at same VA");
        };

        // Remap case 1: unmap + new mapping at the same VA carrying a different
        // normal instruction. Both completion and cancellation must drop stale
        // occupancy without overwriting the new mapping.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        let mut uctx_remap = *base_uctx;
        uctx_remap.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_remap);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(data.has_any_ptrace_ss_saved_insn());

        remap_code_page("[ptrace-ss-remap-alt]");
        write_u32(pc, STEP_INSN);
        write_u32(target_x, ALT_TARGET_INSN);

        uctx_remap.set_ip(target_x);
        assert!(!ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_remap,
        ));
        assert_eq!(read_slot(target_x), ALT_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        data.clear_ptrace_singlestep_for(leader_id);

        // Cancellation after remap with a different instruction also preserves
        // the new mapping and drops stale occupancy.
        write_u32(target_x, ORIG_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_remap.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_remap);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        remap_code_page("[ptrace-ss-remap-cancel]");
        write_u32(pc, STEP_INSN);
        write_u32(target_x, ALT_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Cont);
        assert_eq!(read_slot(target_x), ALT_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());

        // Remap case 2: unmap + new mapping at the same VA carrying the same
        // breakpoint encoding (native BRK). Neither stale occupancy nor sibling
        // shared lookup may claim or overwrite the new page's native BRK.
        write_u32(target_x, ORIG_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_remap.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_remap);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        remap_code_page("[ptrace-ss-remap-brk]");
        write_u32(pc, STEP_INSN);
        write_slot(target_x, SINGLESTEP_BREAKPOINT_INSN);

        // Sibling B stepping onto the new mapping's native BRK must not attach
        // to A's stale record from the old mapping.
        resume_with(worker_id, PtraceResumeMode::Singlestep);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);

        uctx_remap.set_ip(target_x);
        assert!(!ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_remap,
        ));
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(!data.has_any_ptrace_ss_saved_insn());

        uctx_b.set_ip(target_x);
        assert!(!ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            worker_id,
            &mut uctx_b,
        ));
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        data.clear_ptrace_singlestep_for(leader_id);
        data.clear_ptrace_singlestep_for(worker_id);

        // Same-mapping code modification: overwriting the planted breakpoint
        // inside the same mapping must preserve the new instruction on release
        // and clean up stale occupancy.
        write_u32(target_x, ORIG_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_a.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        write_u32(target_x, ALT_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Cont);
        assert_eq!(read_slot(target_x), ALT_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());

        // Same-mapping overwrite followed by sibling re-setup must prune the
        // obsolete Armed record so the sibling restores ALT_SLOT, not ORIG_SLOT.
        write_u32(target_x, ORIG_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_a.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_a);
        write_u32(target_x, ALT_TARGET_INSN);

        resume_with(worker_id, PtraceResumeMode::Singlestep);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_b.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            worker_id,
            &mut uctx_b,
        ));
        assert_eq!(read_slot(target_x), ALT_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        data.clear_ptrace_singlestep_for(leader_id);

        // Same-mapping temporary write failure: keep Armed record intact and
        // restore original instruction on retry.
        write_u32(target_x, ORIG_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        let mut uctx_retry = *base_uctx;
        uctx_retry.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_retry);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_retry.set_ip(target_x);
        let mut sync_calls = 0usize;
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip_with(
            data,
            leader_id,
            &uctx_retry,
            |_aspace, _addr, _insn| Err(StarryError::NoMemory),
            |_aspace, _addr| {
                sync_calls += 1;
                Ok(())
            },
        ));
        assert_eq!(sync_calls, 0);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(data.has_any_ptrace_ss_saved_insn());
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );

        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip(
            data,
            leader_id,
            &mut uctx_retry,
        ));
        assert_eq!(read_slot(target_x), ORIG_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );

        // Same-mapping write-succeeded + icache-sync-failed: transition to
        // SyncPending so retry ONLY retries icache sync without overwriting
        // subsequent code changes.
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_retry.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_retry);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);

        uctx_retry.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip_with(
            data,
            leader_id,
            &uctx_retry,
            |aspace, addr, insn| {
                #[cfg(target_arch = "riscv64")]
                let bytes = (insn as u16).to_ne_bytes();
                #[cfg(any(target_arch = "aarch64", target_arch = "loongarch64"))]
                let bytes = (insn as u32).to_ne_bytes();
                aspace.write(VirtAddr::from_usize(addr), &bytes)
            },
            |_aspace, _addr| Err(StarryError::BadState),
        ));
        assert_eq!(read_slot(target_x), ORIG_SLOT);
        assert!(data.has_any_ptrace_ss_saved_insn());
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            Some(leader_tid)
        );

        // Subsequent code modification before retry must remain intact when
        // retry executes sync-only.
        write_u32(target_x, ALT_TARGET_INSN);
        let mut rewrite_calls = 0usize;
        let mut retry_sync_calls = 0usize;
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip_with(
            data,
            leader_id,
            &uctx_retry,
            |_aspace, _addr, _insn| {
                rewrite_calls += 1;
                Ok(())
            },
            |aspace, addr| {
                retry_sync_calls += 1;
                aspace.sync_modified_text(VirtAddr::from_usize(addr), SINGLESTEP_BREAKPOINT_LEN)
            },
        ));
        assert_eq!(rewrite_calls, 0);
        assert_eq!(retry_sync_calls, 1);
        assert_eq!(read_slot(target_x), ALT_SLOT);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        assert_eq!(
            data.singlestep_if_active(|| (leader_tid, leader_id.clone())),
            None
        );

        // SyncPending must not let another thread mistake a native BRK written
        // at the same address for an armed internal breakpoint.
        write_u32(target_x, ORIG_TARGET_INSN);
        resume_with(leader_id, PtraceResumeMode::Singlestep);
        uctx_retry.set_ip(pc);
        ptrace_setup_singlestep(data, leader_tid, &mut uctx_retry);
        uctx_retry.set_ip(target_x);
        assert!(ptrace_complete_singlestep_breakpoint_if_at_ip_with(
            data,
            leader_id,
            &uctx_retry,
            |aspace, addr, insn| {
                #[cfg(target_arch = "riscv64")]
                let bytes = (insn as u16).to_ne_bytes();
                #[cfg(any(target_arch = "aarch64", target_arch = "loongarch64"))]
                let bytes = (insn as u32).to_ne_bytes();
                aspace.write(VirtAddr::from_usize(addr), &bytes)
            },
            |_aspace, _addr| Err(StarryError::BadState),
        ));
        assert_eq!(read_slot(target_x), ORIG_SLOT);
        write_slot(target_x, SINGLESTEP_BREAKPOINT_INSN);

        resume_with(worker_id, PtraceResumeMode::Singlestep);
        uctx_b.set_ip(pc);
        ptrace_setup_singlestep(data, worker_tid, &mut uctx_b);

        // Cancelling leader finishes its SyncPending sync without overwriting
        // the native BRK, and leaves zero occupancy (proving worker did not
        // share leader's SyncPending record).
        resume_with(leader_id, PtraceResumeMode::Cont);
        assert_eq!(read_slot(target_x), SINGLESTEP_BREAKPOINT_INSN);
        assert!(!data.has_any_ptrace_ss_saved_insn());
        data.clear_ptrace_singlestep_for(worker_id);

        let aspace = data.pin_aspace().expect("test aspace");
        aspace
            .lock()
            .unmap(code_va, PAGE_SIZE_4K)
            .expect("unmap test code page");
    }

    #[axtest::axtest]
    fn stale_stop_publish_and_reattach_isolation_prevent_orphan_stops() {
        use crate::syscall::ptrace::PTRACE_EVENT_STOP;
        use crate::task::{
            PtraceAttachMode, PtraceResumeMode, PtraceStopCommit, PtraceWaitAction, TidNumber,
            new_test_pid_namespace, new_test_process_data, new_test_process_identity,
        };

        let namespace = new_test_pid_namespace();
        let (leader_id, leader_tgid) = new_test_process_identity(&namespace);
        let (tracer_a, tracer_a_tgid) = new_test_process_identity(&namespace);
        let (tracer_b, tracer_b_tgid) = new_test_process_identity(&namespace);
        let leader_tid = TidNumber::from(leader_id.root_number());
        let data = new_test_process_data(leader_id.clone(), leader_tgid);
        let uctx = UserContext::new(0x401000, 0x7000_1000usize.into(), 0);
        let fp_sample = super::capture_current_fp_for_ptrace();

        // Scenario 1: Acquire publish qualification -> tracer exits and cleans up
        // -> stale stop publish arrives. Must abort with zero orphan stop and
        // zero leaked FP state.
        assert!(data.attach_ptrace_thread(
            &leader_id,
            &tracer_a,
            PtraceAttachMode::Seize,
            0,
        ));
        let rel_a = data.prepare_ptrace_stop_for(&leader_id).unwrap();
        data.detach_all_ptraced_threads_of(&tracer_a);
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &leader_id,
                rel_a,
                Signo::SIGSTOP,
                &uctx,
                PtraceStopKind::Signal,
                fp_sample,
            ),
            PtraceStopCommit::Aborted
        ));
        assert!(!data.has_ptrace_stop(leader_tid));
        assert!(data.ptrace_stop_fp_data_for(leader_tid).is_none());
        assert!(data.ptrace_stop_released_for(leader_tid, rel_a));

        // Scenario 2: Same-TID re-attach to tracer_b while stale operations from
        // tracer_a / rel_a arrive.
        assert!(data.attach_ptrace_thread(
            &leader_id,
            &tracer_a,
            PtraceAttachMode::Seize,
            0,
        ));
        let stale_rel_a = data.prepare_ptrace_stop_for(&leader_id).unwrap();
        data.detach_all_ptraced_threads_of(&tracer_a);

        // New tracer_b seizes the exact same TID and queues PTRACE_EVENT_STOP.
        assert!(data.attach_ptrace_thread(
            &leader_id,
            &tracer_b,
            PtraceAttachMode::Seize,
            0,
        ));
        let rel_b = data.prepare_ptrace_stop_for(&leader_id).unwrap();
        assert_ne!(stale_rel_a, rel_b);
        assert_eq!(data.queue_ptrace_interrupt_for(&leader_id, &tracer_b), Ok(true));
        assert!(data.has_ptrace_pending_event_for(leader_tid));

        // Stale publish with stale_rel_a MUST abort without publishing a stop,
        // without consuming tracer_b's pending event, and without storing FP data.
        assert!(matches!(
            data.commit_ptrace_stop_for(
                &leader_id,
                stale_rel_a,
                Signo::SIGTRAP,
                &uctx,
                PtraceStopKind::Signal,
                fp_sample,
            ),
            PtraceStopCommit::Aborted
        ));
        assert!(!data.has_ptrace_stop(leader_tid));
        assert!(data.has_ptrace_pending_event_for(leader_tid));
        assert!(data.ptrace_stop_fp_data_for(leader_tid).is_none());

        // Real publish for rel_b consumes tracer_b's PTRACE_EVENT_STOP and binds
        // the stop exclusively to tracer_b.
        let committed_tracer = match data.commit_ptrace_stop_for(
            &leader_id,
            rel_b,
            Signo::SIGTRAP,
            &uctx,
            PtraceStopKind::Signal,
            fp_sample,
        ) {
            PtraceStopCommit::Committed(t) => t,
            _ => panic!("rel_b commit must succeed"),
        };
        assert!(Arc::ptr_eq(&committed_tracer, &tracer_b));
        assert!(!data.has_ptrace_pending_event_for(leader_tid));

        // Stale tracer_a cannot observe, consume, interrupt, resume, or detach
        // tracer_b's stop.
        assert!(
            data.ptrace_wait_stop_for_tracer(&tracer_a, Some(leader_tid), PtraceWaitAction::Observe)
                .is_none()
        );
        assert!(
            data.ptrace_wait_stop_for_tracer(&tracer_a, None, PtraceWaitAction::Consume)
                .is_none()
        );
        assert_eq!(
            data.queue_ptrace_interrupt_for(&leader_id, &tracer_a),
            Err(crate::Errno::ESRCH)
        );
        assert!(!data.resume_ptrace_thread(
            &leader_id,
            &tracer_a,
            PtraceResumeMode::Cont,
            0,
        ));
        assert!(!data.detach_ptrace_thread(&leader_id, &tracer_a, 0));
        data.detach_all_ptraced_threads_of(&tracer_a);
        assert!(data.is_thread_ptraced_by(&leader_id, &tracer_b));

        // tracer_b observes and consumes its PTRACE_EVENT_STOP cleanly, then resumes.
        let observed = data
            .ptrace_wait_stop_for_tracer(&tracer_b, Some(leader_tid), PtraceWaitAction::Observe)
            .expect("tracer_b must observe its stop");
        assert_eq!(observed.event, PTRACE_EVENT_STOP);
        let consumed = data
            .ptrace_wait_stop_for_tracer(&tracer_b, None, PtraceWaitAction::Consume)
            .expect("tracer_b must consume its stop");
        assert_eq!(consumed.event, PTRACE_EVENT_STOP);
        assert!(
            data.ptrace_wait_stop_for_tracer(&tracer_b, None, PtraceWaitAction::Observe)
                .is_none()
        );
        assert!(data.resume_ptrace_thread(
            &leader_id,
            &tracer_b,
            PtraceResumeMode::Cont,
            0,
        ));
        // Stale rel_a cannot consume rel_b's resuming stop state.
        assert!(data.take_ptrace_stop_resume_state_for(leader_tid, stale_rel_a).is_none());
        assert!(data.take_ptrace_stop_resume_state_for(leader_tid, rel_b).is_some());
        data.detach_all_ptraced_threads_of(&tracer_b);
        assert!(!data.has_any_ptraced_thread());

        tracer_a.mark_task_exited().complete();
        tracer_a_tgid.release();
        tracer_b.mark_task_exited().complete();
        tracer_b_tgid.release();
    }

    #[axtest::axtest]
    fn clone_inheritance_aborts_after_tracer_exit_or_reattach_and_rolls_back_fork_child() {
        use crate::syscall::ptrace::{
            PTRACE_EVENT_CLONE, PTRACE_EVENT_FORK, PTRACE_O_TRACECLONE, PTRACE_O_TRACEFORK,
        };
        use crate::task::{
            PtraceAttachMode, PtraceResumeMode, PtraceWaitAction, TidNumber,
            new_test_pid_namespace, new_test_process_data, new_test_process_identity,
        };

        let namespace = new_test_pid_namespace();
        // Reserve PID 1 in this test namespace so `parent_data` exercises
        // normal (non-init) signal delivery semantics rather than PID-1
        // default-signal ignoring.
        let (init_id, init_tgid) = new_test_process_identity(&namespace);
        let (leader_id, leader_tgid) = new_test_process_identity(&namespace);
        let (thread_child_id, thread_child_tgid) = new_test_process_identity(&namespace);
        let (fork_child_id, fork_child_tgid) = new_test_process_identity(&namespace);
        let (tracer_exit_id, tracer_exit_tgid) = new_test_process_identity(&namespace);
        let (tracer_a, tracer_a_tgid) = new_test_process_identity(&namespace);
        let (tracer_b, tracer_b_tgid) = new_test_process_identity(&namespace);

        let leader_tid = TidNumber::from(leader_id.root_number());
        let thread_child_tid = TidNumber::from(thread_child_id.root_number());
        let fork_child_tid = TidNumber::from(fork_child_id.root_number());
        let parent_data = new_test_process_data(leader_id.clone(), leader_tgid);
        let fork_child_data = new_test_process_data(fork_child_id.clone(), fork_child_tgid);
        let uctx = UserContext::new(0x402000, 0x7000_2000usize.into(), 0);

        // 1. CLONE_THREAD: prepare parent inheritance -> tracer exits and cleans
        // up -> late inheritance commit must abort with zero child relation,
        // zero child stop, and zero parent pending event.
        assert!(parent_data.attach_ptrace_thread(
            &leader_id,
            &tracer_exit_id,
            PtraceAttachMode::Seize,
            PTRACE_O_TRACECLONE | PTRACE_O_TRACEFORK,
        ));
        let late_clone_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACECLONE, PTRACE_EVENT_CLONE)
            .expect("parent with PTRACE_O_TRACECLONE must prepare");
        let late_fork_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACEFORK, PTRACE_EVENT_FORK)
            .expect("parent with PTRACE_O_TRACEFORK must prepare");

        tracer_exit_id.close_ptrace_tracer_for_exit();
        parent_data.detach_all_ptraced_threads_of(&tracer_exit_id);

        assert!(!parent_data.commit_ptrace_clone_inheritance(
            &late_clone_inh,
            &parent_data,
            &thread_child_id,
            &uctx,
        ));
        assert!(!parent_data.is_thread_ptraced(&thread_child_id));
        assert!(!parent_data.has_ptrace_stop(thread_child_tid));
        assert!(!parent_data.has_ptrace_pending_event_for(leader_tid));

        // 2a. fork/vfork (distinct ProcessData): late inheritance after tracer
        // exit must abort without installing child relation/stop or parent event.
        assert!(!parent_data.commit_ptrace_clone_inheritance(
            &late_fork_inh,
            &fork_child_data,
            &fork_child_id,
            &uctx,
        ));
        assert!(!fork_child_data.is_thread_ptraced(&fork_child_id));
        assert!(!fork_child_data.has_ptrace_stop(fork_child_tid));
        assert!(!parent_data.has_ptrace_pending_event_for(leader_tid));

        // 2b. fork/vfork rollback when parent detaches while tracer is still live:
        // child install succeeds first, parent token recheck fails, child is
        // rolled back by its token with zero residual relation/stop/event.
        assert!(parent_data.attach_ptrace_thread(
            &leader_id,
            &tracer_a,
            PtraceAttachMode::Seize,
            PTRACE_O_TRACEFORK,
        ));
        let rollback_fork_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACEFORK, PTRACE_EVENT_FORK)
            .unwrap();
        parent_data.detach_all_ptraced_threads_of(&tracer_a);
        assert!(!parent_data.commit_ptrace_clone_inheritance(
            &rollback_fork_inh,
            &fork_child_data,
            &fork_child_id,
            &uctx,
        ));
        assert!(!fork_child_data.is_thread_ptraced(&fork_child_id));
        assert!(!fork_child_data.has_ptrace_stop(fork_child_tid));
        assert!(!parent_data.has_ptrace_pending_event_for(leader_tid));

        // 3. Same-TID re-attach to tracer_b: stale inheritance captured from
        // tracer_a must not inherit or queue old events onto tracer_b's relation.
        assert!(parent_data.attach_ptrace_thread(
            &leader_id,
            &tracer_a,
            PtraceAttachMode::Seize,
            PTRACE_O_TRACECLONE | PTRACE_O_TRACEFORK,
        ));
        let stale_clone_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACECLONE, PTRACE_EVENT_CLONE)
            .unwrap();
        let stale_fork_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACEFORK, PTRACE_EVENT_FORK)
            .unwrap();
        parent_data.detach_all_ptraced_threads_of(&tracer_a);
        assert!(parent_data.attach_ptrace_thread(
            &leader_id,
            &tracer_b,
            PtraceAttachMode::Seize,
            PTRACE_O_TRACECLONE | PTRACE_O_TRACEFORK,
        ));

        assert!(!parent_data.commit_ptrace_clone_inheritance(
            &stale_clone_inh,
            &parent_data,
            &thread_child_id,
            &uctx,
        ));
        assert!(!parent_data.is_thread_ptraced(&thread_child_id));
        assert!(!parent_data.has_ptrace_stop(thread_child_tid));
        assert!(!parent_data.has_ptrace_pending_event_for(leader_tid));

        assert!(!parent_data.commit_ptrace_clone_inheritance(
            &stale_fork_inh,
            &fork_child_data,
            &fork_child_id,
            &uctx,
        ));
        assert!(!fork_child_data.is_thread_ptraced(&fork_child_id));
        assert!(!fork_child_data.has_ptrace_stop(fork_child_tid));
        assert!(!parent_data.has_ptrace_pending_event_for(leader_tid));
        assert!(parent_data.is_thread_ptraced_by(&leader_id, &tracer_b));

        // 4. Existing child relation must not be overwritten by inheritance.
        assert!(fork_child_data.attach_ptrace_thread(
            &fork_child_id,
            &tracer_a,
            PtraceAttachMode::Seize,
            0,
        ));
        let blocked_fork_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACEFORK, PTRACE_EVENT_FORK)
            .unwrap();
        assert!(!parent_data.commit_ptrace_clone_inheritance(
            &blocked_fork_inh,
            &fork_child_data,
            &fork_child_id,
            &uctx,
        ));
        assert!(fork_child_data.is_thread_ptraced_by(&fork_child_id, &tracer_a));
        assert!(!parent_data.has_ptrace_pending_event_for(leader_tid));
        fork_child_data.detach_all_ptraced_threads_of(&tracer_a);

        // 5. Normal inheritance (CLONE_THREAD and independent fork) under
        // tracer_b: deterministically verify early-resume before the child
        // first enters its startup handler:
        // inherit -> exact wait -> edit regs -> PTRACE_SYSCALL -> child startup
        // entry -> edited regs applied, old stop cleared, next Entry commits
        // and can be waited/resumed.
        let verify_early_syscall_resume_after_inherit =
            |child_data: &Arc<ProcessData>,
             child_id: &Arc<PidIdentity>,
             child_tid: TidNumber,
             option_flag: usize,
             event: u32,
             edited_arg0: usize,
             injected_sig: Option<Signo>| {
                let initial_uctx = UserContext::new(0x1000, 0x2000.into(), 0x1111);
                let inh = parent_data
                    .prepare_ptrace_clone_inheritance(&leader_id, option_flag, event)
                    .expect("leader must prepare inheritance");
                assert!(parent_data.commit_ptrace_clone_inheritance(
                    &inh,
                    child_data,
                    child_id,
                    &initial_uctx,
                ));
                assert!(child_data.is_thread_ptraced_by(child_id, &tracer_b));

                // Tracer consumes the inherited initial SIGSTOP, edits registers,
                // and resumes with PTRACE_SYSCALL (with optional signal injection)
                // before the child runs.
                let waited = child_data
                    .ptrace_wait_stop_for_tracer(
                        &tracer_b,
                        Some(child_tid),
                        PtraceWaitAction::Consume,
                    )
                    .expect("tracer_b must wait inherited child stop");
                assert_eq!(waited.signo, Signo::SIGSTOP);
                child_data
                    .update_ptrace_stop_user_regs_for_tracer(
                        child_id,
                        &tracer_b,
                        None,
                        |reg_uctx, _| {
                            reg_uctx.set_arg0(edited_arg0);
                            Ok::<(), ()>(())
                        },
                    )
                    .expect("tracer_b register edit on initial stop must succeed");
                assert!(child_data.resume_ptrace_thread(
                    child_id,
                    &tracer_b,
                    PtraceResumeMode::Syscall,
                    injected_sig.map_or(0, |s| s as u32),
                ));

                // Child reaches its startup entry for the first time: must consume
                // the pre-resumed stop without blocking or notifying, apply the
                // edited registers, publish the updated context, preserve the
                // injected resume signal, and clear `stops`.
                let mut child_uctx = initial_uctx;
                let mut published_arg0 = None;
                let resume_outcome = crate::task::handle_initial_ptrace_stop_with(
                    child_data,
                    child_id,
                    &mut child_uctx,
                    |_, _, _, _| panic!("pre-resumed initial stop must not enter wait_stopped"),
                    |resumed_uctx, _| {
                        published_arg0 = Some(resumed_uctx.arg0());
                    },
                );
                assert_eq!(resume_outcome, Some(injected_sig));
                assert_eq!(child_uctx.arg0(), edited_arg0);
                assert_eq!(published_arg0, Some(edited_arg0));
                assert!(!child_data.has_ptrace_stop(child_tid));
                assert!(matches!(
                    child_data.inspect_initial_ptrace_stop_for(child_id),
                    InitialPtraceStop::None
                ));

                let thread_sig = crate::signal::api::ThreadSignalManager::new(
                    child_tid.get(),
                    child_data.signal.clone(),
                )
                .expect("test ThreadSignalManager allocation must succeed");
                if let Some(sig) = injected_sig {
                    // Unblocked injected signal is queued onto the thread and
                    // bypasses a duplicate signal-delivery-stop (matching Linux
                    // `ptrace_signal` on initial SIGSTOP).
                    crate::task::deliver_initial_ptrace_resume_signal_with(
                        child_data,
                        child_id,
                        thread_sig.signal_blocked(sig),
                        sig,
                        |s| {
                            assert!(thread_sig.send_signal(SignalInfo::new_kernel(s), true));
                        },
                    );
                    assert!(thread_sig.pending().has(sig));
                    assert!(child_data.take_ptrace_resume_signal_bypass_for(child_tid, sig));

                    // When the injected signal is blocked in the thread mask,
                    // it is still queued but must NOT arm the ptrace bypass so
                    // later unblocking reports a normal signal-delivery-stop.
                    let mut blocked_mask = crate::signal::SignalSet::default();
                    blocked_mask.add(sig);
                    thread_sig.set_blocked(blocked_mask);
                    crate::task::deliver_initial_ptrace_resume_signal_with(
                        child_data,
                        child_id,
                        thread_sig.signal_blocked(sig),
                        sig,
                        |s| {
                            assert!(!thread_sig.send_signal(SignalInfo::new_kernel(s), true));
                        },
                    );
                    assert!(thread_sig.pending().has(sig));
                    assert!(!child_data.take_ptrace_resume_signal_bypass_for(child_tid, sig));
                }

                // Next syscall Entry must commit (never Busy), be waited, and resume.
                let trace_state = child_data
                    .ptrace
                    .syscall_trace_if_active(|| (child_tid, child_id.clone()));
                assert!(matches!(trace_state, Some((_, SyscallTraceState::Entry))));
                let entry_rel = child_data
                    .prepare_ptrace_stop_for(child_id)
                    .expect("child must still be traced for next syscall Entry");
                match child_data.commit_ptrace_stop_for(
                    child_id,
                    entry_rel,
                    Signo::SIGTRAP,
                    &child_uctx,
                    PtraceStopKind::syscall(PtraceSyscallPhase::Entry, 39, edited_arg0),
                    None,
                ) {
                    PtraceStopCommit::Committed(entry_tracer) => {
                        assert!(Arc::ptr_eq(&entry_tracer, &tracer_b));
                    }
                    PtraceStopCommit::Busy => {
                        panic!("stale initial stop must not block next syscall Entry with Busy");
                    }
                    PtraceStopCommit::Aborted => {
                        panic!("active trace relation must not abort syscall Entry");
                    }
                }
                let entry_waited = child_data
                    .ptrace_wait_stop_for_tracer(
                        &tracer_b,
                        Some(child_tid),
                        PtraceWaitAction::Consume,
                    )
                    .expect("tracer_b must wait next syscall Entry stop");
                assert_eq!(entry_waited.signo, Signo::SIGTRAP);
                assert!(child_data.resume_ptrace_thread(
                    child_id,
                    &tracer_b,
                    PtraceResumeMode::Cont,
                    0,
                ));
                let (entry_resumed_uctx, _, _) = child_data
                    .take_ptrace_stop_resume_state_for(child_tid, entry_rel)
                    .expect("child must consume resumed syscall Entry stop");
                assert_eq!(entry_resumed_uctx.arg0(), edited_arg0);
                assert!(!child_data.has_ptrace_stop(child_tid));
            };

        verify_early_syscall_resume_after_inherit(
            &parent_data,
            &thread_child_id,
            thread_child_tid,
            PTRACE_O_TRACECLONE,
            PTRACE_EVENT_CLONE,
            0x2222_aaaa,
            Some(Signo::SIGUSR1),
        );
        assert!(parent_data.has_ptrace_pending_event_for(leader_tid));

        verify_early_syscall_resume_after_inherit(
            &fork_child_data,
            &fork_child_id,
            fork_child_tid,
            PTRACE_O_TRACEFORK,
            PTRACE_EVENT_FORK,
            0x3333_bbbb,
            None,
        );

        // 5b. Early PTRACE_DETACH(child, 0, SIGUSR2) before the child first
        // runs: startup entry must still consume the stop and deliver SIGUSR2
        // without arming a stale bypass on the now-detached thread.
        fork_child_data.detach_all_ptraced_threads_of(&tracer_b);
        let detach_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACEFORK, PTRACE_EVENT_FORK)
            .unwrap();
        assert!(parent_data.commit_ptrace_clone_inheritance(
            &detach_inh,
            &fork_child_data,
            &fork_child_id,
            &uctx,
        ));
        assert!(fork_child_data.detach_ptrace_thread(
            &fork_child_id,
            &tracer_b,
            Signo::SIGUSR2 as u32,
        ));
        let mut detach_uctx = uctx;
        let detach_outcome = crate::task::handle_initial_ptrace_stop_with(
            &fork_child_data,
            &fork_child_id,
            &mut detach_uctx,
            |_, _, _, _| panic!("pre-detached initial stop must not enter wait_stopped"),
            |_, _| {},
        );
        assert_eq!(detach_outcome, Some(Some(Signo::SIGUSR2)));
        assert!(!fork_child_data.has_ptrace_stop(fork_child_tid));
        let detached_sig = crate::signal::api::ThreadSignalManager::new(
            fork_child_tid.get(),
            fork_child_data.signal.clone(),
        )
        .expect("detached test ThreadSignalManager allocation must succeed");
        crate::task::deliver_initial_ptrace_resume_signal_with(
            &fork_child_data,
            &fork_child_id,
            detached_sig.signal_blocked(Signo::SIGUSR2),
            Signo::SIGUSR2,
            |s| {
                assert!(detached_sig.send_signal(SignalInfo::new_kernel(s), true));
            },
        );
        assert!(detached_sig.pending().has(Signo::SIGUSR2));
        assert!(!fork_child_data.take_ptrace_resume_signal_bypass_for(fork_child_tid, Signo::SIGUSR2));
        drop(detached_sig);

        // 6. Still-stopped initial stop path through the same startup entry:
        // when the tracer has not yet resumed, `wait_stopped` receives the
        // exact `(relation_id, SIGSTOP, tracer)` and returns any injected
        // resume signal once resumed.
        let still_stopped_inh = parent_data
            .prepare_ptrace_clone_inheritance(&leader_id, PTRACE_O_TRACEFORK, PTRACE_EVENT_FORK)
            .unwrap();
        assert!(parent_data.commit_ptrace_clone_inheritance(
            &still_stopped_inh,
            &fork_child_data,
            &fork_child_id,
            &uctx,
        ));
        let mut fork_uctx = uctx;
        let mut waited_rel = None;
        let still_stopped_outcome = crate::task::handle_initial_ptrace_stop_with(
            &fork_child_data,
            &fork_child_id,
            &mut fork_uctx,
            |rel, signo, tracer, wait_uctx| {
                assert_eq!(signo, Signo::SIGSTOP);
                assert!(Arc::ptr_eq(&tracer, &tracer_b));
                waited_rel = Some(rel);
                assert!(fork_child_data.resume_ptrace_thread(
                    &fork_child_id,
                    &tracer_b,
                    PtraceResumeMode::Cont,
                    Signo::SIGUSR1 as u32,
                ));
                let (resumed, _, resume_signo) = fork_child_data
                    .take_ptrace_stop_resume_state_for(fork_child_tid, rel)
                    .expect("wait_stopped path must consume resumed initial stop");
                *wait_uctx = resumed;
                resume_signo
            },
            |_, _| panic!("still-stopped initial stop must take wait_stopped path"),
        );
        assert!(waited_rel.is_some());
        assert_eq!(still_stopped_outcome, Some(Some(Signo::SIGUSR1)));
        assert!(!fork_child_data.has_ptrace_stop(fork_child_tid));
        let still_stopped_sig = crate::signal::api::ThreadSignalManager::new(
            fork_child_tid.get(),
            fork_child_data.signal.clone(),
        )
        .expect("still-stopped test ThreadSignalManager allocation must succeed");
        crate::task::deliver_initial_ptrace_resume_signal_with(
            &fork_child_data,
            &fork_child_id,
            still_stopped_sig.signal_blocked(Signo::SIGUSR1),
            Signo::SIGUSR1,
            |s| {
                assert!(still_stopped_sig.send_signal(SignalInfo::new_kernel(s), true));
            },
        );
        assert!(still_stopped_sig.pending().has(Signo::SIGUSR1));
        assert!(fork_child_data.take_ptrace_resume_signal_bypass_for(fork_child_tid, Signo::SIGUSR1));

        parent_data.detach_all_ptraced_threads_of(&tracer_b);
        fork_child_data.detach_all_ptraced_threads_of(&tracer_b);
        assert!(!parent_data.has_any_ptraced_thread());
        assert!(!fork_child_data.has_any_ptraced_thread());

        thread_child_id.mark_task_exited().complete();
        thread_child_tgid.release();
        tracer_exit_id.mark_task_exited().complete();
        tracer_exit_tgid.release();
        tracer_a.mark_task_exited().complete();
        tracer_a_tgid.release();
        tracer_b.mark_task_exited().complete();
        tracer_b_tgid.release();
        init_id.mark_task_exited().complete();
        init_tgid.release();
    }
}
