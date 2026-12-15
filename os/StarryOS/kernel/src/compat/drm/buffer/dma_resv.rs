// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! A shared buffer owns its reservation. Mapping and publishing fences are
//! serialized, while waits and release callbacks run outside the reservation.

use alloc::vec::Vec;
use core::{cell::UnsafeCell, ptr};

use crate::compat::drm::{
    runtime::{
        config::{EINVAL, ENOMEM, ETIME, MAX_SCHEDULE_TIMEOUT},
        mutex::MutexGuard,
        types::{DmaFence, Mutex},
    },
    sync::{
        dma_fence::{
            dma_fence_context_alloc, dma_fence_get, dma_fence_put, dma_fence_wait_timeout,
            is_done_flag,
        },
        dma_fence_array::dma_fence_array_create_owned,
    },
};

struct ReservedFence {
    fence: *mut DmaFence,
    usage: u32,
}

impl Drop for ReservedFence {
    fn drop(&mut self) {
        // SAFETY: A slot takes exactly one reference before publication.
        unsafe { dma_fence_put(self.fence) };
    }
}

/// References taken together under the reservation lock.
#[derive(Default)]
struct Snapshot(Vec<*mut DmaFence>);

impl Drop for Snapshot {
    fn drop(&mut self) {
        for fence in self.0.drain(..) {
            // SAFETY: Only references still owned by this snapshot remain.
            unsafe { dma_fence_put(fence) };
        }
    }
}

/// Embedded in the owning GEM object or allocated with the DMA-BUF.
#[derive(Default)]
pub struct DmaResv {
    gate: Mutex,
    entries: UnsafeCell<Vec<ReservedFence>>,
}

