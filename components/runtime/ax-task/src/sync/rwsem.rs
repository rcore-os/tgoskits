//! Reader/writer sleeping locks sharing Linux RT's single-writer PI gate.

use alloc::sync::Arc;
use core::{
    cell::UnsafeCell,
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{RawSpinLock, mutex::MutexBackend};
#[cfg(feature = "lockdep")]
use super::{
    lockdep::HeldLockKind,
    mutex::lockdep::{LockdepAcquire, LockdepAcquireRequest},
};
use crate::{
    runtime::{context::runtime_task_system, sync::rt_lock::RtLockWaitGuard},
    thread::{
        ThreadCore, ThreadWakeHandle,
        current::{self, CurrentParkStart},
    },
};

/// Raw implementation of a sleeping reader/writer semaphore.
///
/// A writer prevents new readers through its PI mutex, then waits for existing
/// readers to drain. Existing readers have no single owner to receive PI;
/// they must finish their critical sections, as with Linux `rwbase_rt`.
struct RwSemaphoreBackend {
    gate: MutexBackend,
    readers: AtomicUsize,
    drain: RawSpinLock<Option<DrainWake>>,
}

enum DrainWake {
    Ordinary(ThreadWakeHandle),
    RtLock {
        core: Arc<ThreadCore>,
        generation: u64,
    },
}

impl DrainWake {
    fn wake(self) {
        match self {
            Self::Ordinary(wake) => {
                wake.wake();
            }
            Self::RtLock { core, generation } => {
                runtime_task_system()
                    .expect("reader drain retains its task system")
                    .wake_rt_lock_park(&core, generation);
            }
        }
    }
}

impl RwSemaphoreBackend {
    #[track_caller]
    const fn new(gate: MutexBackend) -> Self {
        Self {
            gate,
            readers: AtomicUsize::new(0),
            drain: Self::new_drain(),
        }
    }

    // The internal wait slot has its own class, distinct from the public lock.
    const fn new_drain() -> RawSpinLock<Option<DrainWake>> {
        RawSpinLock::new(None)
    }

    fn add_reader(&self) {
        self.readers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |readers| {
                readers.checked_add(1)
            })
            .expect("reader reference count exhausted");
    }

    fn drain_readers(&self) {
        if self.readers.load(Ordering::Acquire) == 0 {
            return;
        }
        let _saved_state = self
            .gate
            .is_rt_lock()
            .then(|| RtLockWaitGuard::enter().expect("save RT writer wait state"));
        loop {
            let CurrentParkStart::Prepared(park) =
                current::begin_current_park().expect("prepare reader drain park")
            else {
                continue;
            };
            let wake = if self.gate.is_rt_lock() {
                DrainWake::RtLock {
                    core: current::current_thread_core_arc().expect("current writer"),
                    generation: park.generation(),
                }
            } else {
                DrainWake::Ordinary(park.wake_handle())
            };
            let mut drain = self.drain.lock();
            if self.readers.load(Ordering::Acquire) == 0 {
                drop(drain);
                park.cancel().expect("cancel completed reader drain");
                return;
            }
            assert!(drain.is_none(), "the writer gate owns one drain waiter");
            *drain = Some(wake);
            drop(drain);
            park.commit().expect("commit reader drain park");
            let stale = self.drain.lock().take();
            drop(stale);
            if self.readers.load(Ordering::Acquire) == 0 {
                return;
            }
        }
    }
}

/// Exclusive PI admission. A reader keeps this only while registering,
/// whereas a writer retains it through reader drain and the entire write.
struct Admission<'a>(&'a MutexBackend);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        // SAFETY: admission is created only after a successful PI acquisition,
        // is never transferred to another task, and releases exactly once.
        unsafe { self.0.unlock_pi() };
    }
}

impl RwSemaphoreBackend {
    fn admit(&self) -> Admission<'_> {
        self.gate.lock_pi();
        Admission(&self.gate)
    }

    fn try_admit(&self) -> Option<Admission<'_>> {
        self.gate.try_lock_pi().then(|| Admission(&self.gate))
    }

    fn release_reader(&self) {
        if self.readers.fetch_sub(1, Ordering::AcqRel) == 1 {
            let wake = self.drain.lock().take();
            if let Some(wake) = wake {
                wake.wake();
            }
        }
    }

    #[cfg(feature = "lockdep")]
    #[track_caller]
    fn prepare(&self, kind: HeldLockKind, is_try: bool) -> LockdepAcquire<'_> {
        LockdepAcquire::prepare_sleeping(
            LockdepAcquireRequest {
                map: self.gate.lockdep.view(),
                addr: self.addr(),
                caller: core::panic::Location::caller(),
                subclass: 0,
                is_try,
            },
            kind,
            "rwsem",
        )
    }

    #[cfg(feature = "lockdep")]
    fn release_lockdep(&self) {
        super::lockdep::release_task(self.addr());
        super::lockdep::Lockdep::release("rwsem", self.addr(), None);
    }

    #[cfg(feature = "lockdep")]
    fn addr(&self) -> usize {
        core::ptr::from_ref(self) as usize
    }
}

