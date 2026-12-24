//! Host-test `ax-sync` provider backed by `ax_task::runtime::sync`.
//!
//! Bare-metal builds keep `ax-runtime` as the sole synchronization provider.
//! Host tests that depend on `ax-sync` without `ax-runtime` (for example to
//! avoid cyclic dev-dependencies when `ax-runtime/paging` depends on `ax-mm`)
//! enable `ax-task/host-sync-provider` in non-bare-metal dev-dependencies.
//! Spin and read-write lock algorithms delegate directly to
//! `ax_task::runtime::sync`; only execution-context callbacks use minimal
//! no-op host stand-ins.
//!
//! `ax-crate-interface::impl_interface` exports global interface symbols, so a
//! binary must link at most one `ax-sync` provider. Do not build a target that
//! enables `ax-task/host-sync-provider` in the same binary as `ax-runtime` (for
//! example a workspace-wide `cargo test --workspace` run); run host tests per
//! package via `cargo xtask test` or `cargo test -p <package>`.

use core::{
    panic::Location,
    sync::atomic::{AtomicBool, AtomicUsize},
};

use ax_sync::interface::{
    AcquireResult, ContextOps, ContextState, LockMetadata, RwLockOps, SpinOps,
};

use super::{
    ContextOperations, ContextState as TaskContextState, LockClass, RwLockAcquireRequest,
    SpinAcquireRequest, context_enter, context_exit, hardirq_enter, hardirq_exit,
    irq_return_preempt_enter, irq_return_preempt_exit, rwlock_acquire, rwlock_force_read_decrement,
    rwlock_release, rwlock_try_acquire, spin_acquire, spin_force_release, spin_is_locked,
    spin_release, spin_try_acquire,
};

const fn into_sync_context_state(state: TaskContextState) -> ContextState {
    ContextState::new(state.preempt(), state.irq())
}

const fn into_task_context_state(state: ContextState) -> TaskContextState {
    TaskContextState::new(state.preempt(), state.irq())
}

fn host_preempt_enter() -> usize {
    0
}

unsafe fn host_preempt_exit(_state: usize) {}

unsafe fn host_preempt_exit_irq_return(_state: usize) {}

fn host_irq_save_and_disable() -> usize {
    0
}

unsafe fn host_irq_restore(_state: usize) {}

fn host_noop() {}

static HOST_CONTEXT_OPERATIONS: ContextOperations = ContextOperations {
    preempt_enter: host_preempt_enter,
    preempt_exit: host_preempt_exit,
    preempt_exit_irq_return: host_preempt_exit_irq_return,
    irq_save_and_disable: host_irq_save_and_disable,
    irq_restore: host_irq_restore,
    hardirq_enter: host_noop,
    hardirq_exit: host_noop,
};

struct HostTaskContextOps;

#[ax_crate_interface::impl_interface]
impl ContextOps for HostTaskContextOps {
    fn enter(context: u8) -> ContextState {
        into_sync_context_state(context_enter(context, &HOST_CONTEXT_OPERATIONS))
    }

    fn exit(context: u8, state: ContextState) {
        context_exit(
            context,
            into_task_context_state(state),
            &HOST_CONTEXT_OPERATIONS,
        );
    }

    fn irq_return_preempt_enter() -> usize {
        irq_return_preempt_enter(&HOST_CONTEXT_OPERATIONS)
    }

    fn irq_return_preempt_exit(state: usize) {
        // SAFETY: `ax-sync` returns only the token created by the paired enter.
        unsafe { irq_return_preempt_exit(state, &HOST_CONTEXT_OPERATIONS) };
    }

    fn hardirq_enter() {
        hardirq_enter(&HOST_CONTEXT_OPERATIONS);
    }

    fn hardirq_exit() {
        hardirq_exit(&HOST_CONTEXT_OPERATIONS);
    }
}

struct HostTaskSpinOps;

#[ax_crate_interface::impl_interface]
impl SpinOps for HostTaskSpinOps {
    fn acquire(
        locked: &AtomicBool,
        metadata: &LockMetadata,
        lock_addr: usize,
        context: u8,
        subclass: u32,
        caller: &'static Location<'static>,
    ) -> ContextState {
        let context_state = spin_acquire(
            SpinAcquireRequest {
                locked,
                class: LockClass {
                    class_id: metadata.class_id(),
                    class_key: metadata.class_key(),
                },
                lock_addr,
                context,
                subclass,
                caller,
            },
            &HOST_CONTEXT_OPERATIONS,
        );
        into_sync_context_state(context_state)
    }

    fn try_acquire(
        locked: &AtomicBool,
        metadata: &LockMetadata,
        lock_addr: usize,
        context: u8,
        subclass: u32,
        caller: &'static Location<'static>,
    ) -> AcquireResult {
        let (acquired, context_state) = spin_try_acquire(
            SpinAcquireRequest {
                locked,
                class: LockClass {
                    class_id: metadata.class_id(),
                    class_key: metadata.class_key(),
                },
                lock_addr,
                context,
                subclass,
                caller,
            },
            &HOST_CONTEXT_OPERATIONS,
        );
        AcquireResult::new(acquired, into_sync_context_state(context_state))
    }

    fn release(locked: &AtomicBool, lock_addr: usize, context: u8, context_state: ContextState) {
        spin_release(
            locked,
            lock_addr,
            context,
            into_task_context_state(context_state),
            &HOST_CONTEXT_OPERATIONS,
        );
    }

    fn force_release(locked: &AtomicBool, lock_addr: usize, context: u8) {
        spin_force_release(locked, lock_addr, context);
    }

    fn is_locked(locked: &AtomicBool) -> bool {
        spin_is_locked(locked)
    }
}

struct HostTaskRwLockOps;

#[ax_crate_interface::impl_interface]
impl RwLockOps for HostTaskRwLockOps {
    fn acquire(
        state: &AtomicUsize,
        metadata: &LockMetadata,
        lock_addr: usize,
        context: u8,
        mode: u8,
        caller: &'static Location<'static>,
    ) -> ContextState {
        let context_state = rwlock_acquire(
            RwLockAcquireRequest {
                state,
                class: LockClass {
                    class_id: metadata.class_id(),
                    class_key: metadata.class_key(),
                },
                lock_addr,
                context,
                mode,
                caller,
            },
            &HOST_CONTEXT_OPERATIONS,
        );
        into_sync_context_state(context_state)
    }

    fn try_acquire(
        state: &AtomicUsize,
        metadata: &LockMetadata,
        lock_addr: usize,
        context: u8,
        mode: u8,
        caller: &'static Location<'static>,
    ) -> AcquireResult {
        let (acquired, context_state) = rwlock_try_acquire(
            RwLockAcquireRequest {
                state,
                class: LockClass {
                    class_id: metadata.class_id(),
                    class_key: metadata.class_key(),
                },
                lock_addr,
                context,
                mode,
                caller,
            },
            &HOST_CONTEXT_OPERATIONS,
        );
        AcquireResult::new(acquired, into_sync_context_state(context_state))
    }

    fn release(
        state: &AtomicUsize,
        lock_addr: usize,
        context: u8,
        context_state: ContextState,
        mode: u8,
    ) {
        rwlock_release(
            state,
            lock_addr,
            context,
            into_task_context_state(context_state),
            mode,
            &HOST_CONTEXT_OPERATIONS,
        );
    }

    fn force_read_decrement(state: &AtomicUsize, lock_addr: usize, context: u8) {
        rwlock_force_read_decrement(state, lock_addr, context);
    }
}
