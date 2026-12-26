use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::lock_api::{RawMutex, bind_mutex};

struct OversizedBackend {
    held: AtomicBool,
    padding: [usize; 32],
}

// SAFETY: The atomic flag provides exclusive ownership; padding is inert and
// the unit token has no state to lose or duplicate.
unsafe impl RawMutex for OversizedBackend {
    const INIT: Self = Self {
        held: AtomicBool::new(false),
        padding: [0; 32],
    };

    type Guard = ();

    fn lock(&self) -> Self::Guard {
        while self.held.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        self.held
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
    }

    unsafe fn unlock(&self, _guard: Self::Guard) {
        self.held.store(false, Ordering::Release);
    }

    fn is_locked(&self) -> bool {
        let _ = self.padding[0];
        self.held.load(Ordering::Relaxed)
    }
}

bind_mutex!(unsafe OversizedBackend);

fn main() {}
