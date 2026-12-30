use alloc::sync::Arc;
use core::{num::NonZeroUsize, ptr::NonNull};

use mbarrier::mb;

use crate::{
    DirectWindows, DmaAccessError, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDirection,
    DmaDomainId, DmaError, DmaMapHandle, SharedBinding, SharedPages,
};

cfg_if::cfg_if! {
    if #[cfg(target_arch = "aarch64")] {
        #[path = "aarch64.rs"]
        pub mod arch;
    } else{
        #[path = "nop.rs"]
        pub mod arch;
    }
}

/// Platform backend contract for DMA allocation, translation, and cache
/// maintenance.
///
/// Implementations serve one address domain. `DeviceDma` validates returned
/// addresses against device constraints and chooses the coherent or
/// non-coherent path before delegating to this backend.
pub trait DmaOp: Sync + Send + 'static {
    /// Returns the allocation page size in bytes used by this backend.
    fn page_size(&self) -> usize;

    /// Identity of the device address space implemented by this backend.
    ///
    /// Translated backends must override this method. It is checked when a
    /// device capability is constructed, so metadata alone cannot claim an
    /// IOMMU domain while its backend still returns physical addresses.
    fn domain_id(&self) -> DmaDomainId {
        DmaDomainId::Direct
    }

    /// Returns the bound direct windows and constraints for physical placement.
    ///
    /// The effective constraints may only be narrower than the supplied
    /// constraints. Absence of verified windows is an error, not identity.
    /// This method does not retain backing memory or grant DMA access.
    fn direct_placement(
        &self,
        _size: NonZeroUsize,
        _constraints: DmaConstraints,
    ) -> Result<(&DirectWindows, DmaConstraints), DmaError> {
        Err(DmaError::MappingFailed)
    }

    /// Installs a persistent translation for pinned pages and `direction`.
    ///
    /// Install only the requested device permissions and honor `constraints`.
    /// Implementations must keep the pages in the backend's release record.
    /// Failed installation must undo the installed prefix and synchronize its
    /// invalidation before releasing the pages or IOVA. On failure to undo
    /// installation or invalidate, the record must remain in quarantine.
    /// Device address mask, segment boundary, and segment-size constraints
    /// apply to the device-visible logical length (`pages.len()`). IOVA
    /// reservation rounds up to whole pages covering `pages.len()`, trailing
    /// padding pages beyond that coverage must not be mapped or exposed to the
    /// device, and the published segment length must equal `pages.len()`.
    /// Physical-limit checks must cover every physical page actually mapped.
    /// Direct capabilities use verified windows instead of this hook.
    fn map_shared(
        self: Arc<Self>,
        _pages: SharedPages,
        _direction: DmaDirection,
        _constraints: DmaConstraints,
    ) -> Result<SharedBinding, DmaAccessError> {
        Err(DmaAccessError::Unsupported("shared translation"))
    }

    /// Reports the inclusive physical-address limit for shared translation.
    ///
    /// `None` means the backend supplies no proven physical-address limit, so
    /// callers planning shared allocation or strict shared binding must reject
    /// the request instead of choosing an arbitrary address.
    fn shared_phys_limit(&self) -> Option<u64> {
        None
    }

    /// Allocates a device-visible contiguous DMA address range.
    ///
    /// The returned CPU mapping is normal memory. Non-coherent platforms must
    /// use `sync_alloc_for_device` and `sync_alloc_for_cpu` to transfer
    /// ownership between CPU and device.
    ///
    /// # Safety
    ///
    /// Implementations must return a live allocation described by `layout`,
    /// with a DMA address range satisfying `constraints`, and that allocation
    /// must remain valid until `dealloc_contiguous`.
    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Option<DmaAllocHandle>;

    /// Fallible allocation for backends that distinguish physical memory,
    /// IOVA exhaustion, and page-table update failure.
    ///
    /// A translated backend must override this method and only return a
    /// handle after all translations are visible to the device. Partial
    /// mapping failure must unwind completed mappings and synchronize the
    /// IOTLB before reusing the pages or IOVA.
    ///
    /// # Safety
    ///
    /// The returned allocation obeys the same lifetime and layout contract
    /// as `alloc_contiguous`.
    unsafe fn try_alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.alloc_contiguous(constraints, layout) }.ok_or(DmaError::NoMemory)
    }

    /// A backend that allocated the storage itself publishes its release record
    /// through `DmaAllocHandle::new_contiguous_physical_with_owner` and takes it
    /// back here with `DmaAllocHandle::into_backend_owner`. Dropping a handle
    /// neither releases storage nor proves that the device stopped using it, so
    /// this method is the only release path.
    ///
    /// # Safety
    ///
    /// Must be paired with `alloc_contiguous`. The device must no longer own the
    /// buffer.
    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle);

    /// Releases an allocation only after device translations are invalidated.
    ///
    /// If invalidation fails, the backend must retain the physical storage
    /// and IOVA in quarantine because the device may still access them. The
    /// handle is consumed regardless of the result.
    ///
    /// # Safety
    ///
    /// Must be paired with `try_alloc_contiguous` or `alloc_contiguous`;
    /// the device must no longer own the buffer.
    unsafe fn try_dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.dealloc_contiguous(handle) };
        Ok(())
    }

    /// Creates a coherent CPU mapping for a non-coherent DMA device.
    ///
    /// `DeviceDma` calls this branch only when the device is non-coherent.
    /// Coherent devices retain the normal mapping returned by
    /// `alloc_contiguous`. Ordering barriers remain the driver's responsibility.
    ///
    /// # Safety
    ///
    /// Implementations must return a live allocation described by `layout`,
    /// with a DMA address range satisfying `constraints`, and with the backend's
    /// coherent mapping policy applied until `dealloc_coherent`. When the CPU
    /// mapping is an alias, the handle must retain the original allocation
    /// address privately for release.
    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Option<DmaAllocHandle>;

    /// Coherent allocation with typed failure reasons.
    ///
    /// # Safety
    ///
    /// The returned allocation obeys the same lifetime and layout contract
    /// as `alloc_coherent`.
    unsafe fn try_alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        unsafe { self.alloc_coherent(constraints, layout) }.ok_or(DmaError::NoMemory)
    }

    /// Releases an allocation previously returned by `alloc_coherent` and
    /// restores the backend's normal mapping state.
    ///
    /// # Safety
    ///
    /// Must be paired with `alloc_coherent`. The handle is consumed even when
    /// this operation fails. On failure the implementation must quarantine the
    /// allocation instead of returning its storage to the allocator. A stored
    /// release record is taken back here, as in `dealloc_contiguous`.
    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError>;

    /// Maps an existing caller-owned buffer for streaming DMA.
    ///
    /// # Safety
    ///
    /// `addr..addr + size` must remain live until `unmap_streaming`, and CPU
    /// access while the device owns the mapping must follow the sync contract.
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError>;

    /// A backend that created bounce storage or a translation for the mapping
    /// publishes its release record through `DmaMapHandle::new_with_owner` and
    /// takes it back here with `DmaMapHandle::into_backend_owner`. Dropping a
    /// handle neither unmaps the range nor proves that the device stopped.
    ///
    /// # Safety
    ///
    /// Must be paired with `map_streaming`. The device must no longer own the
    /// mapping.
    unsafe fn unmap_streaming(&self, handle: DmaMapHandle);

    /// Unmaps a streaming buffer and synchronizes device TLB invalidation.
    ///
    /// On failure the backend must quarantine any physical bounce storage
    /// and IOVA still reachable by the device. A translated backend must
    /// avoid mapping borrowed source pages directly unless invalidation
    /// cannot fail while those pages are reachable: safe streaming mappings
    /// release the source borrow after drop, including this error path.
    /// A stored release record is taken back here, as in `unmap_streaming`.
    ///
    /// # Safety
    ///
    /// Must be paired with `map_streaming`; device access has stopped.
    unsafe fn try_unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        unsafe { self.unmap_streaming(handle) };
        Ok(())
    }

    /// Cleans CPU-written cache lines covering `addr..addr + size` for device
    /// visibility.
    ///
    /// The caller must ensure the range is mapped and excludes concurrent
    /// writers. The default implementation applies a memory barrier before the
    /// architecture cache operation.
    fn flush(&self, addr: NonNull<u8>, size: usize) {
        mb();
        arch::flush(addr, size)
    }

    /// Invalidates cached device-written data covering `addr..addr + size` so
    /// subsequent CPU reads observe memory.
    ///
    /// The caller must ensure the range is mapped and excludes concurrent
    /// device writers. The default implementation performs the architecture
    /// operation followed by a memory barrier.
    fn invalidate(&self, addr: NonNull<u8>, size: usize) {
        arch::invalidate(addr, size);
        mb();
    }

    /// Cleans and invalidates cached data covering `addr..addr + size` for
    /// bidirectional access.
    ///
    /// The caller must ensure the range is mapped and excludes concurrent
    /// device or CPU writers. The default brackets the architecture operation
    /// with memory barriers.
    fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
        mb();
        arch::flush_invalidate(addr, size);
        mb();
    }

    /// Makes `size` bytes starting at `offset` of an owned allocation visible
    /// to the device for `direction`.
    ///
    /// The default flushes for `ToDevice` and `Bidirectional` transfers and
    /// invalidates for `FromDevice` transfers. `offset + size` must be within
    /// the allocation.
    fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if matches!(
            direction,
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        ) {
            self.flush(unsafe { handle.as_ptr().add(offset) }, size);
        } else if matches!(direction, DmaDirection::FromDevice) {
            self.invalidate(unsafe { handle.as_ptr().add(offset) }, size);
        }
    }

    /// Makes `size` bytes written by the device visible to the CPU at `offset`
    /// of an owned allocation for `direction`.
    ///
    /// The default invalidates cached lines for `FromDevice` and
    /// `Bidirectional` transfers. `offset + size` must be within the
    /// allocation.
    fn sync_alloc_for_cpu(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if matches!(
            direction,
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        ) {
            self.invalidate(unsafe { handle.as_ptr().add(offset) }, size);
        }
    }

    /// Makes `size` bytes starting at `offset` of a streaming mapping ready
    /// for the device for `direction`.
    ///
    /// For bounce-backed mappings the default copies CPU data into the bounce
    /// buffer for `ToDevice` and `Bidirectional` transfers and maintains cache
    /// visibility according to `coherency`. Direct mappings flush or
    /// invalidate according to `direction` and `coherency`.
    fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        let source = unsafe { handle.as_ptr().add(offset) };
        if let Some(map_virt) = handle.bounce_ptr()
            && map_virt != handle.as_ptr()
        {
            let target = unsafe { map_virt.add(offset) };
            if matches!(
                direction,
                DmaDirection::ToDevice | DmaDirection::Bidirectional
            ) {
                unsafe {
                    target
                        .as_ptr()
                        .copy_from_nonoverlapping(source.as_ptr(), size);
                }
                if coherency == DmaCoherency::NonCoherent {
                    self.flush(target, size);
                }
            } else if matches!(direction, DmaDirection::FromDevice)
                && coherency == DmaCoherency::NonCoherent
            {
                self.invalidate(target, size);
            }
            return;
        }

        if coherency == DmaCoherency::Coherent {
            return;
        }

        match direction {
            DmaDirection::ToDevice => self.flush(source, size),
            DmaDirection::FromDevice => self.invalidate(source, size),
            DmaDirection::Bidirectional => self.flush_invalidate(source, size),
        }
    }

    /// Makes `size` bytes starting at `offset` of a streaming mapping visible
    /// to the CPU for `direction`.
    ///
    /// The default invalidates direct mappings for non-coherent devices and
    /// copies bounce-buffer data back into the caller buffer for `FromDevice`
    /// and `Bidirectional` transfers.
    fn sync_map_for_cpu(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        if !matches!(
            direction,
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        ) {
            return;
        }

        let target = unsafe { handle.as_ptr().add(offset) };
        if let Some(map_virt) = handle.bounce_ptr()
            && map_virt != handle.as_ptr()
        {
            let source = unsafe { map_virt.add(offset) };
            if coherency == DmaCoherency::NonCoherent {
                self.invalidate(source, size);
            }
            unsafe {
                target
                    .as_ptr()
                    .copy_from_nonoverlapping(source.as_ptr(), size);
            }
            return;
        }

        if coherency == DmaCoherency::NonCoherent {
            self.invalidate(target, size);
        }
    }
}
