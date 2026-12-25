//! Synchronization interfaces required by the virtual filesystem.
//!
//! | Minimum capability | Call context | Work while locked | Failure fallback | Provider responsibility |
//! |---|---|---|---|---|
//! | `mutex` and `spin` | Task paths; spin locks also protect state reached from IRQ-sensitive paths | Mutex-protected namespace and registry state; spin-protected inode, mount, and metadata state | Mutex try operations do not wait; lock acquisition otherwise follows the selected backend | Preserve exclusive ownership, acquire/release ordering, pairing, and progress for every call site |
//! | `context` with spin | Paths using `lock_irqsave` | Keep the existing critical section and restore the caller's prior IRQ/preemption state | Failed attempts restore the state captured by that attempt | Implement `ContextOps`; never enable interrupts unconditionally or restore another acquisition's token |
//! | Optional `lock-api` | Final-system binding only | Bind only the enabled mutex and spin interfaces | No binding selected means a used lock reports the missing provider | Supply `RawMutex`/`RawSpinLock` implementations satisfying the documented context contract |
//!
//! The VFS exports only the lock families it uses. Its mutex contract allows
//! waiting but does not require the backend itself to sleep. Spin and
//! irq-save call sites must remain non-sleeping and preserve context state.
//!
//! Bindings are process-image-wide. The VFS initializes its own dynamic locks
//! before publication. An image that also contains another crate's directly
//! const-constructed spin locks is not supported with an external spin
//! binding unless that crate preheats every such lock before first use.

#[cfg(feature = "lock-api")]
pub use ax_sync::lock_api::{RawMutex, bind_mutex, bind_spin_lock};
pub use ax_sync::{context, impl_extern_trait, mutex, spin};
