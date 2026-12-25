//! Complete external spin and read-write lock transactions.

use core::{
    panic::Location,
    sync::atomic::{AtomicBool, AtomicUsize},
};

#[cfg(feature = "lockdep")]
use {
    crate::sync::context::IrqSaveGuard, crate::sync::lockdep::LockdepMapView,
    crate::sync::spin::lockdep, crate::sync::spin::lockdep::LockdepAcquireRequest,
};

use super::{
    Cleanup,
    context::{ContextOperations, ContextState, context_enter, context_exit},
    lockdep::LockClass,
};
use crate::sync::spin::atomic;

const LOCK_MODE_READ: u8 = 1;
const LOCK_MODE_WRITE: u8 = 2;

/// One complete external exclusive-spin acquisition request.
pub struct SpinAcquireRequest<'lock> {
    /// Atomic locked word for the external spin lock.
    pub locked: &'lock AtomicBool,
    /// Lockdep class metadata for dependency tracking.
    pub class: LockClass<'lock>,
    /// Lock address used as the lockdep instance key.
    pub lock_addr: usize,
    /// Execution-context mode applied around the acquisition.
    pub context: u8,
    /// Lockdep subclass index for this acquisition.
    pub subclass: u32,
    /// Caller location attributed to this acquisition in diagnostics.
    pub caller: &'static Location<'static>,
}

/// One complete external spin read-write acquisition request.
pub struct RwLockAcquireRequest<'lock> {
    /// Atomic state word for the external read-write spin lock.
    pub state: &'lock AtomicUsize,
    /// Lockdep class metadata for dependency tracking.
    pub class: LockClass<'lock>,
    /// Lock address used as the lockdep instance key.
    pub lock_addr: usize,
    /// Execution-context mode applied around the acquisition.
    pub context: u8,
    /// Mode selecting a shared read or exclusive write acquisition.
    pub mode: u8,
    /// Caller location attributed to this acquisition in diagnostics.
    pub caller: &'static Location<'static>,
}

/// Acquires an external exclusive spin lock through the native state machine.
///
/// # Safety
/// The request must describe a live lock with matching static lock-class
/// metadata; the callback set must be valid for its requested context.
pub unsafe fn spin_acquire(
    request: SpinAcquireRequest<'_>,
    operations: &ContextOperations,
) -> ContextState {
    let pending_context = PendingContext::enter(request.context, operations);
    let lockdep = prepare_spin_lockdep(&request, AcquireKind::Blocking);
    acquire_spin_state(request.locked, lockdep);
    pending_context.into_state()
}

/// Attempts an external exclusive spin acquisition through the native state machine.
///
/// # Safety
/// The request and callbacks must satisfy the contract of [`spin_acquire`].
pub unsafe fn spin_try_acquire(
    request: SpinAcquireRequest<'_>,
    operations: &ContextOperations,
) -> (bool, ContextState) {
    let pending_context = PendingContext::enter(request.context, operations);
    let lockdep = prepare_spin_lockdep(&request, AcquireKind::Try);
    let acquired = try_acquire_spin_state(request.locked, lockdep);
    if acquired {
        (true, pending_context.into_state())
    } else {
        drop(pending_context);
        (false, ContextState::new(0, 0))
    }
}

/// Releases an external exclusive spin lock and its execution context.
///
/// # Safety
/// The caller owns the matching acquisition and its context token and has
/// ended all access through the guard before calling this function.
pub unsafe fn spin_release(
    locked: &AtomicBool,
    lock_addr: usize,
    context: u8,
    context_state: ContextState,
    operations: &ContextOperations,
) {
    let _context = PendingContext::new(context, context_state, operations);
    release_spin_with_lockdep(locked, lock_addr, context, false);
}

/// Releases a deliberately leaked external exclusive spin acquisition.
///
/// # Safety
/// The caller owns the forgotten acquisition and no references derived from
/// it remain live. The caller must retain its execution-context exclusion.
pub unsafe fn spin_force_release(locked: &AtomicBool, lock_addr: usize, context: u8) {
    release_spin_with_lockdep(locked, lock_addr, context, true);
}

