use core::ptr::NonNull;

use crate::{DmaAllocHandle, DmaCoherency, DmaDirection, DmaMapHandle};

/// Real platform operations for non-coherent, write-back memory. A barrier
/// alone does not satisfy this contract. The implementation must include the
/// ordering required by its architecture and handle partial cache lines.
pub trait CacheOps {
    /// Make CPU writes visible to the device.
    ///
    /// # Safety
    /// The range must be mapped and live with no concurrent writers.
    unsafe fn flush(&self, addr: NonNull<u8>, size: usize);

    /// Observe writes from the device.
    ///
    /// # Safety
    /// The caller must own the range and have stopped overlapping DMA.
    /// No dirty CPU data in the invalidated bytes may need preservation.
    unsafe fn invalidate(&self, addr: NonNull<u8>, size: usize);

    /// Publish CPU writes and invalidate the corresponding lines.
    ///
    /// # Safety
    /// The caller must own the live range exclusively until completion.
    unsafe fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
        // SAFETY: Exclusive ownership spans both operations. Cleaning first
        // preserves the CPU's writes before the lines are invalidated.
        unsafe {
            self.flush(addr, size);
            self.invalidate(addr, size);
        }
    }
}

/// Cache policy and data transfer for allocations and temporary mappings.
///
/// The default has no maintenance capability. Coherent devices still need
/// bounce copies. A backend advertising operations must keep them available
/// for the lifetime of every admitted write-back allocation and mapping.
pub trait DmaCache {
    /// Return `None` when the platform cannot perform actual maintenance.
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        None
    }

    /// Hand off an owned write-back range to a non-coherent device.
    ///
    /// # Safety
    /// The caller must own this backend's live handle, have an admitted
    /// cache provider, and supply an initialized in-bounds range before DMA.
    unsafe fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        // SAFETY: The checked subrange is still owned by the CPU.
        unsafe { prepare_write_back(self, handle.as_ptr().add(offset), size, direction) };
    }

    /// Return an owned range to the CPU after non-coherent DMA.
    ///
    /// # Safety
    /// The range must be inside this backend's live allocation and have
    /// completed its matching device access without concurrent CPU writes.
    unsafe fn sync_alloc_for_cpu(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if direction != DmaDirection::ToDevice {
            // SAFETY: The completed device write covers a checked subrange.
            unsafe { admitted_cache(self).invalidate(handle.as_ptr().add(offset), size) };
        }
    }

    /// Prepare a temporary mapping, including any necessary bounce copy.
    ///
    /// # Safety
    /// The source range must be in bounds and CPU-owned. A distinct bounce
    /// buffer must be disjoint, live and large enough for the same range.
    /// The direction and coherency must belong to the admitted mapping.
    unsafe fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        let bounce = handle.bounce_ptr().filter(|p| *p != handle.as_ptr());
        // SAFETY: Both ranges cover the same checked offset and length.
        let source = unsafe { handle.as_ptr().add(offset) };
        let target = if let Some(base) = bounce {
            // SAFETY: A distinct bounce allocation is disjoint and CPU-owned.
            let target = unsafe { base.add(offset) };
            if direction != DmaDirection::FromDevice {
                // SAFETY: The initialized source and unique target do not overlap.
                unsafe {
                    target
                        .as_ptr()
                        .copy_from_nonoverlapping(source.as_ptr(), size)
                };
            }
            target
        } else {
            source
        };
        if coherency == DmaCoherency::NonCoherent {
            // SAFETY: DMA has not started. Only the device view is published.
            unsafe { prepare_write_back(self, target, size, direction) };
        }
    }

    /// Observe device writes before copying a bounce range back to its owner.
    ///
    /// # Safety
    /// The mapping and both ranges must remain live, in bounds, and free of
    /// concurrent access. The matching DMA must have stopped.
    unsafe fn sync_map_for_cpu(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        if direction == DmaDirection::ToDevice {
            return;
        }
        let source = handle.bounce_ptr().unwrap_or(handle.as_ptr());
        // SAFETY: The mapping covers the checked offset in either allocation.
        let device_bytes = unsafe { source.add(offset) };
        if coherency == DmaCoherency::NonCoherent {
            // SAFETY: The device has completed and the CPU has not written.
            unsafe { admitted_cache(self).invalidate(device_bytes, size) };
        }
        if source != handle.as_ptr() {
            // SAFETY: A distinct bounce allocation is disjoint from the live
            // caller buffer. Both retain the checked logical byte range.
            unsafe {
                handle
                    .as_ptr()
                    .add(offset)
                    .as_ptr()
                    .copy_from_nonoverlapping(device_bytes.as_ptr(), size);
            }
        }
    }
}

