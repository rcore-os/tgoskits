use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::lock_api::{RawMutex, bind_mutex};

struct CompactBackend(AtomicBool);

// SAFETY: The atomic flag provides exclusive ownership. The deliberately
// oversized token is a compile-time layout negative, never linked or used.
unsafe impl RawMutex for CompactBackend {
    const INIT: Self = Self(AtomicBool::new(false));

    type Guard = [usize; 3];

    fn lock(&self) -> Self::Guard {
        while self.0.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        [0; 3]
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| [0; 3])
    }

    unsafe fn unlock(&self, _guard: Self::Guard) {
        self.0.store(false, Ordering::Release);
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

bind_mutex!(unsafe CompactBackend);

fn main() {}