/// Returns a diagnostic snapshot of an external spin lock word.
pub fn spin_is_locked(locked: &AtomicBool) -> bool {
    atomic::spin_is_locked(locked)
}

/// Acquires an external spin read-write lock through the native state machine.
///
/// # Safety
/// The request must describe a live lock with matching static lock-class
/// metadata; the callback set must be valid for its requested mode and context.
pub unsafe fn rwlock_acquire(
    request: RwLockAcquireRequest<'_>,
    operations: &ContextOperations,
) -> ContextState {
    let pending_context = PendingContext::enter(request.context, operations);
    let lockdep = prepare_rwlock_lockdep(&request, AcquireKind::Blocking);
    acquire_rwlock_state(request.state, request.mode);
    finish_rwlock_acquire(request.state, request.mode, lockdep, true);
    pending_context.into_state()
}

/// Attempts an external spin read-write acquisition through the native state machine.
///
/// # Safety
/// The request and callbacks must satisfy the contract of [`rwlock_acquire`].
pub unsafe fn rwlock_try_acquire(
    request: RwLockAcquireRequest<'_>,
    operations: &ContextOperations,
) -> (bool, ContextState) {
    let pending_context = PendingContext::enter(request.context, operations);
    let lockdep = prepare_rwlock_lockdep(&request, AcquireKind::Try);
    let acquired = try_acquire_rwlock_state(request.state, request.mode);
    finish_rwlock_acquire(request.state, request.mode, lockdep, acquired);
    if acquired {
        (true, pending_context.into_state())
    } else {
        drop(pending_context);
        (false, ContextState::new(0, 0))
    }
}

/// Releases an external spin read-write acquisition and its context.
///
/// # Safety
/// `mode`, `lock_addr` and `context_state` must belong to this live
/// acquisition, and access through its guard must already have ended.
pub unsafe fn rwlock_release(
    state: &AtomicUsize,
    lock_addr: usize,
    context: u8,
    context_state: ContextState,
    mode: u8,
    operations: &ContextOperations,
) {
    let _context = PendingContext::new(context, context_state, operations);
    release_rwlock_state(state, lock_addr, context, mode);
}

/// Removes one deliberately leaked external raw read acquisition.
///
/// # Safety
/// The caller owns one forgotten reader and must retain its raw context
/// exclusion. No references derived from the forgotten guard may remain live.
pub unsafe fn rwlock_force_read_decrement(state: &AtomicUsize, lock_addr: usize, context: u8) {
    if atomic::rw_force_read_decrement(state) {
        release_rwlock_lockdep(lock_addr, context);
    }
}

struct PendingContext<'operations> {
    context: u8,
    state: Option<ContextState>,
    operations: &'operations ContextOperations,
}

impl<'operations> PendingContext<'operations> {
    fn enter(context: u8, operations: &'operations ContextOperations) -> Self {
        // SAFETY: the bridge acquire caller supplies the matching callback
        // set for this execution context.
        let state = unsafe { context_enter(context, operations) };
        Self::new(context, state, operations)
    }

    fn new(context: u8, state: ContextState, operations: &'operations ContextOperations) -> Self {
        Self {
            context,
            state: Some(state),
            operations,
        }
    }

    fn into_state(mut self) -> ContextState {
        self.state
            .take()
            .expect("pending external context state must be owned")
    }
}

impl Drop for PendingContext<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: this is the still-owned entry token on this context.
            unsafe { context_exit(self.context, state, self.operations) };
        }
    }
}

#[cfg(feature = "lockdep")]
use lockdep::Lockdep as LockdepAcquire;

#[cfg(not(feature = "lockdep"))]
#[derive(Clone, Copy)]
struct LockdepAcquire<'lock>(core::marker::PhantomData<&'lock ()>);

#[derive(Clone, Copy)]
enum AcquireKind {
    Blocking,
    Try,
}

#[cfg(feature = "lockdep")]
struct BridgeLockdepRequest<'lock> {
    class: LockClass<'lock>,
    lock_kind: crate::sync::lockdep::HeldLockKind,
    trace_kind: &'static str,
    lock_addr: usize,
    context: u8,
    subclass: u32,
    is_try: bool,
    caller: &'static Location<'static>,
}

