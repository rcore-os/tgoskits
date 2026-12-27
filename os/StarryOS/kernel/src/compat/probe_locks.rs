//! Third-party probe locks. Both libraries may be entered by a trap handler,
//! so their critical sections must exclude local IRQ and preemption re-entry.
//! Each INIT site supplies a distinct lock class to the native backend.

use ax_task::sync::RawSpinLockIrqSaveBackend;
use lock_api::{GuardNoSend, RawMutex};

/// Lock for the kprobe crate's probe tables and callback snapshots.
/// The manager drops its table guard before dispatching a probe.
pub struct KprobeLock(RawSpinLockIrqSaveBackend);

// SAFETY: Native acquisition serializes access and saves IRQ state. The
// non-Send guard requires the matching release on the owning CPU.
unsafe impl RawMutex for KprobeLock {
    const INIT: Self = Self(RawSpinLockIrqSaveBackend::new());

    type GuardMarker = GuardNoSend;

    #[track_caller]
    fn lock(&self) {
        self.0.lock();
    }

    #[track_caller]
    fn try_lock(&self) -> bool {
        self.0.try_lock()
    }

    unsafe fn unlock(&self) {
        // SAFETY: The caller owns this probe lock and its saved IRQ state.
        unsafe { self.0.unlock() };
    }

    fn is_locked(&self) -> bool {
        self.0.is_locked()
    }
}

/// Lock for kbpf-basic maps accessed by both syscalls and probe programs.
pub struct BpfMapLock(RawSpinLockIrqSaveBackend);

// SAFETY: The native lock excludes concurrent map access. Only a successful
// acquisition saves state, and the guard cannot move to another task.
unsafe impl RawMutex for BpfMapLock {
    const INIT: Self = Self(RawSpinLockIrqSaveBackend::new());

    type GuardMarker = GuardNoSend;

    #[track_caller]
    fn lock(&self) {
        self.0.lock();
    }

    #[track_caller]
    fn try_lock(&self) -> bool {
        self.0.try_lock()
    }

    unsafe fn unlock(&self) {
        // SAFETY: The caller owns this map lock and its saved IRQ state.
        unsafe { self.0.unlock() };
    }

    fn is_locked(&self) -> bool {
        self.0.is_locked()
    }
}

#[cfg(all(test, axtest))]
mod axtests {
    use ax_hal::cpu::interrupt::irqs_enabled;
    use ax_task::thread::current::validate_blocking_context;
    use lock_api::Mutex;

    use super::{BpfMapLock, KprobeLock};

    #[axtest::axtest]
    fn foreign_probe_and_map_guards_preserve_the_entry_context() {
        let probe = Mutex::<KprobeLock, _>::new(());
        let map = Mutex::<BpfMapLock, _>::new(());
        assert!(irqs_enabled());
        assert_eq!(validate_blocking_context(), Ok(()));

        // Repeat the acquisition order: collapsed INIT keys would record a
        // self-dependency on the first pass and reject the second pass.
        for _ in 0..2 {
            let outer = probe.lock();
            assert!(!irqs_enabled());
            assert!(probe.try_lock().is_none());
            {
                let _inner = map.lock();
                assert!(map.try_lock().is_none());
                assert!(!irqs_enabled());
            }
            assert!(!irqs_enabled());
            drop(outer);
            assert!(irqs_enabled());
            assert_eq!(validate_blocking_context(), Ok(()));
        }
    }
}
