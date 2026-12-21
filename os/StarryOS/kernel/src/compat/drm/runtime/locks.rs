// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
//! Spin locks retain preemption and interrupt state across each critical section.

use core::{
    ffi::c_ulong,
    mem::forget,
};

#[cfg(any(not(test), axtest))]
use super::irq;
use crate::compat::drm::runtime::types::Spinlock;
#[cfg(all(test, not(axtest)))]
mod irq {
    pub(super) use crate::compat::drm::test_support::{
        host_irq_disable as irq_disable, host_irq_enable as irq_enable,
        host_irq_restore as irq_restore, host_irq_save_disable as irq_save_disable,
        host_preempt_disable as preempt_disable, host_preempt_enable as preempt_enable,
    };
}

/// Native scheduler guards used by DRM's C-shaped compatibility operations.
///
/// These are aliases rather than another DRM critical-section implementation;
/// IRQ and preemption lifetime is owned by `ax_task::sync`.
pub type NoPreempt = ax_task::sync::PreemptGuard;
pub type NoPreemptIrqSave = ax_task::sync::PreemptIrqSaveGuard;

#[inline]
fn irq_save_flags() -> c_ulong {
    irq::irq_save_disable()
}

#[inline]
fn irq_restore_flags(flags: c_ulong) {
    // SAFETY: `flags` was returned by a matching prior `irq_save_disable()` call on the
    // current CPU.
    unsafe { irq::irq_restore(flags) };
}

/// Acquire the scheduler-owned raw spin lock while retaining the guard state
/// through the C-shaped unlock entry point.
unsafe fn raw_lock(lock: *mut Spinlock) {
    // SAFETY: the pointer is required to reference live initialized storage.
    let guard = unsafe { (*lock).raw().lock() };
    // The Linux-shaped API returns no Rust guard. `force_unlock` below is the
    // matching release and is the only raw escape at this compatibility edge.
    forget(guard);
}

/// Release a scheduler-owned raw spin lock acquired by `raw_lock`.
unsafe fn raw_unlock(lock: *mut Spinlock) {
    // SAFETY: the caller owns the matching lock acquisition.
    unsafe { (*lock).raw().force_unlock() };
}

#[inline]
fn lock_ptr(lock: &mut Spinlock) -> *mut Spinlock {
    lock as *mut Spinlock
}

/// Initialize the lock word before sharing it with other CPUs.
///
/// This corresponds to Linux `spin_lock_init()`: the four-byte raw lock word
/// is reset to its unlocked state. The caller must ensure no CPU currently
/// holds or is attempting to acquire this lock.
#[inline]
pub fn spin_lock_init(lock: &mut Spinlock) {
    // SAFETY: the mutable reference proves exclusive initialization.
    *lock = Spinlock::new();
}

/// Acquire a spin lock with local IRQs disabled, preserving their prior state.
#[inline]
pub fn spin_lock_irqsave(lock: &mut Spinlock, flags: &mut c_ulong) {
    // Linux v7.2's x86 generic raw-spin path orders these as irq-save then
    // preempt-disable, followed by the atomic lock acquisition.
    let saved = irq_save_flags();
    // SAFETY: the reference is live and initialized.
    unsafe { raw_lock(lock_ptr(lock)) };
    *flags = saved;
}

/// Release a spin lock and restore the exact incoming local IRQ state.
#[inline]
pub fn spin_unlock_irqrestore(lock: &mut Spinlock, flags: c_ulong) {
    // Linux v7.2 restores IRQ state after unlocking and before preempt-enable.
    // SAFETY: the reference is live and correctly aligned; caller must own the
    // lock and pass the flags returned by the matching irqsave call.
    unsafe { raw_unlock(lock_ptr(lock)) };
    irq_restore_flags(flags);
}

/// Acquire a spin lock after unconditionally disabling local IRQs.
#[inline]
pub fn spin_lock_irq(lock: &mut Spinlock) {
    local_irq_disable();
    // SAFETY: the reference is live and initialized.
    unsafe { raw_lock(lock_ptr(lock)) };
}

/// Release a spin lock and unconditionally enable local IRQs.
///
/// Like Linux `spin_unlock_irq`, this does not restore a saved IRQ state; the
/// matching caller contract requires IRQs to be enabled at the end.
#[inline]
pub fn spin_unlock_irq(lock: &mut Spinlock) {
    // SAFETY: the reference is live and correctly aligned; caller must own the
    // lock, matching Linux spin_unlock_irq's contract.
    unsafe { raw_unlock(lock_ptr(lock)) };
    local_irq_enable();
}

