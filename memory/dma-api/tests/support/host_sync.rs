//! Host spin-lock provider for the `dma-api` test binaries.
//!
//! `dma-api` reaches `ax_sync::RawSpinLock` only through its `pool` feature, and
//! `ax_sync` resolves the lock operations of that wrapper from the final link.
//! A host test binary has no kernel runtime, so this fixture supplies the single
//! `SpinOps` implementation its test binaries link: an atomic spin loop that
//! leaves the execution context untouched. It therefore proves the host-visible
//! pool mutual-exclusion contract only and models no IRQ masking, no preemption
//! and no lockdep state; those stay a kernel-target concern.
//!
//! The `test` and `std` test binaries each include this module exactly once, and
//! neither the library build nor a kernel target links it.

use core::{
    panic::Location,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::interface::{AcquireResult, ContextState, LockMetadata};

struct HostSpinOps;

#[ax_crate_interface::impl_interface]
impl ax_sync::interface::SpinOps for HostSpinOps {
    fn acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> ContextState {
        while locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        ContextState::new(0, 0)
    }

    fn try_acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _lock_addr: usize,
        _context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> AcquireResult {
        AcquireResult::new(
            locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok(),
            ContextState::new(0, 0),
        )
    }

    fn release(locked: &AtomicBool, _lock_addr: usize, _context: u8, _state: ContextState) {
        locked.store(false, Ordering::Release);
    }

    fn force_release(locked: &AtomicBool, _lock_addr: usize, _context: u8) {
        locked.store(false, Ordering::Release);
    }

    fn is_locked(locked: &AtomicBool) -> bool {
        locked.load(Ordering::Acquire)
    }
}
