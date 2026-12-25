// SPDX-License-Identifier: MIT
//! Runtime checks for the DRM records' native scoped locks.

#[cfg(all(test, axtest))]
mod axtests {
    use ax_hal::cpu::interrupt::irqs_enabled;
    use ax_task::thread::{TaskError, current::validate_blocking_context};

    use crate::compat::drm::runtime::types::RawLock;

    #[axtest::axtest]
    fn spin_unlock_restores_nested_execution_context() {
        let outer = RawLock::new();
        let inner = RawLock::new();
        let irq_enabled = irqs_enabled();
        assert!(irq_enabled);
        assert_eq!(validate_blocking_context(), Ok(()));

        // SAFETY: Both initialized locks remain stationary until all guards drop.
        unsafe {
            let outer_guard = outer.lock();
            assert_eq!(validate_blocking_context(), Err(TaskError::UnsafeContext));
            // Return early from the inner scope without consuming the outer guard.
            let inner_scope = || {
                let _inner_guard = inner.lock_irqsave();
                assert!(!irqs_enabled());
            };
            inner_scope();
            assert_eq!(irqs_enabled(), irq_enabled);
            assert_eq!(validate_blocking_context(), Err(TaskError::UnsafeContext));
            drop(outer_guard);
        }
        assert_eq!(validate_blocking_context(), Ok(()));

        let irq_guard = ax_task::sync::IrqSaveGuard::new();
        // SAFETY: The same live lock can be reacquired after each guard drops.
        for _ in 0..2 {
            let guard = unsafe { inner.lock_irqsave() };
            assert!(!irqs_enabled());
            drop(guard);
            assert!(!irqs_enabled());
        }
        drop(irq_guard);
        assert_eq!(irqs_enabled(), irq_enabled);
        assert_eq!(validate_blocking_context(), Ok(()));

        let worker = crate::task::kernel_thread_builder("drm-raw-guard-exit".into())
            .spawn(|| {
                ax_task::thread::current::sleep(core::time::Duration::from_millis(1));
            })
            .unwrap();
        worker.join().unwrap();
        assert_eq!(validate_blocking_context(), Ok(()));
    }

    #[axtest::axtest]
    fn master_lookup_contends_through_the_native_rt_lock() {
        use alloc::{boxed::Box, sync::Arc};
        use core::sync::atomic::{AtomicBool, Ordering};

        use ax_task::{
            sched::{CpuSet, RtPriority, SchedulePolicy},
            sync::{MigrationGuard, WaitQueue},
            thread::ThreadState,
        };

        use crate::compat::drm::session::{auth::drm_file_get_master, file_types::DrmFile};

        let file = Box::new(DrmFile::default());
        // The fixture retains this stationary, initialized file until join.
        let file_address = (&*file as *const DrmFile) as usize;
        let start = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(WaitQueue::new());
        // An RT guard allows preemption but forbids ordinary blocking. Wake
        // a higher-priority local contender so it preempts this owner and
        // must park instead of spinning on an owner running on another CPU.
        let owner = MigrationGuard::new().unwrap();
        let mut affinity = CpuSet::empty(ax_hal::cpu_num());
        assert!(affinity.insert(owner.cpu()));
        let contender = crate::task::kernel_thread_builder("drm-master-lookup".into())
            .affinity(affinity)
            .policy(SchedulePolicy::fifo(RtPriority::new(80).unwrap()))
            .spawn({
                let start = start.clone();
                let entered = entered.clone();
                let ready = ready.clone();
                move || {
                    ready.wait_until(|| start.load(Ordering::Acquire));
                    entered.store(true, Ordering::Release);
                    // SAFETY: The fixture owns the file through this join and
                    // its master pointer is immutable while the lookup runs.
                    assert!(unsafe { drm_file_get_master(file_address as *mut DrmFile) }.is_null());
                }
            })
            .unwrap();
        // SAFETY: Default initialized the lock; the Box remains live and fixed.
        let guard = unsafe { file.master_lookup_lock.lock() };
        assert!(irqs_enabled(), "RT locking must not mask hardware IRQs");
        assert_eq!(validate_blocking_context(), Err(TaskError::UnsafeContext));
        start.store(true, Ordering::Release);
        ready.notify_all();
        let end = ax_hal::time::monotonic_time_nanos() + 2_000_000_000;
        let blocked = loop {
            if entered.load(Ordering::Acquire) && contender.state() == ThreadState::Blocked {
                break true;
            }
            if ax_hal::time::monotonic_time_nanos() >= end {
                break false;
            }
            core::hint::spin_loop();
        };
        drop(guard);
        drop(owner);
        contender.join().unwrap();
        assert!(blocked, "RT lookup did not block");
        assert!(irqs_enabled());
        assert_eq!(validate_blocking_context(), Ok(()));
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::compat::drm::runtime::types::RawLock;

    #[test]
    fn spin_lock_is_mutually_exclusive_across_threads() {
        let lock = Arc::new(RawLock::new());
        let inside = Arc::new(AtomicBool::new(false));
        let counter = Arc::new(AtomicUsize::new(0));
        let mut workers = alloc::vec::Vec::new();
        for _ in 0..6 {
            let lock = lock.clone();
            let inside = inside.clone();
            let counter = counter.clone();
            workers.push(std::thread::spawn(move || {
                for _ in 0..4_000 {
                    // SAFETY: Arc pins this initialized lock throughout the borrow.
                    let _guard = unsafe { lock.lock() };
                    assert!(!inside.swap(true, Ordering::SeqCst));
                    counter.fetch_add(1, Ordering::Relaxed);
                    inside.store(false, Ordering::SeqCst);
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(counter.load(Ordering::Relaxed), 24_000);
    }
}
