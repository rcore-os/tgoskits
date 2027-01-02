//! A final image with no kernel runtime, host-test feature or direct ax-sync dependency.

use std::{
    alloc::{Layout, alloc, dealloc},
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use dma_api::{
    DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints,
    DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle, DmaStreaming,
};

#[cfg(feature = "pool")]
mod provider;

static LIVE: AtomicUsize = AtomicUsize::new(0);

fn main() {
    let device = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        ),
        &Backend,
    );
    let mut ring = device.coherent_array_zero::<[u32; 56]>(2).unwrap();
    ring.set_cpu(1, [7; 56]);
    assert_eq!(ring.read_cpu(0), Some([0; 56]));
    assert_eq!(ring.read_cpu(1), Some([7; 56]));
    drop(ring);

    #[cfg(feature = "unbound-pool")]
    recycle(device);
    #[cfg(feature = "pool")]
    provider::assert_balanced();
    assert_eq!(LIVE.load(Ordering::Relaxed), 0);
}

#[cfg(feature = "unbound-pool")]
fn recycle(device: DeviceDma) {
    let layout = Layout::from_size_align(4096, 4096).unwrap();
    let pool = dma_api::ContiguousBufferPool::new_fixed(device, layout, DmaDirection::ToDevice, 1)
        .unwrap();
    #[cfg(feature = "pool")]
    assert_eq!(provider::releases(), 0, "unpublished pool took a lock");

    let buffer = pool.alloc().unwrap();
    let address = buffer.dma_addr();
    assert!(matches!(pool.alloc(), Err(DmaError::NoMemory)));
    drop(buffer);

    let mut local = pool.local();
    #[cfg(all(feature = "pool", target_has_atomic = "64"))]
    let before = provider::releases();
    let buffer = local.alloc().unwrap();
    assert_eq!(buffer.dma_addr(), address);
    assert!(local.recycle(buffer).is_ok());
    #[cfg(all(feature = "pool", target_has_atomic = "64"))]
    assert_eq!(provider::releases(), before, "local hit took a lock");
}

// Type-check the real constructor, but never execute it with invalid elements.
#[cfg(feature = "invalid-elements")]
fn invalid_elements(device: &DeviceDma) {
    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Padded(u8, u32);

    let _ = device.coherent_array_zero::<bool>(1);
    let _ = device.coherent_array_zero::<&'static u32>(1);
    let _ = device.coherent_array_zero::<NonZeroUsize>(1);
    let _ = device.coherent_array_zero::<Padded>(1);
}

struct Backend;

// SAFETY: Only the synthetic coherent device above sees these host addresses.
// Each unique allocation remains live until its handle is consumed.
unsafe impl DmaAllocation for Backend {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        if layout.size() == 0 {
            return Err(DmaError::ZeroSizedBuffer);
        }
        // SAFETY: The layout is nonempty. The caller initializes it before reading.
        let ptr = NonNull::new(unsafe { alloc(layout) }).ok_or(DmaError::NoMemory)?;
        LIVE.fetch_add(1, Ordering::Relaxed);
        // SAFETY: The synthetic device has the same flat address space as the CPU.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.addr().get() as u64).into(), layout) })
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        // SAFETY: The consumed handle carries the original pointer and layout.
        unsafe { dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
        LIVE.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }

    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        Err(DmaError::Unsupported("uncached alias"))
    }

    unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        unreachable!()
    }
}

// SAFETY: No borrowed mapping can be created by this backend.
unsafe impl DmaStreaming for Backend {
    unsafe fn map_streaming(
        &self,
        _: DmaConstraints,
        _: NonNull<u8>,
        _: NonZeroUsize,
        _: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        Err(DmaError::MappingFailed)
    }

    unsafe fn unmap_streaming(&self, _: DmaMapHandle) -> Result<(), DmaError> {
        unreachable!()
    }
}

impl DmaBinding for Backend {}
impl DmaCache for Backend {}
