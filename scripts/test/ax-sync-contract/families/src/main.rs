use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ax_sync::{
    lock_api::{RawMutex, RawRwLock, bind_mutex, bind_rwlock, bind_spin_lock},
    mutex::Mutex,
    rwlock::RawSpinRwLock,
    spin::RawSpinLock,
};

static ACQUIRED: AtomicUsize = AtomicUsize::new(0);
static RELEASED: AtomicUsize = AtomicUsize::new(0);
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);
static LAST_RELEASED: AtomicUsize = AtomicUsize::new(0);
static MUTEX_TOKEN_DROPS: AtomicUsize = AtomicUsize::new(0);

struct RawMutexImpl(AtomicBool);

struct MutexAcquisition {
    token: usize,
}

impl Drop for MutexAcquisition {
    fn drop(&mut self) {
        MUTEX_TOKEN_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: The atomic flag provides exclusive ownership and unlock consumes the
// exact token returned by the matching successful acquisition.
unsafe impl RawMutex for RawMutexImpl {
    const INIT: Self = Self(AtomicBool::new(false));

    type Guard = MutexAcquisition;

    fn lock(&self) -> Self::Guard {
        while self.0.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        ACQUIRED.fetch_add(1, Ordering::Relaxed);
        MutexAcquisition {
            token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| {
                ACQUIRED.fetch_add(1, Ordering::Relaxed);
                MutexAcquisition {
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

static SPIN_ACQUIRED: AtomicUsize = AtomicUsize::new(0);
static SPIN_RELEASED: AtomicUsize = AtomicUsize::new(0);
static SPIN_TOKEN: AtomicUsize = AtomicUsize::new(1);
static SPIN_LAST_RELEASED: AtomicUsize = AtomicUsize::new(0);
static SPIN_TOKEN_DROPS: AtomicUsize = AtomicUsize::new(0);

struct RawSpinImpl(AtomicBool);

struct SpinAcquisition {
    token: usize,
}

impl Drop for SpinAcquisition {
    fn drop(&mut self) {
        SPIN_TOKEN_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: The atomic flag provides exclusive ownership and unlock consumes the
// exact token returned by the matching successful acquisition.
unsafe impl RawMutex for RawSpinImpl {
    const INIT: Self = Self(AtomicBool::new(false));

    type Guard = SpinAcquisition;

    fn lock(&self) -> Self::Guard {
        while self.0.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        SPIN_ACQUIRED.fetch_add(1, Ordering::Relaxed);
        SpinAcquisition {
            token: SPIN_TOKEN.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| {
                SPIN_ACQUIRED.fetch_add(1, Ordering::Relaxed);
                SpinAcquisition {
                    token: SPIN_TOKEN.fetch_add(1, Ordering::Relaxed),
                }
            })
    }

    unsafe fn unlock(&self, guard: Self::Guard) {
        SPIN_LAST_RELEASED.store(guard.token, Ordering::Relaxed);
        SPIN_RELEASED.fetch_add(1, Ordering::Relaxed);
        self.0.store(false, Ordering::Release);
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

static READERS: AtomicUsize = AtomicUsize::new(0);
static WRITER: AtomicBool = AtomicBool::new(false);
static READ_ACQUIRED: AtomicUsize = AtomicUsize::new(0);
static READ_RELEASED: AtomicUsize = AtomicUsize::new(0);
static WRITE_ACQUIRED: AtomicUsize = AtomicUsize::new(0);
static WRITE_RELEASED: AtomicUsize = AtomicUsize::new(0);
static RW_TOKEN: AtomicUsize = AtomicUsize::new(1);
static LAST_READ_TOKEN: AtomicUsize = AtomicUsize::new(0);
static LAST_WRITE_TOKEN: AtomicUsize = AtomicUsize::new(0);
static READ_TOKEN_DROPS: AtomicUsize = AtomicUsize::new(0);
static WRITE_TOKEN_DROPS: AtomicUsize = AtomicUsize::new(0);

struct RawRwLockImpl;

struct ReadAcquisition {
    token: usize,
}

struct WriteAcquisition {
    token: usize,
}

impl Drop for ReadAcquisition {
    fn drop(&mut self) {
        READ_TOKEN_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for WriteAcquisition {
    fn drop(&mut self) {
        WRITE_TOKEN_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: Readers are admitted only without an active writer. Writers acquire
// the writer flag and then exclude active readers. Each returned token is
// consumed by its corresponding unlock method.
unsafe impl RawRwLock for RawRwLockImpl {
    const INIT: Self = Self;

    type SharedGuard = ReadAcquisition;
    type ExclusiveGuard = WriteAcquisition;

    fn lock_shared(&self) -> Self::SharedGuard {
        loop {
            while WRITER.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            READERS.fetch_add(1, Ordering::Acquire);
            if !WRITER.load(Ordering::Acquire) {
                break;
            }
            READERS.fetch_sub(1, Ordering::Release);
        }
        READ_ACQUIRED.fetch_add(1, Ordering::Relaxed);
        ReadAcquisition {
            token: RW_TOKEN.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn try_lock_shared(&self) -> Option<Self::SharedGuard> {
        if WRITER.load(Ordering::Acquire) {
            return None;
        }
        READERS.fetch_add(1, Ordering::Acquire);
        if WRITER.load(Ordering::Acquire) {
            READERS.fetch_sub(1, Ordering::Release);
            return None;
        }
        READ_ACQUIRED.fetch_add(1, Ordering::Relaxed);
        Some(ReadAcquisition {
            token: RW_TOKEN.fetch_add(1, Ordering::Relaxed),
        })
    }

    unsafe fn unlock_shared(&self, guard: Self::SharedGuard) {
        LAST_READ_TOKEN.store(guard.token, Ordering::Relaxed);
        READ_RELEASED.fetch_add(1, Ordering::Relaxed);
        READERS.fetch_sub(1, Ordering::Release);
    }

    fn lock_exclusive(&self) -> Self::ExclusiveGuard {
        while WRITER
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        while READERS.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }
        WRITE_ACQUIRED.fetch_add(1, Ordering::Relaxed);
        WriteAcquisition {
            token: RW_TOKEN.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn try_lock_exclusive(&self) -> Option<Self::ExclusiveGuard> {
        WRITER
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .and_then(|_| {
                if READERS.load(Ordering::Acquire) == 0 {
                    WRITE_ACQUIRED.fetch_add(1, Ordering::Relaxed);
                    Some(WriteAcquisition {
                        token: RW_TOKEN.fetch_add(1, Ordering::Relaxed),
                    })
                } else {
                    WRITER.store(false, Ordering::Release);
                    None
                }
            })
    }

    unsafe fn unlock_exclusive(&self, guard: Self::ExclusiveGuard) {
        LAST_WRITE_TOKEN.store(guard.token, Ordering::Relaxed);
        WRITE_RELEASED.fetch_add(1, Ordering::Relaxed);
        WRITER.store(false, Ordering::Release);
    }

    fn is_locked(&self) -> bool {
        WRITER.load(Ordering::Relaxed) || READERS.load(Ordering::Relaxed) != 0
    }

    fn is_locked_exclusive(&self) -> bool {
        WRITER.load(Ordering::Relaxed)
    }
}

bind_mutex!(unsafe RawMutexImpl);
bind_spin_lock!(unsafe RawSpinImpl);
bind_rwlock!(unsafe RawRwLockImpl);

fn main() {
    let mutex = Mutex::new_initialized(3usize);
    {
        let _held = mutex.lock();
        assert!(mutex.try_lock().is_none());
    }
    assert_eq!(ACQUIRED.load(Ordering::Relaxed), 1);
    assert_eq!(RELEASED.load(Ordering::Relaxed), 1);
    assert_eq!(LAST_RELEASED.load(Ordering::Relaxed), 1);
    drop(mutex.lock());
    assert_eq!(ACQUIRED.load(Ordering::Relaxed), 2);
    assert_eq!(RELEASED.load(Ordering::Relaxed), 2);
    assert_eq!(LAST_RELEASED.load(Ordering::Relaxed), 2);
    assert_eq!(MUTEX_TOKEN_DROPS.load(Ordering::Relaxed), 2);

    let spin = RawSpinLock::new_initialized(5usize);
    {
        let _held = spin.lock();
        assert!(spin.try_lock().is_none());
    }
    assert_eq!(SPIN_ACQUIRED.load(Ordering::Relaxed), 1);
    assert_eq!(SPIN_RELEASED.load(Ordering::Relaxed), 1);
    assert_eq!(SPIN_LAST_RELEASED.load(Ordering::Relaxed), 1);
    drop(spin.lock());
    assert_eq!(SPIN_ACQUIRED.load(Ordering::Relaxed), 2);
    assert_eq!(SPIN_RELEASED.load(Ordering::Relaxed), 2);
    assert_eq!(SPIN_LAST_RELEASED.load(Ordering::Relaxed), 2);
    assert_eq!(SPIN_TOKEN_DROPS.load(Ordering::Relaxed), 2);

    let rwlock = RawSpinRwLock::new_initialized(11usize);
    {
        let _reader = rwlock.read();
        assert!(rwlock.try_write().is_none());
    }
    assert_eq!(READ_ACQUIRED.load(Ordering::Relaxed), 1);
    assert_eq!(READ_RELEASED.load(Ordering::Relaxed), 1);
    assert_eq!(LAST_READ_TOKEN.load(Ordering::Relaxed), 1);
    assert_eq!(READ_TOKEN_DROPS.load(Ordering::Relaxed), 1);
    {
        let _writer = rwlock.write();
        assert!(rwlock.try_read().is_none());
    }
    assert_eq!(WRITE_ACQUIRED.load(Ordering::Relaxed), 1);
    assert_eq!(WRITE_RELEASED.load(Ordering::Relaxed), 1);
    assert_eq!(LAST_WRITE_TOKEN.load(Ordering::Relaxed), 2);
    assert_eq!(WRITE_TOKEN_DROPS.load(Ordering::Relaxed), 1);
}
