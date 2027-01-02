//! Ion 堆管理

use alloc::sync::Arc;
use core::alloc::Layout;

use ax_memory_addr::PAGE_SIZE_4K;
use dma_api::{DeviceDma, DmaError};

use super::{
    error::{IonError, IonResult},
    types::{IonBuffer, IonHeapType},
};

/// Ion heap manager backed by a caller-supplied device DMA capability.
pub struct IonHeapManager {
    dma: DeviceDma,
}

impl IonHeapManager {
    /// Creates a heap manager bound to `dma` (for SG2002, cloned from the TPU).
    pub fn new(dma: DeviceDma) -> Self {
        Self { dma }
    }

    /// Returns the DMA capability that owns every buffer allocated by this heap.
    pub fn dma(&self) -> &DeviceDma {
        &self.dma
    }

    /// 从指定堆分配缓冲区
    pub fn alloc_buffer(
        &self,
        size: usize,
        align: usize,
        heap_type: IonHeapType,
    ) -> IonResult<Arc<IonBuffer>> {
        debug!(
            "Allocating Ion buffer: size={}, align={}, heap_type={:?}",
            size, align, heap_type
        );
        // 校验参数
        if size == 0 {
            return Err(IonError::InvalidArg);
        }

        // All exposed heap IDs currently use coherent DMA. User mappings
        // include the final page, so zero its padding as part of the allocation.
        let mapped_len = size
            .checked_next_multiple_of(PAGE_SIZE_4K)
            .ok_or(IonError::InvalidArg)?;
        Layout::from_size_align(mapped_len, align).map_err(|_| IonError::InvalidArg)?;
        let dma = self
            .dma
            .coherent_array_zero_with_align(mapped_len, align.max(PAGE_SIZE_4K))
            .map_err(|err| match err {
                DmaError::LayoutError(_) => IonError::InvalidArg,
                DmaError::Unsupported(_) => IonError::NotSupported,
                _ => IonError::NoMemory,
            })?;
        Ok(Arc::new(IonBuffer::new(self.dma.clone(), dma, size)))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use ax_memory_addr::PAGE_SIZE_4K;
    use dma_api::{
        DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaConstraints,
        DmaDirection, DmaError, DmaMapHandle, DmaStreaming,
    };

    use self::std::alloc::{alloc, dealloc};
    use super::{IonHeapManager, IonHeapType};

    struct TestDma {
        releases: AtomicUsize,
    }

    unsafe impl DmaAllocation for TestDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Result<DmaAllocHandle, DmaError> {
            // SAFETY: the test backend receives a nonempty validated DMA layout.
            let ptr = NonNull::new(unsafe { alloc(layout) }).ok_or(DmaError::NoMemory)?;
            // SAFETY: the fresh allocation covers the full layout. Dirty bytes
            // make padding initialization observable independently of the host.
            unsafe { ptr.as_ptr().write_bytes(0xa5, layout.size()) };
            // SAFETY: the handle owns the allocation until dealloc_coherent.
            Ok(unsafe { DmaAllocHandle::new(ptr, ptr, 0x4000_u64.into(), layout) })
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the handle retains the original allocation and layout.
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }
    }

