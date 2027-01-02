//! Host-only coherent allocation tracking for descriptor lifetime tests.
use alloc::alloc::{alloc_zeroed, dealloc};
use core::{
    alloc::Layout,
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;

/// A fake direct device. Never expose its synthetic addresses to hardware.
#[derive(Default)]
pub struct CountingDma(AtomicUsize);

impl CountingDma {
    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    pub fn device(&'static self) -> DeviceDma {
        DeviceDma::new(
            DmaDeviceInfo::new(
                DmaDomainId::Direct,
                DmaCoherency::NonCoherent,
                DmaConstraints::new(u64::MAX),
            ),
            self,
        )
    }

    pub fn live(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

// SAFETY: Synthetic host allocations remain unique and live until their
// corresponding release consumes the handle and its exact layout.
unsafe impl DmaAllocation for CountingDma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        _: DmaConstraints,
        _: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        Err(DmaError::Unsupported("contiguous DMA allocation"))
    }

    unsafe fn dealloc_contiguous(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
        unreachable!()
    }

    unsafe fn alloc_coherent(
        &self,
        _: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        // SAFETY: DMA allocations require nonzero layouts. The returned handle
        // exclusively owns the host block until dealloc_coherent.
        if layout.size() == 0 {
            return Err(DmaError::ZeroSizedBuffer);
        }
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(DmaError::NoMemory)?;
        self.0.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the fake device uses the same address as its CPU mapping.
        Ok(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as usize as u64).into(), layout) })
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        // SAFETY: this consumes the original allocation and its exact layout.
        unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        self.0.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }
}

// SAFETY: Host descriptor tracking never installs streaming mappings.
unsafe impl DmaStreaming for CountingDma {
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

impl DmaBinding for CountingDma {}

impl DmaCache for CountingDma {}
