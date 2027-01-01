//! One in-flight operation per layout or writeback domain. Ownership is
//! independent of the polling task. Synchronous callers use the runtime's
//! blocking policy and futures register cancellable listeners.

use core::sync::atomic::{AtomicBool, Ordering};

use event_listener::Event;

use super::VfsResult;
use crate::os::{
    sync::{Mutex, MutexGuard},
    waiters::TaskWaiters,
};

pub(super) struct Admission {
    serial: Mutex<()>,
    active: AtomicBool,
    tasks: TaskWaiters,
    changed: Event,
}

pub(super) struct Reservation<'a>(&'a Admission);

pub(super) struct SyncOwner<'a> {
    serial: Option<MutexGuard<'a, ()>>,
    admission: &'a Admission,
}

impl Admission {
    pub(super) fn new() -> Self {
        Self {
            serial: Mutex::new_initialized(()),
            active: AtomicBool::new(false),
            tasks: TaskWaiters::new_initialized(),
            changed: Event::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn on_wait(&self, hook: impl FnOnce() + Send + 'static) {
        self.tasks.set_waiting_hook(hook);
    }

    pub(super) fn lock(&self) -> VfsResult<SyncOwner<'_>> {
        loop {
            if let Some(owner) = self.enter(self.serial.lock()) {
                return Ok(owner);
            }
            self.tasks
                .wait_while(|| self.active.load(Ordering::Acquire))
                .map_err(crate::block_error_to_vfs_error)?;
        }
    }

    pub(super) fn try_lock(&self) -> Option<SyncOwner<'_>> {
        self.enter(self.serial.try_lock()?)
    }

    fn enter<'a>(&'a self, serial: MutexGuard<'a, ()>) -> Option<SyncOwner<'a>> {
        self.claim().then(|| SyncOwner {
            serial: Some(serial),
            admission: self,
        })
    }

    fn claim(&self) -> bool {
        self.active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    pub(super) fn try_reserve(&self) -> Option<Reservation<'_>> {
        self.claim().then(|| Reservation(self))
    }

    pub(super) async fn reserve(&self) -> Reservation<'_> {
        loop {
            if let Some(owner) = self.try_reserve() {
                return owner;
            }
            let listener = self.changed.listen();
            if let Some(owner) = self.try_reserve() {
                return owner;
            }
            listener.await;
        }
    }
}

impl Drop for SyncOwner<'_> {
    fn drop(&mut self) {
        self.admission.active.store(false, Ordering::Release);
        drop(self.serial.take());
        self.admission.tasks.notify_all();
        self.admission.changed.notify(usize::MAX);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
        self.0.tasks.notify_all();
        self.0.changed.notify(usize::MAX);
    }
}

/// Legacy operations may hold this mutex over synchronous backing I/O.
/// Asynchronous publication waits for it without parking the polling task.
pub(super) struct IoGate {
    mutex: Mutex<()>,
    changed: Event,
}

pub(super) struct IoGuard<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    gate: &'a IoGate,
}

impl IoGate {
    pub(super) fn new() -> Self {
        Self {
            mutex: Mutex::new_initialized(()),
            changed: Event::new(),
        }
    }

    pub(super) fn lock(&self) -> IoGuard<'_> {
        IoGuard {
            guard: Some(self.mutex.lock()),
            gate: self,
        }
    }

    pub(super) fn try_lock(&self) -> Option<IoGuard<'_>> {
        Some(IoGuard {
            guard: Some(self.mutex.try_lock()?),
            gate: self,
        })
    }

    pub(super) async fn lock_async(&self) -> IoGuard<'_> {
        loop {
            if let Some(owner) = self.try_lock() {
                return owner;
            }
            let listener = self.changed.listen();
            if let Some(owner) = self.try_lock() {
                return owner;
            }
            listener.await;
        }
    }
}

impl Drop for IoGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.gate.changed.notify(usize::MAX);
    }
}
