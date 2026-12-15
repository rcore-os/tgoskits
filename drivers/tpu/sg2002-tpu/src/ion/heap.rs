//! Ion 堆管理

use alloc::sync::Arc;
use core::alloc::Layout;

use dma_api::{CoherentArray, DeviceDma, DmaError};

use super::{
    error::{IonError, IonResult},
    types::{IonBuffer, IonHeapType},
};

/// Ion 堆管理器
pub struct IonHeapManager {
    dma: DeviceDma,
}

impl Default for IonHeapManager {
    fn default() -> Self {
        Self::new()
    }
}

impl IonHeapManager {
    /// 创建新的堆管理器
    pub fn new() -> Self {
        Self {
            dma: axklib::dma::device(dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::NonCoherent,
                dma_api::DmaConstraints::new(u64::MAX),
            )),
        }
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

        let dma = match heap_type {
            IonHeapType::System => {
                // 系统堆使用普通的 DMA 内存
                self.alloc_dma_buffer(size, align)?
            }
            IonHeapType::DmaCoherent => {
                // DMA coherent 堆
                self.alloc_dma_buffer(size, align)?
            }
            IonHeapType::Carveout => {
                // Carveout 堆暂时不支持，使用 DMA 内存代替
                warn!("Carveout heap not implemented, using DMA heap instead");
                self.alloc_dma_buffer(size, align)?
            }
        };

        let buffer = Arc::new(IonBuffer::new(dma, size));
        debug!("Allocated Ion buffer with handle: {:?}", buffer.handle);

        Ok(buffer)
    }

    /// 分配 DMA 内存
    fn alloc_dma_buffer(&self, size: usize, align: usize) -> IonResult<CoherentArray<u8>> {
        Layout::from_size_align(size, align).map_err(|_| IonError::InvalidArg)?;
        self.dma
            .coherent_array_zero_with_align(size, align)
            .map_err(|err| match err {
                DmaError::LayoutError(_) => IonError::InvalidArg,
                _ => IonError::NoMemory,
            })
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
        DeviceDma, DmaAllocHandle, DmaConstraints, DmaDirection, DmaError, DmaMapHandle, DmaOp,
    };

    use self::std::alloc::{alloc, dealloc};
    use super::{IonHeapManager, IonHeapType};

    struct TestDma;

    static TEST_DMA: TestDma = TestDma;
    static RELEASES: AtomicUsize = AtomicUsize::new(0);

    impl DmaOp for TestDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Option<DmaAllocHandle> {
            None
        }

        unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) {}

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            // SAFETY: the test backend receives a nonempty validated DMA layout.
            let ptr = NonNull::new(unsafe { alloc(layout) })?;
            // SAFETY: the fresh allocation covers the full layout. Dirty bytes
            // make padding initialization observable independently of the host.
            unsafe { ptr.as_ptr().write_bytes(0xa5, layout.size()) };
            // SAFETY: the handle owns the allocation until dealloc_coherent.
            Some(unsafe { DmaAllocHandle::new(ptr, ptr, 0x4000_u64.into(), layout) })
        }

        unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
            RELEASES.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the handle retains the original allocation and layout.
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    #[test]
    fn ion_buffer_preserves_size_address_and_last_arc_release() {
        RELEASES.store(0, Ordering::SeqCst);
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
        assert_eq!(RELEASES.load(Ordering::SeqCst), 0);
        drop(mmap_owner);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 1);
    }
}
