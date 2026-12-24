//! Scheduler-owned locks, wait queues and IRQ waiting.
//!
//! Runtime providers use [`crate::runtime::sync`] for PI, blocking and lockdep
//! capabilities. The bridge shares the scheduler's waiters, donation graph
//! and wakeup state.

#[doc(hidden)]
pub(crate) mod bridge;
mod context;
mod migration;
pub use migration::MigrationGuard;
mod local_lock;
#[cfg(feature = "lockdep")]
pub(crate) mod lockdep;
pub(crate) mod mutex;
mod rt_rwlock;
mod rt_spin;
mod rwsem;
mod semaphore;
pub(crate) mod wait;
pub use semaphore::{Semaphore, SemaphoreError};
pub use wait::WaitOrder;

#[cfg(feature = "fault-injection")]
pub use crate::thread::current::park::fail_next_park_timer_registration;
mod spin;
pub use local_lock::{LocalLock, LocalLockGuard};
pub use rt_rwlock::{RtSpinRwLock, RtSpinRwLockReadGuard, RtSpinRwLockWriteGuard};
use rt_spin::RtCriticalGuard;
pub use rt_spin::{RtSpinLock, RtSpinLockGuard};
pub use rwsem::{RwSemaphore, RwSemaphoreBackend, RwSemaphoreReadGuard, RwSemaphoreWriteGuard};
#[cfg(feature = "lockdep")]
pub use {
    self::lockdep::LockSubclass, self::lockdep::dump_lockdep_trace,
    self::lockdep::set_lockdep_trace_enabled,
};

pub use self::mutex::{
    InterruptibleMutexExt, LockdepMutexExt, Mutex, MutexBackend, MutexGuard, PiWaitError,
    TimedMutexExt,
};
mod stream_buffer;
pub use self::stream_buffer::{
    IrqSendOutcome, StreamBuffer, StreamBufferError, StreamConsumer, StreamIrqProducer,
    StreamProducer, StreamRecvError, StreamSendError,
};
#[cfg(feature = "fault-injection")]
pub use self::stream_buffer::{StreamBufferProbe, StreamStateHold};
#[cfg(not(feature = "lockdep"))]
/// Lockdep subclass identifier retained when lockdep support is disabled.
pub type LockSubclass = u32;
#[cfg(not(feature = "lockdep"))]
/// No-op when lockdep support is disabled; enabled builds toggle trace recording.
pub const fn set_lockdep_trace_enabled(_enabled: bool) {}
#[cfg(not(feature = "lockdep"))]
/// No-op when lockdep support is disabled; enabled builds dump the trace buffer.
pub const fn dump_lockdep_trace() {}

pub use self::context::{
    IrqReturnPreemptGuard, IrqSaveGuard, PreemptGuard, PreemptIrqSaveGuard, hardirq_enter,
    hardirq_exit,
};
pub use crate::sync::{
    spin::{
        RawSpinLock, RawSpinLockGuard, RawSpinLockIrqSaveBackend, RawSpinLockIrqSaveGuard,
        RawSpinLockUnpinnedGuard, RawSpinRwLock, RawSpinRwLockIrqSaveReadGuard,
        RawSpinRwLockIrqSaveWriteGuard, RawSpinRwLockReadGuard, RawSpinRwLockUnpinnedReadGuard,
        RawSpinRwLockUnpinnedWriteGuard, RawSpinRwLockWriteGuard,
    },
    wait_queue::{
        WaitQueue, WaitQueueRegistration, WaitQueueWakeOutcome, WaitQueueWakeToken,
        wait_until_registered, wait_until_registered_deadline,
    },
};

pub mod irq;

pub mod membarrier;

pub(crate) mod wait_queue;