impl DmaResv {
    /// Exclude fence insertion while an exporter changes its mapping.
    pub fn lock(&self) -> MutexGuard<'_> {
        self.gate.lock()
    }

    /// Publish a reference or leave the reservation unchanged on failure.
    ///
    /// # Safety
    /// The caller retains an initialized fence throughout this call.
    pub unsafe fn add(&self, fence: *mut DmaFence, usage: u32) -> Result<(), i32> {
        if fence.is_null() {
            return Err(-EINVAL);
        }
        let old = {
            let _guard = self.lock();
            // SAFETY: The gate serializes all access. Testing the completion
            // bit does not call the driver, unlike polling the fence.
            let entries = unsafe { &mut *self.entries.get() };
            let reusable = entries.iter_mut().find(|entry| {
                // SAFETY: The slot keeps its fence alive throughout the check.
                unsafe { is_done_flag(entry.fence) }
            });
            // SAFETY: The caller retains the input while we take our own reference.
            let retain = || ReservedFence {
                fence: unsafe { dma_fence_get(fence) },
                usage,
            };
            if let Some(slot) = reusable {
                Some(core::mem::replace(slot, retain()))
            } else {
                entries.try_reserve(1).map_err(|_| -ENOMEM)?;
                entries.push(retain());
                None
            }
        };
        drop(old);
        Ok(())
    }

    fn snapshot(&self, usage: u32) -> Result<Snapshot, i32> {
        let _guard = self.lock();
        // SAFETY: The gate excludes publication and replacement.
        let entries = unsafe { &*self.entries.get() };
        let mut snapshot = Snapshot::default();
        let selected = entries.iter().filter(|slot| slot.usage <= usage);
        snapshot
            .0
            .try_reserve_exact(selected.clone().count())
            .map_err(|_| -ENOMEM)?;
        for slot in selected {
            // SAFETY: The slot cannot be replaced while the gate is held.
            snapshot.0.push(unsafe { dma_fence_get(slot.fence) });
        }
        Ok(snapshot)
    }

    /// Wait for the set of dependencies visible at the start of CPU access.
    pub fn wait(&self, usage: u32) -> Result<(), i32> {
        let snapshot = self.snapshot(usage)?;
        for &fence in &snapshot.0 {
            // SAFETY: Each fence stays referenced throughout the interruptible wait.
            let left = unsafe { dma_fence_wait_timeout(fence, true, MAX_SCHEDULE_TIMEOUT as i64) };
            if left <= 0 {
                return Err(if left == 0 { -ETIME } else { left as i32 });
            }
        }
        Ok(())
    }

    /// Return one owned reference covering every selected dependency.
    /// A null pointer denotes an empty set.
    pub fn singleton(&self, usage: u32) -> Result<*mut DmaFence, i32> {
        let mut snapshot = self.snapshot(usage)?;
        match snapshot.0.len() {
            0 => Ok(ptr::null_mut()),
            1 => Ok(snapshot.0.pop().unwrap()),
            _ => {
                // SAFETY: The array consumes all references even on allocation failure.
                let array = unsafe {
                    dma_fence_array_create_owned(
                        core::mem::take(&mut snapshot.0),
                        dma_fence_context_alloc(1),
                        1,
                    )
                };
                if array.is_null() {
                    Err(-ENOMEM)
                } else {
                    Ok(array.cast())
                }
            }
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::compat::drm::{
        runtime::{
            config::ENOENT,
            locks::spin_lock_init,
            types::{DmaFenceCb, DmaFenceOps, Spinlock},
        },
        sync::dma_fence::{
            dma_fence_add_callback, dma_fence_init, dma_fence_is_signaled, dma_fence_signal,
        },
    };
    const DMA_RESV_USAGE_KERNEL: u32 = 0;
    static CALLBACKS: AtomicUsize = AtomicUsize::new(0);

    /// # Safety
    ///
    /// Callback invoked by the fence signaling infrastructure.
    unsafe extern "C" fn completed(_: *mut DmaFence, _: *mut DmaFenceCb) {
        CALLBACKS.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn fence_callbacks_and_reservation_references_have_real_lifetimes() {
        let _runtime = crate::compat::drm::runtime::worker::test_serial_runtime();
        // SAFETY: Test operates on stack-allocated fences, locks, and reservations initialized
        // and torn down within this test function.
        unsafe {
            let mut fence: DmaFence = core::mem::zeroed();
            let mut lock: Spinlock = core::mem::zeroed();
            let ops: DmaFenceOps = core::mem::zeroed();
            spin_lock_init(&mut lock);
            dma_fence_init(&mut fence, &ops, &mut lock, 1, 2);
            let mut callback: DmaFenceCb = core::mem::zeroed();
            assert_eq!(
                dma_fence_add_callback(&mut fence, &mut callback, completed),
                0
            );
            assert!(!dma_fence_is_signaled(&mut fence));
            dma_fence_signal(&mut fence);
            dma_fence_signal(&mut fence);
            assert!(dma_fence_is_signaled(&mut fence));
            assert_eq!(CALLBACKS.load(Ordering::Relaxed), 1);
            assert_eq!(
                dma_fence_add_callback(&mut fence, &mut callback, completed),
                -ENOENT
            );
            // Also exercises the empty callback list and timestamp union switch.
            let mut empty: DmaFence = core::mem::zeroed();
            dma_fence_init(&mut empty, &ops, &mut lock, 1, 3);
            dma_fence_signal(&mut empty);
            let resv = DmaResv::default();
            resv.add(&mut fence, DMA_RESV_USAGE_KERNEL).unwrap();
            let snapshot = resv.snapshot(DMA_RESV_USAGE_KERNEL).unwrap();
            assert_eq!(snapshot.0, [&raw mut fence]);
            drop(snapshot);
            drop(resv);
            assert_eq!(
                fence
                    .refcount
                    .refcount
                    .refs
                    .counter
                    .load(core::sync::atomic::Ordering::Relaxed),
                1
            );
        }
    }

    #[test]
    fn completed_reservation_slots_release_old_fences_without_losing_pending_ones() {
        let _runtime = crate::compat::drm::runtime::worker::test_serial_runtime();
        // SAFETY: Every fence/lock remains on this stack until the reservation
        // and its iterator references are released; the test retains one ref.
        unsafe {
            let ops: DmaFenceOps = core::mem::zeroed();
            let mut lock: Spinlock = core::mem::zeroed();
            spin_lock_init(&mut lock);
            let mut fences: [DmaFence; 33] = core::mem::zeroed();
            let resv = DmaResv::default();
            for (index, fence) in fences.iter_mut().enumerate() {
                dma_fence_init(fence, &ops, &mut lock, index as u64 + 1, 1);
                if index != 0 {
                    dma_fence_signal(fence);
                }
                resv.add(fence, DMA_RESV_USAGE_KERNEL).unwrap();
            }
            let snapshot = resv.snapshot(DMA_RESV_USAGE_KERNEL).unwrap();
            assert_eq!(snapshot.0, [&raw mut fences[0], &raw mut fences[32]]);
            drop(snapshot);
            for fence in &fences[1..32] {
                assert_eq!(
                    crate::compat::drm::runtime::memory::kref_read(&fence.refcount),
                    1
                );
            }
            drop(resv);
            for fence in &fences {
                assert_eq!(
                    crate::compat::drm::runtime::memory::kref_read(&fence.refcount),
                    1
                );
            }
        }
    }

    #[test]
    fn singleton_multi_fence_array_owns_kernel_allocated_member_buffer() {
        let _runtime = crate::compat::drm::runtime::worker::test_serial_runtime();
        // SAFETY: Test exercises `DmaResv::singleton` with stack-allocated and initialized test fences.
        unsafe {
            let mut lock: Spinlock = core::mem::zeroed();
            spin_lock_init(&mut lock);
            let ops: DmaFenceOps = core::mem::zeroed();
            let mut first: DmaFence = core::mem::zeroed();
            let mut second: DmaFence = core::mem::zeroed();
            dma_fence_init(&mut first, &ops, &mut lock, 10, 1);
            dma_fence_init(&mut second, &ops, &mut lock, 10, 2);

            let resv = DmaResv::default();
            resv.add(&mut first, DMA_RESV_USAGE_KERNEL).unwrap();
            resv.add(&mut second, DMA_RESV_USAGE_KERNEL).unwrap();

            let singleton = resv.singleton(DMA_RESV_USAGE_KERNEL).unwrap();
            assert!(!singleton.is_null());
            assert_eq!(
                (*singleton).ops,
                core::ptr::addr_of!(crate::compat::drm::sync::dma_fence_array::dma_fence_array_ops)
                    .cast()
            );

            // The array release synchronously kfrees its member buffer. This
            // used to panic because the reservation path passed a Vec buffer.
            dma_fence_put(singleton);
            drop(resv);
            assert_eq!(
                first
                    .refcount
                    .refcount
                    .refs
                    .counter
                    .load(core::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(
                second
                    .refcount
                    .refcount
                    .refs
                    .counter
                    .load(core::sync::atomic::Ordering::Relaxed),
                1
            );
        }
    }
}
