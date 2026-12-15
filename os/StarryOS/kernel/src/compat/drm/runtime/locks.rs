// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
//! Spin locks retain preemption and interrupt state across each critical section.

use core::{
    ffi::c_ulong,
    mem::{align_of, size_of},
    sync::atomic::{AtomicU32, Ordering},
};

use crate::compat::drm::runtime::types::Spinlock;

pub struct LockContextOps {
    pub preempt_disable: fn(),
    pub preempt_enable: fn(),
    pub irq_save_disable: fn() -> c_ulong,
    /// # Safety
    /// `flags` must be returned by the matching save callback on this CPU.
    pub irq_restore: unsafe fn(flags: c_ulong),
    pub irq_disable: fn(),
    pub irq_enable: fn(),
    pub irqs_disabled: fn() -> bool,
}

#[cfg(all(test, not(axtest)))]
std::thread_local! {
    pub(crate) static TEST_LOCK_CONTEXT: core::cell::Cell<Option<&'static LockContextOps>> = const { core::cell::Cell::new(None) };
}

#[cfg(any(not(test), axtest))]
fn lock_context() -> &'static LockContextOps {
    &super::irq::OPS
}

#[cfg(all(test, not(axtest)))]
fn lock_context() -> &'static LockContextOps {
    TEST_LOCK_CONTEXT
        .get()
        .unwrap_or(&crate::compat::drm::test_support::HOST_LOCK_CONTEXT_OPS)
}

/// RAII preemption guard used by timers, wait/wound locks and deferred work.
pub struct NoPreempt;

impl NoPreempt {
    pub fn new() -> Self {
        preempt_disable();
        Self
    }
}

