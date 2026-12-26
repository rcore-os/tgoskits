use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

use rsext4::sync::{RawMutex, bind_mutex, mutex::Mutex};

static ACQUIRED: AtomicUsize = AtomicUsize::new(0);
static RELEASED: AtomicUsize = AtomicUsize::new(0);
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);
static LAST_RELEASED: AtomicUsize = AtomicUsize::new(0);
static TOKEN_DROPS: AtomicUsize = AtomicUsize::new(0);
static BACKEND_DROPS: AtomicUsize = AtomicUsize::new(0);

struct KernelMutex(AtomicBool);

struct Acquisition {
    token: usize,
}

impl Drop for Acquisition {
    fn drop(&mut self) {
        TOKEN_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for KernelMutex {
    fn drop(&mut self) {
        BACKEND_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: The atomic state serializes ownership, and each guard token is
// consumed once by unlock. The implementation is a non-sleeping demonstration
// backend and is used only by this single-threaded contract executable.
unsafe impl RawMutex for KernelMutex {
    const INIT: Self = Self(AtomicBool::new(false));

    type Guard = Acquisition;

    fn lock(&self) -> Self::Guard {
        while self.0.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        ACQUIRED.fetch_add(1, Ordering::Relaxed);
        Acquisition {
            token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| {
                ACQUIRED.fetch_add(1, Ordering::Relaxed);
                Acquisition {
                    token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
                }
            })
    }

    unsafe fn unlock(&self, guard: Self::Guard) {
        LAST_RELEASED.store(guard.token, Ordering::Relaxed);
        RELEASED.fetch_add(1, Ordering::Relaxed);
        self.0.store(false, Ordering::Release);
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

bind_mutex!(unsafe KernelMutex);

fn main() {
    let lock = Mutex::new_initialized(41usize);
    {
        let mut guard = lock.lock();
        assert_eq!(*guard, 41);
        *guard += 1;
        assert!(lock.try_lock().is_none());
    }
    assert_eq!(ACQUIRED.load(Ordering::Relaxed), 1);
    assert_eq!(RELEASED.load(Ordering::Relaxed), 1);
    assert_eq!(LAST_RELEASED.load(Ordering::Relaxed), 1);
    drop(lock.lock());
    assert_eq!(ACQUIRED.load(Ordering::Relaxed), 2);
    assert_eq!(RELEASED.load(Ordering::Relaxed), 2);
    assert_eq!(LAST_RELEASED.load(Ordering::Relaxed), 2);
    assert_eq!(TOKEN_DROPS.load(Ordering::Relaxed), 2);

    let drops_before = BACKEND_DROPS.load(Ordering::Relaxed);
    drop(Mutex::new_initialized(0usize));
    assert_eq!(BACKEND_DROPS.load(Ordering::Relaxed), drops_before + 1);

    let mut initialized_twice = Mutex::new(1usize);
    initialized_twice.init_backend();
    initialized_twice.init_backend();
    let moved_lock = initialized_twice;
    drop(moved_lock);
    assert_eq!(BACKEND_DROPS.load(Ordering::Relaxed), drops_before + 2);

    assert_eq!(
        ax_sync_contract_shared_user::read_through_shared_binding(),
        73
    );

    // Prepare the lock through a unique local borrow before publishing it.
    static PREWARMED: OnceLock<Mutex<usize>> = OnceLock::new();
    let lock = PREWARMED.get_or_init(|| {
        let mut lock = Mutex::new(7);
        lock.init_backend();
        lock
    });
    assert_eq!(*lock.lock(), 7);
}