/// Disable local interrupts without changing their saved state.
#[inline]
pub fn local_irq_disable() {
    irq::irq_disable();
}

/// Enable local interrupts unconditionally, as Linux local_irq_enable does.
#[inline]
pub fn local_irq_enable() {
    irq::irq_enable();
}

/// Acquire a spin lock through a Linux-style raw pointer.
///
/// # Safety
/// `lock` must be a non-null, aligned pointer to a live lock initialized by
/// `spin_lock_init`; it must remain valid for the duration of the call.
#[inline]
pub unsafe fn spin_lock_raw(lock: *mut Spinlock) {
    // SAFETY: required by this function's contract.
    unsafe { raw_lock(lock) };
}

/// Release a spin lock through a Linux-style raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s pointer requirements and be held by the
/// current execution context.
#[inline]
pub unsafe fn spin_unlock_raw(lock: *mut Spinlock) {
    // SAFETY: required by this function's contract.
    unsafe { raw_unlock(lock) };
}

/// Acquire a spin lock with IRQ-save semantics through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s pointer requirements.
#[inline]
pub unsafe fn spin_lock_irqsave_raw(lock: *mut Spinlock, flags: &mut c_ulong) {
    let saved = irq_save_flags();
    // SAFETY: required by this function's contract.
    unsafe { raw_lock(lock) };
    *flags = saved;
}

/// Release a spin lock with IRQ restoration through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s requirements, be held by the current
/// context, and `flags` must come from its matching irqsave operation.
#[inline]
pub unsafe fn spin_unlock_irqrestore_raw(lock: *mut Spinlock, flags: c_ulong) {
    // SAFETY: required by this function's contract.
    unsafe { raw_unlock(lock) };
    irq_restore_flags(flags);
}

/// Acquire a spin lock with IRQ-disable semantics through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s pointer requirements.
#[inline]
pub unsafe fn spin_lock_irq_raw(lock: *mut Spinlock) {
    local_irq_disable();
    // SAFETY: required by this function's contract.
    unsafe { raw_lock(lock) };
}

/// Release a spin lock and unconditionally enable IRQs through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s requirements and be held by the current
/// context. Callers must require IRQs to be enabled after unlock.
#[inline]
pub unsafe fn spin_unlock_irq_raw(lock: *mut Spinlock) {
    // SAFETY: required by this function's contract.
    unsafe { raw_unlock(lock) };
    local_irq_enable();
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::vec::Vec;
    use core::{
        cell::UnsafeCell,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::sync::Arc;

    use super::*;

    struct SharedSpinlock(UnsafeCell<Spinlock>);

    // SAFETY: all accesses after initialization go through the scheduler raw
    // spin-lock operations; the storage itself is never read non-atomically.
    unsafe impl Sync for SharedSpinlock {}

    impl SharedSpinlock {
        fn new() -> Self {
            Self(UnsafeCell::new(Spinlock::new()))
        }

        fn ptr(&self) -> *mut Spinlock {
            self.0.get()
        }
    }

    #[test]
    fn spin_lock_is_mutually_exclusive_across_threads() {
        const THREADS: usize = 6;
        const ITERATIONS: usize = 4_000;

        let lock = Arc::new(SharedSpinlock::new());
        let inside = Arc::new(AtomicBool::new(false));
        let overlap = Arc::new(AtomicUsize::new(0));
        let counter = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::new();

        for _ in 0..THREADS {
            let lock = Arc::clone(&lock);
            let inside = Arc::clone(&inside);
            let overlap = Arc::clone(&overlap);
            let counter = Arc::clone(&counter);
            workers.push(std::thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    // SAFETY: SharedSpinlock initializes once and only exposes
                    // this valid pointer to the actual lock operations.
                    unsafe { spin_lock_raw(lock.ptr()) };
                    if inside.swap(true, Ordering::SeqCst) {
                        overlap.fetch_add(1, Ordering::Relaxed);
                    }
                    counter.fetch_add(1, Ordering::Relaxed);
                    inside.store(false, Ordering::SeqCst);
                    // SAFETY: this thread holds the lock acquired above.
                    unsafe { spin_unlock_raw(lock.ptr()) };
                }
            }));
        }

        for worker in workers {
            worker.join().expect("spinlock worker panicked");
        }
        assert_eq!(overlap.load(Ordering::Relaxed), 0);
        assert_eq!(counter.load(Ordering::Relaxed), THREADS * ITERATIONS);
    }
}
