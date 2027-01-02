//! Shared 4 KiB second-stage page-table adapter for MM-authorized RAM grants.
//! Descriptor encoding and root ownership come from `axaddrspace`.

use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddr};
use ax_mm::paging::PagingAllocator;
use ax_plat::mem::phys_to_virt;
use axaddrspace::{AddrSpaceError, AddrSpaceResult, MappingFlags, NestedPageTableOps, PageSize};
use axvm_types::GuestPhysAddr;
use page_table_generic::{PageTable, PageTableEntry, TableMeta};

use crate::{Errno, StarryError, StarryResult};

/// Exclusive guest physical-address upper bound of a 4-level x86 nested table.
pub(super) const FOUR_LEVEL_GPA_LIMIT: usize = 1usize << 48;

/// Bounded 4-level second-stage page table using `PagingAllocator` for
/// intermediate directories and MM-borrowed 4 KiB leaves for guest RAM.
pub(super) struct NestedPageTable<M>
where
    M: TableMeta,
    M::P: PageTableEntry<PteConfig = MappingFlags>,
{
    gpa_limit: usize,
    inner: PageTable<M, PagingAllocator>,
}

impl<M> NestedPageTable<M>
where
    M: TableMeta,
    M::P: PageTableEntry<PteConfig = MappingFlags>,
{
    pub(super) fn with_gpa_limit(gpa_limit: usize) -> StarryResult<Self> {
        if gpa_limit == 0 || !gpa_limit.is_multiple_of(PAGE) || gpa_limit > FOUR_LEVEL_GPA_LIMIT {
            return Err(Errno::EINVAL.into());
        }
        let inner = PageTable::new(PagingAllocator).map_err(|_| StarryError::NoMemory)?;
        Ok(Self { gpa_limit, inner })
    }

    fn check_gpa_range(&self, start: GuestPhysAddr, size: usize) -> AddrSpaceResult {
        let base = start.as_usize();
        let end = base
            .checked_add(size)
            .ok_or(AddrSpaceError::AddressOverflow { start: base, size })?;
        if size == 0 || end > self.gpa_limit {
            return Err(AddrSpaceError::OutOfRange {
                start,
                size,
                space_start: GuestPhysAddr::from(0),
                space_end: GuestPhysAddr::from(self.gpa_limit),
            });
        }
        Ok(())
    }
}

pub(super) fn address(gpa: GuestPhysAddr) -> VirtAddr {
    VirtAddr::from_usize(gpa.as_usize())
}

impl<M> NestedPageTableOps for NestedPageTable<M>
where
    M: TableMeta,
    M::P: PageTableEntry<PteConfig = MappingFlags>,
{
    fn root_paddr(&self) -> PhysAddr {
        self.inner.root_paddr()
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
        unreachable!("second-stage tables never allocate guest RAM")
    }

    fn phys_to_virt(&self, paddr: PhysAddr) -> VirtAddr {
        phys_to_virt(paddr)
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
        self.check_gpa_range(guest, PAGE)?;
        self.inner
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
        self.check_gpa_range(guest, len)?;
        self.inner
            .map_linear_pages(address(guest), frame, len, flags, false)
            .map_err(|_| AddrSpaceError::MappingState)
    }

    fn unmap(
        &mut self,
        guest: GuestPhysAddr,
    ) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        self.check_gpa_range(guest, PAGE)?;
        let (frame, flags, _) = self
            .inner
            .unmap_page(address(guest))
            .map_err(|_| AddrSpaceError::Unmapped { address: guest })?;
        Ok((frame, flags, PageSize::Size4K))
    }

    fn unmap_region(&mut self, guest: GuestPhysAddr, len: usize) -> AddrSpaceResult {
        self.check_gpa_range(guest, len)?;
        self.inner
            .unmap(address(guest), len)
            .map_err(|_| AddrSpaceError::MappingState)
    }

    fn remap(&mut self, guest: GuestPhysAddr, frame: PhysAddr, flags: MappingFlags) -> bool {
        self.check_gpa_range(guest, PAGE).is_ok()
            && self.inner.remap_page(address(guest), frame, flags).is_ok()
    }

    fn protect_region(&mut self, guest: GuestPhysAddr, len: usize, flags: MappingFlags) -> bool {
        let start = guest.as_usize();
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        self.check_gpa_range(guest, len).is_ok()
            && (start | len).is_multiple_of(PAGE)
            && (start..end).step_by(PAGE).all(|page| {
                self.inner
                    .protect_page(VirtAddr::from_usize(page), flags)
                    .is_ok()
            })
    }

    fn query(&self, guest: GuestPhysAddr) -> AddrSpaceResult<(PhysAddr, MappingFlags, PageSize)> {
        if guest.as_usize() >= self.gpa_limit {
            return Err(AddrSpaceError::Unmapped { address: guest });
        }
        let (frame, flags, _) = self
            .inner
            .query(address(guest))
            .map_err(|_| AddrSpaceError::Unmapped { address: guest })?;
        Ok((frame, flags, PageSize::Size4K))
    }
}
