//! Native scheduler and CPU context bindings for portable `ax-sync` locks.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(feature = "lockdep")]
use ax_sync::lockdep::LockdepOps;
use ax_sync::{
    context::{
        CONTEXT_PREEMPT, CONTEXT_PREEMPT_IRQSAVE, CONTEXT_RAW, ContextOps, ContextState,
        HardIrqOps, IrqReturnOps,
    },
    impl_extern_trait,
    rwlock::{
        RawRwLockOps, ReadState, RwLockOps, RwLockPolicy, RwLockRequest, RwLockStorage, WriteState,
    },
    spin::{RawSpinOps, SpinForceOps, SpinOps, SpinPolicy, SpinRequest, SpinState, SpinStorage},
};
use ax_task::runtime::{cpu::LocalIrqState, sync as native, task_runtime};

#[cfg(all(feature = "host-test", not(target_os = "none")))]
mod host_mutex;
#[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
mod mutex;

struct RuntimeContext;

// SAFETY: the runtime bridge preserves CPU locality and saves/restores the
// matching raw IRQ and preemption state, restoring IRQs first in combined mode.
#[impl_extern_trait]
unsafe impl ContextOps for RuntimeContext {
    fn enter(context: u8) -> ContextState {
        // SAFETY: this is the runtime's paired callback set for this CPU.
        from_task_state(unsafe { native::context_enter(context, &CONTEXT_OPERATIONS) })
    }

    unsafe fn exit(context: u8, state: ContextState) {
        // SAFETY: the caller returns this runtime's original token on the
        // originating CPU, with the same mode and callback set.
        unsafe { native::context_exit(context, into_task_state(state), &CONTEXT_OPERATIONS) };
    }
}

// SAFETY: the IRQ epilogue awaits the original preemption token while local
// IRQs are still disabled, and completes pending scheduler work at return.
#[impl_extern_trait]
unsafe impl IrqReturnOps for RuntimeContext {
    fn irq_return_preempt_enter() -> usize {
        // SAFETY: this is the runtime callback set used by its IRQ epilogue.
        unsafe { native::irq_return_preempt_enter(&CONTEXT_OPERATIONS) }
    }

    unsafe fn irq_return_preempt_exit(state: usize) {
        // SAFETY: the outer IRQ guard is still active and this token is paired.
        unsafe { native::irq_return_preempt_exit(state, &CONTEXT_OPERATIONS) };
    }
}

// SAFETY: the kernel IRQ entry/exit path reports the matching scopes on this CPU.
#[impl_extern_trait]
unsafe impl HardIrqOps for RuntimeContext {
    fn hardirq_enter() {
        native::hardirq_enter(&CONTEXT_OPERATIONS);
    }

    fn hardirq_exit() {
        native::hardirq_exit(&CONTEXT_OPERATIONS);
    }
}

struct RuntimeSpin;

// SAFETY: the native bridge serializes the atomic word, enforces Acquire/
// Release, and retains its native preemption token until a matching unlock.
#[impl_extern_trait]
unsafe impl SpinOps for RuntimeSpin {
    fn init(_: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        spin_acquire(req)
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        spin_try_acquire(req)
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        spin_unlock(storage, state);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        native::spin_is_locked(spin_word(storage))
    }

    fn destroy(_: &mut SpinStorage) {}
}

// SAFETY: Raw mode uses the same atomic state and diagnostic identity as
// SpinOps, but the native bridge performs no execution-context operations.
#[impl_extern_trait]
unsafe impl RawSpinOps for RuntimeSpin {
    unsafe fn lock_raw(req: SpinRequest<'_>) -> SpinState {
        spin_acquire(req)
    }

    unsafe fn try_lock_raw(req: SpinRequest<'_>) -> Option<SpinState> {
        spin_try_acquire(req)
    }

    unsafe fn unlock_raw(storage: &SpinStorage, state: SpinState) {
        spin_unlock(storage, state);
    }
}

// SAFETY: the scheduler's force release removes the native diagnostic record
// for this exact forgotten acquisition and releases the same atomic word.
#[impl_extern_trait]
unsafe impl SpinForceOps for RuntimeSpin {
    unsafe fn force_unlock(storage: &SpinStorage, lock_addr: usize) {
        // SAFETY: this trait method requires the matching forgotten native
        // ordinary acquisition with no remaining references to its data.
        unsafe { native::spin_force_release(spin_word(storage), lock_addr, CONTEXT_PREEMPT) };
    }
}

