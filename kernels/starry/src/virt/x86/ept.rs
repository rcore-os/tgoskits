//! Adapter for MM-authorized 4 KiB grants. The EPT format and root owner
//! come from axaddrspace, not from a private KVM page-table implementation.

use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddr};
use ax_mm::paging::PagingAllocator;
use ax_plat::mem::phys_to_virt;
use axaddrspace::{
    AddrSpaceError, AddrSpaceResult, EptPageTableMetadata, MappingFlags, NestedPageTableOps,
    PageSize,
};
use axvm_types::GuestPhysAddr;
use page_table_generic::PageTable;

use crate::{StarryError, StarryResult, virt::GuestTable};

pub(super) struct Ept(PageTable<EptPageTableMetadata, PagingAllocator>);

// SAFETY: this fresh, inactive four-level table uses strict GPA checks.
// Its only mappings are 4 KiB leases held by Stage2Root. Unmap never has
// to split a huge leaf, free a guest frame, or call back into the user MM.
unsafe impl GuestTable for Ept {
    fn empty() -> StarryResult<Self> {
        PageTable::new(PagingAllocator)
            .map(Self)
            .map_err(|_| StarryError::NoMemory)
    }
}

fn address(gpa: GuestPhysAddr) -> VirtAddr {
    VirtAddr::from_usize(gpa.as_usize())
}

impl NestedPageTableOps for Ept {
    fn root_paddr(&self) -> PhysAddr {
        self.0.root_paddr()
    }
    fn levels(&self) -> usize {
        4
    }
    // Guest frames must be borrowed from MM. Only intermediate tables
    // allocate frames, via the page table's own PagingAllocator.
    fn alloc_frame(&self) -> Option<PhysAddr> {
        None
    }
    fn dealloc_frame(&self, _: PhysAddr) {
        unreachable!("EPT never allocates guest RAM")
    }
    fn phys_to_virt(&self, p: PhysAddr) -> VirtAddr {
        phys_to_virt(p)
    }
    fn map(
        &mut self,
        guest: GuestPhysAddr,
        frame: PhysAddr,
        size: PageSize,
        flags: MappingFlags,
    ) -> AddrSpaceResult {
        if size != PageSize::Size4K {
            return Err(AddrSpaceError::MappingState);
        }
        self.0
            .map_page(address(guest), frame, PAGE, flags)
            .map_err(|_| AddrSpaceError::MappingState)
    }
    fn map_linear(
        &mut self,
        guest: GuestPhysAddr,
        frame: PhysAddr,
        len: usize,
        flags: MappingFlags,
        _: bool,
    ) -> AddrSpaceResult {
        self.0
            .map_linear_pages(address(guest), frame, len, flags, false)
            .map_err(|_| AddrSpaceError::MappingState)
    }
    fn unmap(
        &mut self,
        guest: GuestPhysAddr,
    ) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        let (p, flags, _) = self
            .0
            .unmap_page(address(guest))
            .map_err(|_| AddrSpaceError::Unmapped { address: guest })?;
        Ok((p, flags, PageSize::Size4K))
    }
    fn unmap_region(&mut self, guest: GuestPhysAddr, len: usize) -> AddrSpaceResult {
        self.0
            .unmap(address(guest), len)
            .map_err(|_| AddrSpaceError::MappingState)
    }
    fn remap(&mut self, guest: GuestPhysAddr, frame: PhysAddr, flags: MappingFlags) -> bool {
        self.0.remap_page(address(guest), frame, flags).is_ok()
    }
    fn protect_region(&mut self, guest: GuestPhysAddr, len: usize, flags: MappingFlags) -> bool {
        let start = guest.as_usize();
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        (start | len).is_multiple_of(PAGE)
            && (start..end).step_by(PAGE).all(|page| {
                self.0
                    .protect_page(VirtAddr::from_usize(page), flags)
                    .is_ok()
            })
    }
    fn query(&self, guest: GuestPhysAddr) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        let (frame, flags, _) = self
            .0
            .query(address(guest))
            .map_err(|_| AddrSpaceError::Unmapped { address: guest })?;
        Ok((frame, flags, PageSize::Size4K))
    }
}
