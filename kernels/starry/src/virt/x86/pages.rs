//! Stable contiguous frames for x86 control structures and shared run pages.
use core::{num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_cpu::{
    PhysAddr,
    virtualization::{ControlMemory, StateMemory},
};
use ax_memory_addr::PAGE_SIZE_4K as PAGE;

use crate::{StarryError, StarryResult};

pub(crate) struct Pages(OwnedPages);

impl Pages {
    pub fn new(count: usize) -> StarryResult<Self> {
        let count = NonZeroUsize::new(count).ok_or(StarryError::InvalidInput)?;
        let mut pages = global_allocator()
            .allocate_pages(PageRequest::contiguous(count, UsageKind::Global))
            .map_err(|_| StarryError::NoMemory)?;
        pages.zero();
        Ok(Self(pages))
    }

    fn segment(&self) -> PageSegment {
        self.0
            .contiguous_segment()
            .expect("contiguous page request")
    }

    pub(crate) fn base(&self) -> PhysAddr {
        self.segment().physical_start
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.segment().virtual_start.as_ptr()
    }
}

// SAFETY: the page allocator returns nonempty, aligned, contiguous, zeroed
// storage in the permanent WB mapping. The unique owner releases it on drop.
unsafe impl StateMemory for Pages {
    fn virtual_address(&self) -> NonNull<u8> {
        NonNull::new(self.as_ptr().cast_mut()).expect("allocated direct-map page")
    }

    fn byte_len(&self) -> usize {
        self.0.requested_pages() * PAGE
    }
}

// SAFETY: OwnedPages owns the entire contiguous range. The direct mapping
// stays valid through unbind and the VMXON lease is retired after VMXOFF.
unsafe impl ControlMemory for Pages {
    fn physical_address(&self) -> PhysAddr {
        self.base()
    }
}