struct RuntimeRwLock;

// SAFETY: one native word tracks shared readers and the exclusive writer.
// The native bridge applies preemption and retains the matching release state.
#[impl_extern_trait]
unsafe impl RwLockOps for RuntimeRwLock {
    fn init(_: &mut RwLockStorage) {}

    fn read(req: RwLockRequest<'_>) -> ReadState {
        let (key, context) = rw_acquire(req, LOCK_MODE_READ);
        ReadState::with_context(key, context)
    }

    fn try_read(req: RwLockRequest<'_>) -> Option<ReadState> {
        let (key, context) = rw_try_acquire(req, LOCK_MODE_READ)?;
        Some(ReadState::with_context(key, context))
    }

    unsafe fn read_unlock(storage: &RwLockStorage, state: ReadState) {
        let context = state.context();
        // SAFETY: read and try_read put a NativeAcquisition in this token.
        let key = unsafe { state.take::<NativeAcquisition>() };
        rw_unlock(storage, key, context, LOCK_MODE_READ);
    }

    fn write(req: RwLockRequest<'_>) -> WriteState {
        let (key, context) = rw_acquire(req, LOCK_MODE_WRITE);
        WriteState::with_context(key, context)
    }

    fn try_write(req: RwLockRequest<'_>) -> Option<WriteState> {
        let (key, context) = rw_try_acquire(req, LOCK_MODE_WRITE)?;
        Some(WriteState::with_context(key, context))
    }

    unsafe fn write_unlock(storage: &RwLockStorage, state: WriteState) {
        let context = state.context();
        // SAFETY: write and try_write put a NativeAcquisition in this token.
        let key = unsafe { state.take::<NativeAcquisition>() };
        rw_unlock(storage, key, context, LOCK_MODE_WRITE);
    }

    fn is_locked(storage: &RwLockStorage) -> bool {
        rw_word(storage).load(Ordering::Acquire) != 0
    }

    fn is_locked_exclusive(storage: &RwLockStorage) -> bool {
        rw_word(storage).load(Ordering::Acquire) & RW_WRITER != 0
    }

    fn destroy(_: &mut RwLockStorage) {}
}

// SAFETY: the Raw policy uses the same native atomic and diagnostic state, but
// does not enter, exit, or otherwise take over the caller's execution context.
#[impl_extern_trait]
unsafe impl RawRwLockOps for RuntimeRwLock {
    unsafe fn read_raw(req: RwLockRequest<'_>) -> ReadState {
        Self::read(req)
    }

    unsafe fn try_read_raw(req: RwLockRequest<'_>) -> Option<ReadState> {
        Self::try_read(req)
    }

    unsafe fn read_unlock_raw(storage: &RwLockStorage, state: ReadState) {
        // SAFETY: raw reads have the same token layout; its key selects Raw mode.
        unsafe { Self::read_unlock(storage, state) }
    }

    unsafe fn write_raw(req: RwLockRequest<'_>) -> WriteState {
        Self::write(req)
    }

    unsafe fn try_write_raw(req: RwLockRequest<'_>) -> Option<WriteState> {
        Self::try_write(req)
    }

    unsafe fn write_unlock_raw(storage: &RwLockStorage, state: WriteState) {
        // SAFETY: raw writes have the same token layout; its key selects Raw mode.
        unsafe { Self::write_unlock(storage, state) }
    }

    unsafe fn force_read_decrement_raw(storage: &RwLockStorage, lock_addr: usize) {
        // SAFETY: the caller owns a forgotten native raw reader and retains
        // its exclusion until the reader decrement has completed.
        unsafe { native::rwlock_force_read_decrement(rw_word(storage), lock_addr, CONTEXT_RAW) };
    }
}

#[cfg(feature = "lockdep")]
struct RuntimeLockdep;

// SAFETY: the scheduler owns and synchronizes the same lockdep recorder used
// by the native acquisition and release transactions.
#[cfg(feature = "lockdep")]
#[impl_extern_trait]
unsafe impl LockdepOps for RuntimeLockdep {
    fn set_trace_enabled(enabled: bool) {
        native::set_lockdep_trace_enabled(enabled);
    }