/// A sleeping, non-recursive reader/writer semaphore with a PI writer gate.
/// A queued writer can block subsequent readers, including recursive readers.
pub struct RwSemaphore<T: ?Sized> {
    raw: RwSemaphoreBackend,
    data: UnsafeCell<T>,
}

// SAFETY: readers share only Sync data. A writer has exclusive admission and
// observes the last reader's release before accessing the Send value.
unsafe impl<T: ?Sized + Send + Sync> Sync for RwSemaphore<T> {}

/// Task-bound shared access to a semaphore.
#[must_use = "dropping this guard releases a reader"]
pub struct RwSemaphoreReadGuard<'a, T: ?Sized> {
    sem: &'a RwSemaphore<T>,
    _not_send: PhantomData<*mut ()>,
}

/// Exclusive access, holding the PI gate until drop.
#[must_use = "dropping this guard releases the writer"]
pub struct RwSemaphoreWriteGuard<'a, T: ?Sized> {
    sem: &'a RwSemaphore<T>,
    _admission: Admission<'a>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> RwSemaphore<T> {
    /// Creates an unlocked semaphore with a class at the initialization site.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            raw: RwSemaphoreBackend::new(MutexBackend::new()),
            data: UnsafeCell::new(value),
        }
    }

    #[track_caller]
    pub(super) const fn new_rt(value: T) -> Self {
        Self {
            raw: RwSemaphoreBackend::new(MutexBackend::new_rt_lock()),
            data: UnsafeCell::new(value),
        }
    }

    /// Consumes the semaphore and returns its data.
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: ?Sized> RwSemaphore<T> {
    /// Returns exclusive access without taking a lock.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Waits for admission and registers a shared reader.
    #[track_caller]
    pub fn read(&self) -> RwSemaphoreReadGuard<'_, T> {
        #[cfg(feature = "lockdep")]
        let request = self.raw.prepare(HeldLockKind::RwsemRead, false);
        let gate = self.raw.admit();
        self.raw.add_reader();
        drop(gate);
        #[cfg(feature = "lockdep")]
        request.finish(true);
        RwSemaphoreReadGuard {
            sem: self,
            _not_send: PhantomData,
        }
    }

    /// Attempts shared access without waiting.
    #[track_caller]
    pub fn try_read(&self) -> Option<RwSemaphoreReadGuard<'_, T>> {
        let gate = self.raw.try_admit()?;
        self.raw.add_reader();
        drop(gate);
        #[cfg(feature = "lockdep")]
        self.raw.prepare(HeldLockKind::RwsemRead, true).finish(true);
        Some(RwSemaphoreReadGuard {
            sem: self,
            _not_send: PhantomData,
        })
    }

    /// Blocks new readers and waits for existing readers to drain.
    #[track_caller]
    pub fn write(&self) -> RwSemaphoreWriteGuard<'_, T> {
        #[cfg(feature = "lockdep")]
        let request = self.raw.prepare(HeldLockKind::RwsemWrite, false);
        let gate = self.raw.admit();
        self.raw.drain_readers();
        #[cfg(feature = "lockdep")]
        request.finish(true);
        RwSemaphoreWriteGuard {
            sem: self,
            _admission: gate,
            _not_send: PhantomData,
        }
    }

    /// Attempts exclusive access without waiting for readers or writers.
    #[track_caller]
    pub fn try_write(&self) -> Option<RwSemaphoreWriteGuard<'_, T>> {
        let gate = self.raw.try_admit()?;
        if self.raw.readers.load(Ordering::Acquire) != 0 {
            return None;
        }
        #[cfg(feature = "lockdep")]
        self.raw
            .prepare(HeldLockKind::RwsemWrite, true)
            .finish(true);
        Some(RwSemaphoreWriteGuard {
            sem: self,
            _admission: gate,
            _not_send: PhantomData,
        })
    }
}

impl<T: Default> Default for RwSemaphore<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for RwSemaphore<T> {
    #[track_caller]
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwSemaphore<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_read() {
            Some(guard) => f.debug_tuple("RwSemaphore").field(&&*guard).finish(),
            None => f.write_str("RwSemaphore(<locked>)"),
        }
    }
}

impl<T: ?Sized> Deref for RwSemaphoreReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this counted reader prevents writer access until drop.
        unsafe { &*self.sem.data.get() }
    }
}

impl<T: ?Sized> Drop for RwSemaphoreReadGuard<'_, T> {
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        self.sem.raw.release_lockdep();
        self.sem.raw.release_reader();
    }
}

impl<T: ?Sized> Deref for RwSemaphoreWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: exclusive admission and zero readers through guard drop.
        unsafe { &*self.sem.data.get() }
    }
}

impl<T: ?Sized> DerefMut for RwSemaphoreWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the unique writer is exclusively borrowed here.
        unsafe { &mut *self.sem.data.get() }
    }
}

impl<T: ?Sized> Drop for RwSemaphoreWriteGuard<'_, T> {
    fn drop(&mut self) {
        #[cfg(feature = "lockdep")]
        self.sem.raw.release_lockdep();
        // Admission drops next, releasing the PI gate.
    }
}