/// Clean before discarding a partial line: a device write need not replace
/// every dirty byte in that line. Invalidate again after the device stops.
///
/// # Safety
/// The CPU exclusively owns the live range and any affected cache lines.
unsafe fn prepare_write_back(
    backend: &(impl DmaCache + ?Sized),
    start: NonNull<u8>,
    size: usize,
    direction: DmaDirection,
) {
    if size == 0 {
        return;
    }
    let ops = admitted_cache(backend);
    // SAFETY: Exclusive ownership lasts through both cache operations.
    unsafe {
        match direction {
            DmaDirection::ToDevice => ops.flush(start, size),
            DmaDirection::FromDevice | DmaDirection::Bidirectional => {
                ops.flush_invalidate(start, size)
            }
        }
    }
}

fn admitted_cache(backend: &(impl DmaCache + ?Sized)) -> &dyn CacheOps {
    backend
        .cache_ops()
        .expect("admitted DMA backend lost cache maintenance")
}

#[cfg(test)]
mod tests {
    use core::{alloc::Layout, cell::RefCell};

    use super::*;
    use crate::DmaAddr;

    #[test]
    fn prepare_preserves_dirty_bytes_and_operates_on_the_device_view() {
        let cache = RecordingCache::default();
        let mut source = [1u8, 2, 3, 4];
        let mut bounce = [0u8; 4];
        let layout = Layout::new::<[u8; 4]>();
        let cpu = NonNull::from(&mut source).cast::<u8>();
        let device = NonNull::from(&mut bounce).cast::<u8>();
        // SAFETY: The arrays stay live and disjoint throughout these simulated
        // handoffs. No actual device is started, so the CPU can inspect them.
        let mapping =
            unsafe { DmaMapHandle::new(cpu, DmaAddr::from(0x1000), layout, Some(device)) };
        // SAFETY: This mock allocation borrows the CPU array only after all
        // uses of its temporary mapping; the mock owns no release record.
        unsafe {
            cache.sync_map_for_device(
                &mapping,
                1,
                2,
                DmaDirection::ToDevice,
                DmaCoherency::NonCoherent,
            );
            assert_eq!(device.cast::<[u8; 4]>().read(), [0, 2, 3, 0]);
            cpu.add(1).write(9);
            cache.sync_map_for_device(
                &mapping,
                1,
                2,
                DmaDirection::FromDevice,
                DmaCoherency::NonCoherent,
            );
            assert_eq!(device.cast::<[u8; 4]>().read(), [0, 2, 3, 0]);
            cache.sync_map_for_device(
                &mapping,
                1,
                2,
                DmaDirection::Bidirectional,
                DmaCoherency::Coherent,
            );
            assert_eq!(device.cast::<[u8; 4]>().read(), [0, 9, 3, 0]);
            let owned = DmaAllocHandle::new(cpu, cpu, DmaAddr::from(0x2000), layout);
            cache.sync_alloc_for_device(&owned, 1, 2, DmaDirection::FromDevice);
            cache.sync_alloc_for_device(&owned, 1, 2, DmaDirection::Bidirectional);
        }
        let device = device.as_ptr() as usize + 1;
        let cpu = cpu.as_ptr() as usize + 1;
        assert_eq!(
            *cache.ops.borrow(),
            alloc::vec![
                ("flush", device, 2),
                ("flush_invalidate", device, 2),
                ("flush_invalidate", cpu, 2),
                ("flush_invalidate", cpu, 2),
            ]
        );
    }

    #[derive(Default)]
    struct RecordingCache {
        ops: RefCell<alloc::vec::Vec<(&'static str, usize, usize)>>,
    }

    impl DmaCache for RecordingCache {
        fn cache_ops(&self) -> Option<&dyn CacheOps> {
            Some(self)
        }
    }

    impl CacheOps for RecordingCache {
        unsafe fn flush(&self, addr: NonNull<u8>, size: usize) {
            self.ops
                .borrow_mut()
                .push(("flush", addr.as_ptr() as usize, size));
        }

        unsafe fn invalidate(&self, addr: NonNull<u8>, size: usize) {
            self.ops
                .borrow_mut()
                .push(("invalidate", addr.as_ptr() as usize, size));
        }

        unsafe fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
            self.ops
                .borrow_mut()
                .push(("flush_invalidate", addr.as_ptr() as usize, size));
        }
    }
}