impl Default for NoPreempt {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NoPreempt {
    fn drop(&mut self) {
        preempt_enable();
    }
}

/// RAII guard that disables preemption and saves/disables local IRQs.
pub struct NoPreemptIrqSave(c_ulong);

impl NoPreemptIrqSave {
    pub fn new() -> Self {
        let flags = irq_save_flags();
        preempt_disable();
        Self(flags)
    }
}

impl Default for NoPreemptIrqSave {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NoPreemptIrqSave {
    fn drop(&mut self) {
        irq_restore_flags(self.0);
        preempt_enable();
    }
}

// The Linux internal lock storage is one aligned 32-bit atomic word. This is
// not a user ABI; it is architecture-neutral across supported 64-bit targets.
const _: [(); size_of::<AtomicU32>()] = [(); size_of::<Spinlock>()];
const _: [(); align_of::<AtomicU32>()] = [(); align_of::<Spinlock>()];

#[inline]
fn irq_save_flags() -> c_ulong {
    (lock_context().irq_save_disable)()
}

#[inline]
fn irq_restore_flags(flags: c_ulong) {
    // SAFETY: `flags` was returned by a matching prior `irq_save_disable()` call on the
    // current CPU, and `irq_restore` is a valid function pointer registered in `lock_context`.
    unsafe { (lock_context().irq_restore)(flags) };
}

#[inline]
pub fn preempt_disable() {
    (lock_context().preempt_disable)();
}

#[inline]
pub fn preempt_enable() {
    (lock_context().preempt_enable)();
}

/// # Safety
///
/// `lock` must point to live, properly aligned and initialized `Spinlock` storage.
#[inline]
unsafe fn raw_lock(lock: *mut Spinlock) {
    // SAFETY: forwarded from raw_lock's caller. The lock's exact size and
    // alignment are asserted above; initialization writes a valid unlocked
    // word, and only this atomic view accesses it after initialization.
    let word = unsafe { AtomicU32::from_ptr(lock.cast::<u32>()) };
    loop {
        if word
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        // Test-and-test-and-set: the Acquire CAS is the synchronization point;
        // this poll only waits for the holder's Release store before retrying.
        // sync-lint: ignore suspicious_relaxed_wait_condition
        // sync-lint: ignore suspicious_relaxed_mixed_ordering
        while word.load(Ordering::Relaxed) != 0 {
            core::hint::spin_loop();
        }
    }
}

/// # Safety
///
/// `lock` must point to live, properly aligned and initialized `Spinlock` storage.
#[inline]
unsafe fn raw_try_lock(lock: *mut Spinlock) -> bool {
    // SAFETY: forwarded from raw_try_lock's caller; see raw_lock.
    unsafe { AtomicU32::from_ptr(lock.cast::<u32>()) }
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// # Safety
///
/// `lock` must point to live, properly aligned and initialized `Spinlock` storage held by the caller.
#[inline]
unsafe fn raw_unlock(lock: *mut Spinlock) {
    // SAFETY: forwarded from raw_unlock's caller; see raw_lock.
    unsafe { AtomicU32::from_ptr(lock.cast::<u32>()) }.store(0, Ordering::Release);
}

#[inline]
fn lock_ptr(lock: &mut Spinlock) -> *mut Spinlock {
    lock as *mut Spinlock
}

/// Initialize a Linux x86 raw spin lock before sharing it with other CPUs.
///
/// This corresponds to Linux `spin_lock_init()`: the four-byte raw lock word
/// is reset to its unlocked state. The caller must ensure no CPU currently
/// holds or is attempting to acquire this lock.
#[inline]
pub fn spin_lock_init(lock: &mut Spinlock) {
    // SAFETY: a mutable reference proves this storage is live and exclusively
    // borrowed during initialization; the compile-time assertions prove the
    // zeroing covers exactly the lock's ABI-sized storage.
    unsafe {
        core::ptr::write_bytes(lock_ptr(lock).cast::<u8>(), 0, size_of::<Spinlock>());
    }
}

/// Acquire a Linux-style spin lock, disabling preemption for the hold interval.
#[inline]
pub fn spin_lock(lock: &mut Spinlock) {
    preempt_disable();
    // SAFETY: the reference is live and correctly aligned; callers initialize
    // each lock before use and do not access its storage non-atomically.
    unsafe { raw_lock(lock_ptr(lock)) };
}

/// Release a Linux-style spin lock and re-enable preemption.
#[inline]
pub fn spin_unlock(lock: &mut Spinlock) {
    // SAFETY: the reference is live and correctly aligned; caller must own the
    // lock, matching Linux spin_unlock's contract.
    unsafe { raw_unlock(lock_ptr(lock)) };
    preempt_enable();
}

/// Acquire a spin lock with local IRQs disabled, preserving their prior state.
#[inline]
pub fn spin_lock_irqsave(lock: &mut Spinlock, flags: &mut c_ulong) {
    // Linux v7.2's x86 generic raw-spin path orders these as irq-save then
    // preempt-disable, followed by the atomic lock acquisition.
    let saved = irq_save_flags();
    preempt_disable();
    // SAFETY: the reference is live and correctly aligned; see spin_lock.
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
    preempt_enable();
}

/// Acquire a spin lock after unconditionally disabling local IRQs.
#[inline]
pub fn spin_lock_irq(lock: &mut Spinlock) {
    local_irq_disable();
    preempt_disable();
    // SAFETY: the reference is live and correctly aligned; see spin_lock.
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
    preempt_enable();
}

/// Try to acquire a spin lock without disabling local IRQs.
#[inline]
pub fn spin_trylock(lock: &mut Spinlock) -> bool {
    preempt_disable();
    // SAFETY: the reference is live and correctly aligned; see spin_lock.
    if unsafe { raw_try_lock(lock_ptr(lock)) } {
        true
    } else {
        preempt_enable();
        false
    }
}

/// Try to acquire a spin lock with IRQ-save semantics.
///
/// On failure, the IRQ state and preemption nesting are restored before
/// returning `false`, matching Linux `spin_trylock_irqsave`.
#[inline]
pub fn spin_trylock_irqsave(lock: &mut Spinlock, flags: &mut c_ulong) -> bool {
    let saved = irq_save_flags();
    preempt_disable();
    // SAFETY: the reference is live and correctly aligned; see spin_lock.
    if unsafe { raw_try_lock(lock_ptr(lock)) } {
        *flags = saved;
        true
    } else {
        preempt_enable();
        irq_restore_flags(saved);
        false
    }
}

/// Disable local interrupts without changing their saved state.
#[inline]
pub fn local_irq_disable() {
    (lock_context().irq_disable)();
}

/// Enable local interrupts unconditionally, as Linux local_irq_enable does.
#[inline]
pub fn local_irq_enable() {
    (lock_context().irq_enable)();
}

/// Query x86's IF bit without changing interrupt state.
#[inline]
pub fn irqs_disabled() -> bool {
    (lock_context().irqs_disabled)()
}

/// Acquire a spin lock through a Linux-style raw pointer.
///
/// # Safety
/// `lock` must be a non-null, aligned pointer to a live lock initialized by
/// `spin_lock_init`; it must remain valid for the duration of the call.
#[inline]
pub unsafe fn spin_lock_raw(lock: *mut Spinlock) {
    preempt_disable();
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
    preempt_enable();
}

/// Acquire a spin lock with IRQ-save semantics through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s pointer requirements.
#[inline]
pub unsafe fn spin_lock_irqsave_raw(lock: *mut Spinlock, flags: &mut c_ulong) {
    let saved = irq_save_flags();
    preempt_disable();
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
    preempt_enable();
}

/// Acquire a spin lock with IRQ-disable semantics through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s pointer requirements.
#[inline]
pub unsafe fn spin_lock_irq_raw(lock: *mut Spinlock) {
    local_irq_disable();
    preempt_disable();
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
    preempt_enable();
}

/// Try to acquire a spin lock with IRQ-save semantics through a raw pointer.
///
/// # Safety
/// `lock` must meet `spin_lock_raw`'s pointer requirements.
#[inline]
pub unsafe fn spin_trylock_irqsave_raw(lock: *mut Spinlock, flags: &mut c_ulong) -> bool {
    let saved = irq_save_flags();
    preempt_disable();
    // SAFETY: required by this function's contract.
    if unsafe { raw_try_lock(lock) } {
        *flags = saved;
        true
    } else {
        preempt_enable();
        irq_restore_flags(saved);
        false
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::vec::Vec;
    use core::{
        cell::UnsafeCell,
        mem::MaybeUninit,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::sync::Arc;

    use super::*;

    struct SharedSpinlock(UnsafeCell<Spinlock>);

    // SAFETY: all accesses after initialization go through this module's raw
    // atomic lock functions; the storage itself is never read non-atomically.
    unsafe impl Sync for SharedSpinlock {}

    impl SharedSpinlock {
        fn new() -> Self {
            let mut storage = MaybeUninit::<Spinlock>::zeroed();
            // SAFETY: zero is a valid initialized byte pattern for the opaque
            // four-byte lock storage; initialization is exclusive here.
            unsafe { spin_lock_init(storage.assume_init_mut()) };
            // SAFETY: spin_lock_init initialized every byte of the storage.
            Self(UnsafeCell::new(unsafe { storage.assume_init() }))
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

    #[test]
    fn irqsave_trylock_failure_restores_host_context() {
        let mut storage = MaybeUninit::<Spinlock>::zeroed();
        // SAFETY: zeroed bytes are valid storage and no concurrent users exist.
        unsafe { spin_lock_init(storage.assume_init_mut()) };
        // SAFETY: initialized above and local to this test.
        let mut lock = unsafe { storage.assume_init() };
        let mut flags: c_ulong = 0;

        assert!(spin_trylock_irqsave(&mut lock, &mut flags));
        assert!(!spin_trylock_irqsave(&mut lock, &mut flags));
        spin_unlock_irqrestore(&mut lock, flags);
    }
}
