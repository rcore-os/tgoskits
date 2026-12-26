use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::lock_api::{RawMutex, bind_mutex};

struct DuplicateProvider(AtomicBool);

struct Token;

// SAFETY: This compile-fail fixture is single-threaded and the atomic flag
// serializes all acquisitions; each successful acquisition yields a token.
unsafe impl RawMutex for DuplicateProvider {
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

bind_mutex!(unsafe DuplicateProvider);
bind_mutex!(unsafe DuplicateProvider);

fn main() {}
