use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::{
    lock_api::{RawMutex, bind_mutex},
    mutex::Mutex,
};

struct RawMutexImpl(AtomicBool);

struct Token;

// SAFETY: The atomic flag serializes ownership and unlock consumes the guard
// token returned by a successful acquisition.
unsafe impl RawMutex for RawMutexImpl {
    const INIT: Self = Self(AtomicBool::new(false));

    type Guard = Token;

    fn lock(&self) -> Self::Guard {
        while self.0.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        Token
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Token)
    }

    unsafe fn unlock(&self, _guard: Self::Guard) {
        self.0.store(false, Ordering::Release);
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

bind_mutex!(unsafe RawMutexImpl);

static NEVER_PREWARMED: Mutex<usize> = Mutex::new(9);

fn main() {
    drop(NEVER_PREWARMED.lock());
}
