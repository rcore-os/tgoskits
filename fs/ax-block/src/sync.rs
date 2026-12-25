//! Synchronization interfaces required by the portable block layer.
//!
//! | Minimum capability | Call context | Work while locked | Failure fallback | Provider responsibility |
//! |---|---|---|---|---|
//! | `mutex` | Task paths that protect access and cache state | State transitions and device/cache bookkeeping | Try-lock failure remains non-blocking where used; callers retain their existing retry/error path | Preserve non-recursive exclusion, acquire/release ordering, pairing, and forward progress |
//! | `spin` and `context` | Queue, completion, and IRQ-sensitive paths using irq-save guards | Short state updates and extracting work for later processing | Failed tries leave the lock unheld and restore only their own saved context | Never sleep; honor ordinary preemption policy and restore the exact prior IRQ/preemption state |
//! | `rwlock` | Runtime registrar and task-operation snapshots | Read or replace published callback references | No lock family is substituted for another; existing lookup/registration result is preserved | Keep reader/writer ownership distinct and pair each release with its own state |
//! | Optional `lock-api` | Final-system binding only | Bind enabled mutex, spin, and rwlock families independently | No binding selected means a used family reports the missing provider | Implement each advertised `Raw*` contract; a raw extension is not inferred from an ordinary `RawMutex`/`RawRwLock` |
//!
//! The block layer uses irq-save spin locks in paths that must not sleep.
//! Providers must validate those call sites and preserve per-acquisition
//! context state. Mutex backends may wait only at the crate's task-context
//! mutex call sites.
//!
//! Bindings are process-image-wide. The block layer preheats its dynamic
//! locks, including its lazily published static registries. An image that
//! also contains another crate's directly const-constructed spin or rw locks
//! is not supported with an external backend unless that crate preheats each
//! such lock before first use.

#[cfg(feature = "lock-api")]
pub use ax_sync::lock_api::{RawMutex, RawRwLock, bind_mutex, bind_rwlock, bind_spin_lock};
pub use ax_sync::{context, impl_extern_trait, mutex, rwlock, spin};