fn prepare_spin_lockdep<'lock>(
    request: &SpinAcquireRequest<'lock>,
    acquire_kind: AcquireKind,
) -> LockdepAcquire<'lock> {
    #[cfg(feature = "lockdep")]
    {
        prepare_lockdep(BridgeLockdepRequest {
            class: request.class,
            lock_kind: crate::sync::lockdep::HeldLockKind::Spin,
            trace_kind: "spin",
            lock_addr: request.lock_addr,
            context: request.context,
            subclass: request.subclass,
            is_try: matches!(acquire_kind, AcquireKind::Try),
            caller: request.caller,
        })
    }

    #[cfg(not(feature = "lockdep"))]
    {
        let _ = (request, acquire_kind);
        LockdepAcquire(core::marker::PhantomData)
    }
}

fn prepare_rwlock_lockdep<'lock>(
    request: &RwLockAcquireRequest<'lock>,
    acquire_kind: AcquireKind,
) -> LockdepAcquire<'lock> {
    let write = match request.mode {
        LOCK_MODE_READ => false,
        LOCK_MODE_WRITE => true,
        mode => panic!("unknown external rwlock mode {mode}"),
    };
    #[cfg(feature = "lockdep")]
    {
        prepare_lockdep(BridgeLockdepRequest {
            class: request.class,
            lock_kind: if write {
                crate::sync::lockdep::HeldLockKind::SpinRwLock
            } else {
                crate::sync::lockdep::HeldLockKind::SpinRead
            },
            trace_kind: "spin-rwlock",
            lock_addr: request.lock_addr,
            context: request.context,
            subclass: 0,
            is_try: matches!(acquire_kind, AcquireKind::Try),
            caller: request.caller,
        })
    }

    #[cfg(not(feature = "lockdep"))]
    {
        let _ = (request, acquire_kind, write);
        LockdepAcquire(core::marker::PhantomData)
    }
}

