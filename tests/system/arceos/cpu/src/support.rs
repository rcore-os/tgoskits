//! Real ArceOS control-page leases shared by CPU integration cases.

use core::{
    num::NonZeroUsize,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_alloc::{OwnedPages, PageRequest, UsageKind, global_allocator};
use ax_cpu::{
    PhysAddr, VirtAddr,
    virtualization::{ControlMemory, StateMemory},
};

pub(crate) static LIVE_PAGES: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct ControlPages {
    pages: OwnedPages,
    virtual_start: VirtAddr,
    physical: PhysAddr,
    offset: usize,
}

impl ControlPages {
    pub(crate) fn new(offset: usize) -> Self {
        assert!(offset < 4096);
        let mut memory = Self::allocate(1);
        memory.offset = offset;
        memory
    }

    pub(crate) fn allocate(count: usize) -> Self {
        let request = PageRequest::contiguous(
            NonZeroUsize::new(count).expect("control memory requests at least one page"),
            UsageKind::Global,
        );
        let mut pages = global_allocator()
            .allocate_pages(request)
            .expect("control page allocation");
        pages.zero();
        let segment = pages
            .contiguous_segment()
            .expect("a contiguous request is served by one real block");
        assert_eq!(segment.page_count.get(), count);
        let physical = segment.physical_start;
        // The lease promises one physically contiguous page sequence, so check
        // every page through the permanent direct map instead of trusting the
        // block start the allocator reports.
        for offset in (0..count * 4096).step_by(4096) {
            assert_eq!(
                ax_plat::mem::virt_to_phys(segment.virtual_start + offset),
                physical + offset
            );
        }
        LIVE_PAGES.fetch_add(count, Ordering::Relaxed);
        Self {
            pages,
            virtual_start: segment.virtual_start,
            physical,
            offset: 0,
        }
    }
}

// SAFETY: the real allocator supplies exclusive, initialized, write-back pages
// in one physically contiguous block, and the constructor verifies that whole
// page sequence through the permanent direct map. No Clone or external owner
// exists, and the owner is never converted into a raw segment, so forgetting
// this lease keeps every page alive after failed hardware retirement.
unsafe impl StateMemory for ControlPages {
    fn virtual_address(&self) -> NonNull<u8> {
        NonNull::new((self.virtual_start + self.offset).as_mut_ptr()).unwrap()
    }
    fn byte_len(&self) -> usize {
        self.pages.requested_pages() * 4096 - self.offset
    }
}

impl Drop for ControlPages {
    fn drop(&mut self) {
        LIVE_PAGES.fetch_sub(self.pages.requested_pages(), Ordering::Relaxed);
    }
}

// SAFETY: the allocator supplies coherent WB pages; physical contiguity and
// permanent mappings are established at allocation, and CPU retirement owns
// the lease until all hardware references have been removed.
unsafe impl ControlMemory for ControlPages {
    fn physical_address(&self) -> PhysAddr {
        self.physical + self.offset
    }
}
