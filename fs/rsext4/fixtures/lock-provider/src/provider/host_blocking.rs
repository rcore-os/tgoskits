use std::sync::{
    Condvar, Mutex, OnceLock, TryLockError,
    atomic::{AtomicBool, Ordering},
};

struct WaitGate {
    mutex: Mutex<()>,
    changed: Condvar,
}

fn wait_gate() -> &'static WaitGate {
    static WAIT_GATE: OnceLock<WaitGate> = OnceLock::new();
    WAIT_GATE.get_or_init(|| WaitGate {
        mutex: Mutex::new(()),
        changed: Condvar::new(),
    })
}

/// The per-lock raw object is one AtomicBool; the shared wait mechanism lives
/// outside ax-sync's fixed inline storage.
pub(super) struct HostBlockingRawMutex(AtomicBool);

const _: () = rsext4::sync::mutex::MutexStorage::check_layout::<HostBlockingRawMutex>();

// SAFETY: The global gate serializes all condition checks and wakeups. Wait
// releases that gate atomically through Condvar, and unlock publishes false
// with Release before waking all waiters, so no waiter can miss the transition.
unsafe impl rsext4::sync::RawMutex for HostBlockingRawMutex {
    const INIT: Self = Self(AtomicBool::new(false));

    type Guard = ();

    fn lock(&self) -> Self::Guard {
        let gate = wait_gate();
        let mut guard = gate
            .mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Acquire observes the release-store from unlock before the waiter
        // proceeds, in addition to the wait gate's mutex synchronization.
        while self.0.load(Ordering::Acquire) {
            guard = gate
                .changed
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .expect("host mutex changed while holding its wait gate");
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        let gate = wait_gate();
        let _guard = match gate.mutex.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| ())
    }

    unsafe fn unlock(&self, _guard: Self::Guard) {
        let gate = wait_gate();
        let _gate = gate
            .mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.0.store(false, Ordering::Release);
        gate.changed.notify_all();
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