    fn dump_trace() {
        native::dump_lockdep_trace();
    }
}

const LOCK_MODE_READ: u8 = 1;
const LOCK_MODE_WRITE: u8 = 2;
// The native ax-task read/write bridge uses the most significant word bit.
const RW_WRITER: usize = 1 << (usize::BITS - 1);

struct NativeAcquisition {
    lock_addr: usize,
    mode: u8,
}

const _: () = {
    SpinState::check_layout::<NativeAcquisition>();
    ReadState::check_layout::<NativeAcquisition>();
    WriteState::check_layout::<NativeAcquisition>();
};

fn spin_word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: RuntimeSpin always uses the const-ready native atomic storage.
    unsafe { storage.native() }
}

fn spin_request(req: SpinRequest<'_>) -> native::SpinAcquireRequest<'_> {
    native::SpinAcquireRequest {
        locked: spin_word(req.storage()),
        class: native::LockClass {
            class_id: req.metadata().class_id(),
            class_key: req.metadata().class_key(),
        },
        lock_addr: req.lock_addr(),
        context: match req.policy() {
            SpinPolicy::Preempt => CONTEXT_PREEMPT,
            SpinPolicy::IrqSave => CONTEXT_PREEMPT_IRQSAVE,
            SpinPolicy::Raw => CONTEXT_RAW,
        },
        subclass: req.subclass(),
        caller: req.caller(),
    }
}

fn spin_acquire(req: SpinRequest<'_>) -> SpinState {
    let request = spin_request(req);
    let key = NativeAcquisition {
        lock_addr: request.lock_addr,
        mode: request.context,
    };
    // SAFETY: the ax-sync request borrows the native word and static class
    // metadata of this lock. The selected callback set matches its policy.
    let state = unsafe { native::spin_acquire(request, lock_context(key.mode)) };
    SpinState::with_context(key, from_task_state(state))
}

fn spin_try_acquire(req: SpinRequest<'_>) -> Option<SpinState> {
    let request = spin_request(req);
    let key = NativeAcquisition {
        lock_addr: request.lock_addr,
        mode: request.context,
    };
    // SAFETY: the request and callbacks pair as for blocking acquisition.
    let (acquired, state) = unsafe { native::spin_try_acquire(request, lock_context(key.mode)) };
    acquired.then(|| SpinState::with_context(key, from_task_state(state)))
}

fn spin_unlock(storage: &SpinStorage, state: SpinState) {
    let context = state.context();
    // SAFETY: RuntimeSpin creates every token used by this pair of bindings.
    let key = unsafe { state.take::<NativeAcquisition>() };
    // SAFETY: the consumed guard token identifies this acquisition and its
    // original callback set. No access through the guard survives release.
    unsafe {
        native::spin_release(
            spin_word(storage),
            key.lock_addr,
            key.mode,
            into_task_state(context),
            lock_context(key.mode),
        )
    };
}

fn rw_word(storage: &RwLockStorage) -> &AtomicUsize {
    // SAFETY: RuntimeRwLock always uses the const-ready native atomic storage.
    unsafe { storage.native() }
}

fn rw_request(req: RwLockRequest<'_>, mode: u8) -> native::RwLockAcquireRequest<'_> {
    native::RwLockAcquireRequest {
        state: rw_word(req.storage()),
        class: native::LockClass {
            class_id: req.metadata().class_id(),
            class_key: req.metadata().class_key(),
        },
        lock_addr: req.lock_addr(),
        context: match req.policy() {
            RwLockPolicy::Preempt => CONTEXT_PREEMPT,
            RwLockPolicy::IrqSave => CONTEXT_PREEMPT_IRQSAVE,
            RwLockPolicy::Raw => CONTEXT_RAW,
        },
        mode,
        caller: req.caller(),
    }
}

fn rw_acquire(req: RwLockRequest<'_>, mode: u8) -> (NativeAcquisition, ContextState) {
    let request = rw_request(req, mode);
    let key = NativeAcquisition {
        lock_addr: request.lock_addr,
        mode: request.context,
    };
    // SAFETY: the request borrows this native word and static class metadata
    // and the callback set matches the selected execution context.
    let state = unsafe { native::rwlock_acquire(request, lock_context(key.mode)) };
    (key, from_task_state(state))
}

fn rw_try_acquire(req: RwLockRequest<'_>, mode: u8) -> Option<(NativeAcquisition, ContextState)> {
    let request = rw_request(req, mode);
    let key = NativeAcquisition {
        lock_addr: request.lock_addr,
        mode: request.context,
    };
    // SAFETY: the request and callbacks pair as for blocking acquisition.
    let (acquired, state) = unsafe { native::rwlock_try_acquire(request, lock_context(key.mode)) };
    acquired.then(|| (key, from_task_state(state)))
}

fn rw_unlock(storage: &RwLockStorage, key: NativeAcquisition, state: ContextState, mode: u8) {
    // SAFETY: the calling release path consumes its matching reader or writer
    // token, and retains its execution context until the word is released.
    unsafe {
        native::rwlock_release(
            rw_word(storage),
            key.lock_addr,
            key.mode,
            into_task_state(state),
            mode,
            lock_context(key.mode),
        )
    };
}

fn lock_context(mode: u8) -> &'static native::ContextOperations {
    if mode == CONTEXT_PREEMPT_IRQSAVE {
        &OUTER_IRQ_CONTEXT
    } else {
        &CONTEXT_OPERATIONS
    }
}

// The irqsave wrapper enters the same combined runtime context before
// acquisition, then restores it after native release or a failed acquisition.
// Keep the combined mode for lockdep without saving or restoring it twice.
static OUTER_IRQ_CONTEXT: native::ContextOperations = native::ContextOperations {
    preempt_enter: || 0,
    preempt_exit: |_| {},
    irq_save_and_disable: || 0,
    irq_restore: |_| {},
    ..CONTEXT_OPERATIONS
};

fn from_task_state(state: native::ContextState) -> ContextState {
    ContextState::new(state.preempt(), state.irq())
}

fn into_task_state(state: ContextState) -> native::ContextState {
    native::ContextState::new(state.preempt(), state.irq())
}

fn context_preempt_enter() -> usize {
    crate::guard::enter_lock_preempt().map_or(0, cpu_local::PreemptionToken::into_raw)
}

unsafe fn context_preempt_exit(state: usize) {
    if state == 0 {
        return;
    }
    // SAFETY: the state is the paired token from this runtime on the same CPU.
    let token = unsafe { cpu_local::PreemptionToken::from_raw(state) }
        .expect("a live synchronization guard must retain its preemption owner");
    crate::guard::exit_preempt(token);
}

unsafe fn context_preempt_exit_irq_return(state: usize) {
    if state != 0 {
        // SAFETY: the IRQ-return scope holds the paired runtime token.
        let token = unsafe { cpu_local::PreemptionToken::from_raw(state) }
            .expect("an IRQ-return guard must retain its preemption owner");
        crate::guard::exit_preempt_from_irq_return(token);
    }
    crate::clock_event_runtime::finish_deferred_rearm();
}

fn context_irq_save_and_disable() -> usize {
    task_runtime::local_irq_save_and_disable().into_raw()
}

unsafe fn context_irq_restore(state: usize) {
    // SAFETY: the bridge retains the exact opaque token from this provider's
    // matching save operation and restores it in the same protected scope.
    unsafe {
        task_runtime::local_irq_restore(LocalIrqState::from_raw(state));
    }
}

fn context_hardirq_enter() {
    #[cfg(feature = "irq-time-accounting")]
    crate::irq_time::enter();
}

fn context_hardirq_exit() {
    #[cfg(feature = "irq-time-accounting")]
    crate::irq_time::exit();
}

static CONTEXT_OPERATIONS: ax_task::runtime::sync::ContextOperations =
    ax_task::runtime::sync::ContextOperations {
        preempt_enter: context_preempt_enter,
        preempt_exit: context_preempt_exit,
        preempt_exit_irq_return: context_preempt_exit_irq_return,
        irq_save_and_disable: context_irq_save_and_disable,
        irq_restore: context_irq_restore,
        hardirq_enter: context_hardirq_enter,
        hardirq_exit: context_hardirq_exit,
    };