    unsafe impl DmaStreaming for TestDma {
        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
            Ok(())
        }
    }

    impl DmaBinding for TestDma {}

    impl DmaCache for TestDma {}

    #[test]
    fn ion_buffer_preserves_size_address_and_last_arc_release() {
        static TEST_DMA: TestDma = TestDma {
            releases: AtomicUsize::new(0),
        };
        TEST_DMA.releases.store(0, Ordering::SeqCst);
        let dma = DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            &TEST_DMA,
        );
        let heap = IonHeapManager { dma };
        let buffer = heap.alloc_buffer(123, 8, IonHeapType::System).unwrap();
        assert_eq!(buffer.size, 123);
        assert_eq!(buffer.dma_addr().as_u64(), 0x4000);
        assert_eq!(buffer.mapped_len(), PAGE_SIZE_4K);
        assert!(
            buffer
                .cpu_ptr()
                .as_ptr()
                .addr()
                .is_multiple_of(PAGE_SIZE_4K)
        );
        // SAFETY: no transfer has started and the buffer owns mapped_len bytes.
        let bytes =
            unsafe { core::slice::from_raw_parts(buffer.cpu_ptr().as_ptr(), buffer.mapped_len()) };
        assert!(bytes.iter().all(|&byte| byte == 0));

        let mmap_owner = buffer.clone();
        drop(buffer);
        assert_eq!(TEST_DMA.releases.load(Ordering::SeqCst), 0);
        drop(mmap_owner);
        assert_eq!(TEST_DMA.releases.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ion_buffer_reports_only_its_owning_device_dma() {
        static TEST_DMA: TestDma = TestDma {
            releases: AtomicUsize::new(0),
        };
        let info = dma_api::DmaDeviceInfo::new(
            dma_api::DmaDomainId::Direct,
            dma_api::DmaCoherency::NonCoherent,
            DmaConstraints::new(u32::MAX as u64).with_align(PAGE_SIZE_4K),
        );
        let owner = DeviceDma::new(info, &TEST_DMA);
        let other = DeviceDma::new(info, &TEST_DMA);
        let heap = IonHeapManager::new(owner.clone());
        let buffer = heap.alloc_buffer(64, 16, IonHeapType::DmaCoherent).unwrap();
        assert!(buffer.belongs_to(&owner));
        assert!(!buffer.belongs_to(&other));
        assert!(!buffer.belongs_to(&DeviceDma::new(info, &TEST_DMA)));
    }

    #[test]
    fn ion_buffer_separates_physical_addr_and_range_lookup() {
        use dma_api::DmaPhysAddr;

        use crate::ion::IonBufferManager;

        struct OffsetDma {
            phys: Option<DmaPhysAddr>,
            dma: u64,
        }

        static OFFSET_BACKEND: OffsetDma = OffsetDma {
            phys: Some(DmaPhysAddr::new(0x9000_0000)),
            dma: 0x1000_0000,
        };
        static NO_PHYS_BACKEND: OffsetDma = OffsetDma {
            phys: None,
            dma: 0x2000_0000,
        };

        unsafe impl DmaAllocation for OffsetDma {
            fn page_size(&self) -> usize {
                4096
            }

            unsafe fn alloc_contiguous(
                &self,
                _constraints: DmaConstraints,
                _layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                Err(DmaError::NoMemory)
            }

            unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
                Ok(())
            }

            unsafe fn alloc_coherent(
                &self,
                _constraints: DmaConstraints,
                layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                let ptr = NonNull::new(unsafe { alloc(layout) }).ok_or(DmaError::NoMemory)?;
                // SAFETY: handle owns allocation until dealloc_coherent.
                Ok(match self.phys {
                    Some(phys) => unsafe {
                        DmaAllocHandle::new_contiguous_physical(
                            ptr,
                            ptr,
                            phys,
                            self.dma.into(),
                            layout,
                        )
                    },
                    None => unsafe { DmaAllocHandle::new(ptr, ptr, self.dma.into(), layout) },
                })
            }

            unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
                // SAFETY: handle retains original allocation and layout.
                unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
                Ok(())
            }
        }

        unsafe impl DmaStreaming for OffsetDma {
            unsafe fn map_streaming(
                &self,
                _constraints: DmaConstraints,
                _addr: NonNull<u8>,
                _size: NonZeroUsize,
                _direction: DmaDirection,
            ) -> Result<DmaMapHandle, DmaError> {
                Err(DmaError::NoMemory)
            }

            unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
                Ok(())
            }
        }

        impl DmaBinding for OffsetDma {}
        impl DmaCache for OffsetDma {}

        let info = dma_api::DmaDeviceInfo::new(
            dma_api::DmaDomainId::Direct,
            dma_api::DmaCoherency::NonCoherent,
            DmaConstraints::new(u32::MAX as u64).with_align(PAGE_SIZE_4K),
        );
        let offset_buf = IonHeapManager::new(DeviceDma::new(info, &OFFSET_BACKEND))
            .alloc_buffer(128, PAGE_SIZE_4K, IonHeapType::DmaCoherent)
            .unwrap();
        assert_eq!(
            offset_buf.physical_addr(),
            Some(DmaPhysAddr::new(0x9000_0000))
        );
        assert_eq!(offset_buf.dma_addr().as_u64(), 0x1000_0000);

        let no_phys_buf = IonHeapManager::new(DeviceDma::new(info, &NO_PHYS_BACKEND))
            .alloc_buffer(128, PAGE_SIZE_4K, IonHeapType::DmaCoherent)
            .unwrap();
        assert_eq!(no_phys_buf.physical_addr(), None);
        assert_eq!(no_phys_buf.dma_addr().as_u64(), 0x2000_0000);

        let manager = IonBufferManager::new();
        manager.register_buffer(offset_buf.clone()).unwrap();
        assert!(
            manager
                .find_by_dma_range(0x1000_0000, PAGE_SIZE_4K as u64)
                .is_some()
        );
        assert!(manager.find_by_dma_range(0x1000_0800, 128).is_some());
        assert!(manager.find_by_dma_range(0, 128).is_none());
        assert!(
            manager
                .find_by_dma_range(0x1000_0000, PAGE_SIZE_4K as u64 + 1)
                .is_none()
        );
        assert!(manager.find_by_dma_range(0x1000_0f00, u64::MAX).is_none());
    }
}
