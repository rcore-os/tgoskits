//! Statically bound, OS-independent synchronization.
//!
//! Each lock family opts into a separate interface. The final program binds
//! each used interface once, either directly or through a `lock_api` 0.5
//! adapter. An external provider crate linked only for its exports should be
//! imported as `use provider_crate as _;`.
//!
//! Ordinary mutexes require exclusive access and permit sleeping while
//! waiting, without promising sleeping, priority inheritance, fairness, or
//! interrupt safety. Spin locks and spin read/write locks must not sleep and
//! normally prevent preemption. IRQ-save methods additionally mask local
//! interrupts; unsafe raw methods require the caller to arrange its context.
//!
//! Supported features are `mutex`, `spin`, `rwlock`, `context`, `lockdep`,
//! `lock-api`, and `host-test`. The default is empty. Feature unification only
//! adds entry points; unused capabilities do not add provider requirements.
//! Native locks are const-ready. Erased `lock_api` backends must be initialized
//! exclusively before publication: use `new_initialized` for dynamic locks,
//! or `init_backend` for a const/static construction. Raw objects and their
//! acquisition tokens must fit inline, with no allocator fallback.

#![no_std]

#[cfg(all(target_arch = "riscv32", not(feature = "rv32-single-hart")))]
compile_error!("RV32 ax-sync requires the explicit rv32-single-hart atomic profile");

#[doc(hidden)]
pub mod atomic {
    #[cfg(not(target_arch = "riscv32"))]
    pub use core::sync::atomic::AtomicU64;

    #[cfg(target_arch = "riscv32")]
    pub use portable_atomic::AtomicU64;
}

pub use trait_ffi::impl_extern_trait;

#[cfg(any(feature = "spin", feature = "rwlock", feature = "context"))]
mod context_state;
#[cfg(any(feature = "mutex", feature = "spin", feature = "rwlock"))]
mod inline_backend;
#[cfg(any(feature = "mutex", feature = "spin", feature = "rwlock"))]
mod metadata;

#[cfg(feature = "context")]
pub mod context;
#[cfg(all(feature = "host-test", not(target_os = "none")))]
pub mod host;
#[cfg(feature = "lock-api")]
pub mod lock_api;
#[cfg(feature = "lockdep")]
pub mod lockdep;
#[cfg(feature = "mutex")]
pub mod mutex;
#[cfg(feature = "rwlock")]
pub mod rwlock;
#[cfg(feature = "spin")]
pub mod spin;

#[cfg(feature = "context")]
pub use context::{
    IrqReturnPreemptGuard, IrqSaveGuard, PreemptGuard, PreemptIrqSaveGuard, hardirq_enter,
    hardirq_exit, irq_restore, irq_save_and_disable,
};
#[cfg(feature = "lockdep")]
pub use lockdep::{dump_lockdep_trace, set_lockdep_trace_enabled};
#[cfg(feature = "mutex")]
pub use mutex::{LockSubclass, Mutex, MutexGuard};
#[cfg(feature = "rwlock")]
pub use rwlock::{
    RawSpinRwLock, RawSpinRwLockReadGuard, RawSpinRwLockReadGuardBase,
    RawSpinRwLockUnpinnedReadGuard, RawSpinRwLockUnpinnedWriteGuard, RawSpinRwLockWriteGuard,
    RawSpinRwLockWriteGuardBase,
};
#[cfg(all(feature = "rwlock", feature = "context"))]
pub use rwlock::{RawSpinRwLockIrqSaveReadGuard, RawSpinRwLockIrqSaveWriteGuard};
#[cfg(all(feature = "spin", feature = "context"))]
pub use spin::RawSpinLockIrqSaveGuard;
#[cfg(feature = "spin")]
pub use spin::{RawSpinLock, RawSpinLockGuard, RawSpinLockGuardBase, RawSpinLockUnpinnedGuard};