#[cfg(feature = "lockdep")]
fn prepare_lockdep(request: BridgeLockdepRequest<'_>) -> LockdepAcquire<'_> {
    LockdepAcquire::prepare_view(LockdepAcquireRequest {
        map: LockdepMapView::new(request.class.class_id, request.class.class_key),
        lock_kind: request.lock_kind,
        trace_kind: request.trace_kind,
        addr: request.lock_addr,
        is_try: request.is_try,
        subclass: request.subclass,
        caller: request.caller,
        detail: context_detail(request.context),
        track_task_lock: context_tracks_task_locks(request.context),
    })
}

fn acquire_spin_state(locked: &AtomicBool, lockdep: LockdepAcquire) {
    atomic::spin_acquire(locked, || {
        spin_acquire_once_weak_with_lockdep(locked, lockdep)
    });
}

fn try_acquire_spin_state(locked: &AtomicBool, lockdep: LockdepAcquire) -> bool {
    with_lockdep_irqsave(|| {
        let acquired = atomic::spin_try_acquire_strong(locked);
        finish_spin_acquire(locked, lockdep, acquired);
        acquired
    })
}

fn spin_acquire_once_weak_with_lockdep(locked: &AtomicBool, lockdep: LockdepAcquire) -> bool {
    with_lockdep_irqsave(|| {
        let acquired = atomic::spin_try_acquire_weak(locked);
        if acquired {
            finish_spin_acquire(locked, lockdep, true);
        }
        acquired
    })
}

fn finish_spin_acquire(locked: &AtomicBool, lockdep: LockdepAcquire, acquired: bool) {
    // Never arm cleanup for a failed CAS: the locked word may be another
    // task's acquisition.
    let rollback = acquired.then(|| Cleanup::new(|| atomic::spin_release(locked)));
    finish_lockdep(lockdep, acquired);
    if let Some(rollback) = rollback {
        rollback.disarm();
    }
}

fn release_spin_with_lockdep(locked: &AtomicBool, lock_addr: usize, context: u8, force: bool) {
    let release = Cleanup::new(|| atomic::spin_release(locked));
    with_lockdep_irqsave(move || {
        let _release = release;
        release_spin_lockdep(lock_addr, context, force);
    });
}

fn acquire_rwlock_state(state: &AtomicUsize, mode: u8) {
    match mode {
        LOCK_MODE_READ => {
            atomic::rw_acquire_read(state);
        }
        LOCK_MODE_WRITE => {
            atomic::rw_acquire_write(state);
        }
        mode => panic!("unknown external rwlock mode {mode}"),
    }
}

fn try_acquire_rwlock_state(state: &AtomicUsize, mode: u8) -> bool {
    match mode {
        LOCK_MODE_READ => atomic::rw_try_acquire_read(state),
        LOCK_MODE_WRITE => atomic::rw_try_acquire_write(state),
        mode => panic!("unknown external rwlock mode {mode}"),
    }
}

fn release_rwlock_state(state: &AtomicUsize, lock_addr: usize, context: u8, mode: u8) {
    let release = Cleanup::new(|| release_rwlock_word(state, mode));
    with_lockdep_irqsave(move || {
        let _release = release;
        release_rwlock_lockdep(lock_addr, context);
    });
}

fn release_rwlock_word(state: &AtomicUsize, mode: u8) {
    match mode {
        LOCK_MODE_READ => atomic::rw_release_read(state),
        LOCK_MODE_WRITE => atomic::rw_release_write(state),
        mode => panic!("unknown external rwlock mode {mode}"),
    }
}

fn finish_rwlock_acquire(state: &AtomicUsize, mode: u8, lockdep: LockdepAcquire, acquired: bool) {
    // Arm outside the diagnostic scope: its own entry must not strand a
    // reader or writer that already acquired the physical word.
    let rollback = acquired.then(|| Cleanup::new(|| release_rwlock_word(state, mode)));
    with_lockdep_irqsave(move || {
        finish_lockdep(lockdep, acquired);
        if let Some(rollback) = rollback {
            rollback.disarm();
        }
    });
}

fn finish_lockdep(lockdep: LockdepAcquire, acquired: bool) {
    #[cfg(feature = "lockdep")]
    lockdep.finish(acquired);

    #[cfg(not(feature = "lockdep"))]
    let _ = (lockdep, acquired);
}

fn release_spin_lockdep(lock_addr: usize, context: u8, force: bool) {
    #[cfg(feature = "lockdep")]
    if force {
        lockdep::force_release_external(
            "spin",
            lock_addr,
            context_detail(context),
            context_tracks_task_locks(context),
        );
    } else {
        lockdep::release_external(
            "spin",
            lock_addr,
            context_detail(context),
            context_tracks_task_locks(context),
        );
    }

    #[cfg(not(feature = "lockdep"))]
    let _ = (lock_addr, context, force);
}

fn release_rwlock_lockdep(lock_addr: usize, context: u8) {
    #[cfg(feature = "lockdep")]
    lockdep::release_external(
        "spin-rwlock",
        lock_addr,
        context_detail(context),
        context_tracks_task_locks(context),
    );

    #[cfg(not(feature = "lockdep"))]
    let _ = (lock_addr, context);
}

fn with_lockdep_irqsave<R>(operation: impl FnOnce() -> R) -> R {
    #[cfg(feature = "lockdep")]
    let _irq_guard = IrqSaveGuard::new();
    operation()
}

#[cfg(feature = "lockdep")]
fn context_tracks_task_locks(context: u8) -> bool {
    match context {
        super::context::CONTEXT_RAW
        | super::context::CONTEXT_PREEMPT
        | super::context::CONTEXT_PREEMPT_IRQSAVE => true,
        super::context::CONTEXT_IRQSAVE => false,
        context => panic!("unknown external lock context {context}"),
    }
}

#[cfg(feature = "lockdep")]
fn context_detail(context: u8) -> &'static str {
    match context {
        super::context::CONTEXT_RAW => "external raw context",
        super::context::CONTEXT_PREEMPT => "external preempt context",
        super::context::CONTEXT_IRQSAVE => "external irq-save context",
        super::context::CONTEXT_PREEMPT_IRQSAVE => "external preempt+irq-save context",
        context => panic!("unknown external lock context {context}"),
    }
}
