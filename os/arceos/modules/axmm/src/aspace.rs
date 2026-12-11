use core::{fmt, ptr::NonNull};

#[cfg(feature = "copy")]
use ax_hal::paging::PagingError;
use ax_hal::{
    mem::phys_to_virt,
    paging::{MappingFlags, PageTable, PagingAllocator},
    trap::PageFaultFlags,
};
use ax_memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr, VirtAddrRange, is_aligned_4k,
};
use ax_memory_set::{MemoryArea, MemorySet};

use crate::{
    MmError, MmResult,
    backend::{
        Backend, KernelVirtualAllocationBackend, KernelVirtualAllocationId,
        KernelVirtualAllocationState, alloc::kernel_virtual_mapped_range,
    },
    tlb::{TlbGather, TlbQuarantine},
};

#[derive(Clone, Copy)]
enum LinearMappingKind {
    Mutable,
    /// Immutable boot direct mapping.
    ///
    /// `max_leaf_size` bounds the block descriptors this area may install;
    /// `None` keeps the architecture's block level as the only bound.
    Boot {
        max_leaf_size: Option<usize>,
    },
}

fn dma_alias_search_start(address_space_base: VirtAddr) -> VirtAddr {
    VirtAddr::from_usize(address_space_base.as_usize().max(PAGE_SIZE_4K))
}

/// Leaf attributes the kernel direct map installs for allocatable RAM.
const DIRECT_MAP_WRITE_BACK_FLAGS: MappingFlags = MappingFlags::READ.union(MappingFlags::WRITE);

/// Constant the kernel direct map adds to a physical address.
fn direct_map_pa_to_va_delta() -> usize {
    phys_to_virt(PhysAddr::from_usize(0)).as_usize()
}

/// Physical interval one linear area maps.
///
/// Returns `None` for a backend that materializes its frames on demand, whose
/// physical ranges are therefore not part of the area metadata.
fn linear_physical_interval(area: &MemoryArea<Backend>) -> Option<(i128, i128)> {
    let (Backend::Linear { pa_to_va_delta } | Backend::BootLinear { pa_to_va_delta, .. }) =
        area.backend()
    else {
        return None;
    };
    Some((
        area.start().as_usize() as i128 - *pa_to_va_delta,
        area.end().as_usize() as i128 - *pa_to_va_delta,
    ))
}

/// The virtual memory address space.
pub struct AddrSpace {
    va_range: VirtAddrRange,
    areas: MemorySet<Backend>,
    pt: PageTable,
    tlb_quarantine: TlbQuarantine,
}

/// Borrowed capability for installing a bounded set of root page-table
/// entries into another page table.
///
/// The source table remains private to [`AddrSpace`]. Consumers can perform
/// only the root-entry sharing operation and cannot issue arbitrary queries or
/// mutations through this value.
#[cfg(feature = "copy")]
pub struct RootEntryShare<'a> {
    source: &'a PageTable,
    range: VirtAddrRange,
}

#[cfg(feature = "copy")]
impl RootEntryShare<'_> {
    /// Installs the shared root entries into `target`.
    ///
    /// # Safety
    ///
    /// The source address space must outlive `target`, and `target` must never
    /// modify or unmap the shared range.
    pub unsafe fn install_into(self, target: &mut PageTable) -> Result<(), PagingError> {
        unsafe { target.share_root_entries_from(self.source, self.range.start, self.range.size()) }
    }
}

impl AddrSpace {
    /// Returns the address space base.
    pub const fn base(&self) -> VirtAddr {
        self.va_range.start
    }

    /// Returns the address space end.
    pub const fn end(&self) -> VirtAddr {
        self.va_range.end
    }

    /// Returns the address space size.
    pub fn size(&self) -> usize {
        self.va_range.size()
    }

    /// Borrows the bounded root-entry sharing capability for this address
    /// space without exposing its page table.
    #[cfg(feature = "copy")]
    pub const fn root_entry_share(&self) -> RootEntryShare<'_> {
        RootEntryShare {
            source: &self.pt,
            range: self.va_range,
        }
    }

    /// Returns the flags of one materialized kernel mapping without exposing
    /// page-table traversal to intent-level callers.
    pub fn mapping_flags(&self, vaddr: VirtAddr) -> MmResult<MappingFlags> {
        self.pt
            .query(vaddr)
            .map(|(_, flags, _)| flags)
            .map_err(|_| MmError::BadAddress)
    }

    /// Returns the physical address one materialized mapping translates to.
    pub fn translate(&self, vaddr: VirtAddr) -> MmResult<PhysAddr> {
        self.pt
            .query(vaddr)
            .map(|(paddr, ..)| paddr)
            .map_err(|_| MmError::BadAddress)
    }

    /// Returns flags and leaf size without exposing page-table ownership.
    pub fn mapping_attributes(&self, vaddr: VirtAddr) -> MmResult<(MappingFlags, usize)> {
        self.pt
            .query(vaddr)
            .map(|(_, flags, size)| (flags, size))
            .map_err(|_| MmError::BadAddress)
    }

    pub(crate) fn visit_table_frames<E>(
        &self,
        visit: impl FnMut(PhysAddr, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        self.pt.visit_table_frames(visit)
    }

    pub(crate) const fn page_table_mut(&mut self) -> &mut PageTable {
        &mut self.pt
    }

    /// Returns the root physical address of the inner page table.
    pub(crate) const fn page_table_root(&self) -> PhysAddr {
        self.pt.root_paddr()
    }

    /// Checks if the address space contains the given address range.
    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        self.va_range
            .contains_range(VirtAddrRange::from_start_size(start, size))
    }

    /// Checks that one physical run is a whole kernel direct-map range whose
    /// leaf attributes can be switched without changing what it translates to.
    ///
    /// Every base page must be mapped by the direct map's own linear area at the
    /// address the platform translates that page to, and carry only the
    /// write-back Normal attributes the direct map installs for allocatable RAM.
    /// A run that another linear kernel area also maps is refused: that alias
    /// would keep answering accesses with the old attributes, and an attribute
    /// replacement cannot revoke a translation it does not replace.
    pub(crate) fn verify_direct_map_run(
        &self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
    ) -> MmResult {
        if size == 0
            || !start_vaddr.is_aligned_4k()
            || !start_paddr.is_aligned_4k()
            || !is_aligned_4k(size)
        {
            return Err(MmError::InvalidInput("direct-map run is not page aligned"));
        }
        let end = start_vaddr
            .as_usize()
            .checked_add(size)
            .ok_or(MmError::InvalidInput("direct-map run overflows"))?;
        if !self.contains_range(start_vaddr, size) {
            return Err(MmError::InvalidInput(
                "direct-map run is outside the kernel address space",
            ));
        }

        let delta = direct_map_pa_to_va_delta();
        let Some(expected_start_paddr) = start_vaddr.as_usize().checked_sub(delta) else {
            return Err(MmError::BadState(
                "direct-map run is outside the direct-map window",
            ));
        };
        if start_paddr.as_usize() != expected_start_paddr {
            return Err(MmError::InvalidInput(
                "direct-map run is not linear in the kernel direct map",
            ));
        }

        let direct_area = self
            .areas
            .find(start_vaddr)
            .ok_or(MmError::BadState("direct-map run is not mapped"))?;
        match direct_area.backend() {
            Backend::Linear { pa_to_va_delta } | Backend::BootLinear { pa_to_va_delta, .. }
                if *pa_to_va_delta == delta as i128 => {}
            _ => {
                return Err(MmError::BadState(
                    "direct-map run is not one kernel linear mapping",
                ));
            }
        }
        if direct_area.end().as_usize() < end {
            return Err(MmError::BadState(
                "direct-map run crosses the end of its linear mapping",
            ));
        }

        let mut cursor = start_vaddr.as_usize();
        while cursor < end {
            let vaddr = VirtAddr::from_usize(cursor);
            let (paddr, flags, _) = self
                .pt
                .query(vaddr)
                .map_err(|_| MmError::BadState("direct-map run is not mapped"))?;
            if Some(paddr.as_usize()) != cursor.checked_sub(delta) {
                return Err(MmError::BadState(
                    "direct-map run does not translate like the kernel linear map",
                ));
            }
            if flags != DIRECT_MAP_WRITE_BACK_FLAGS {
                return Err(MmError::BadState(
                    "direct-map leaf is not Normal write-back memory",
                ));
            }
            cursor += PAGE_SIZE_4K;
        }

        let run_start = start_paddr.as_usize() as i128;
        let run_end = run_start + size as i128;
        for area in self.areas.iter() {
            if core::ptr::eq(area, direct_area) {
                continue;
            }
            // A lazily populated area reveals its frames only when a fault
            // installs them, so the metadata cannot rule out an alias there;
            // proving that case stays with the caller of the attribute switch.
            let Some((alias_start, alias_end)) = linear_physical_interval(area) else {
                continue;
            };
            if alias_start < run_end && alias_end > run_start {
                return Err(MmError::BadState(
                    "another kernel linear mapping aliases the direct-map run",
                ));
            }
        }
        Ok(())
    }

    /// Creates a new empty address space.
    pub(crate) fn new_empty(base: VirtAddr, size: usize) -> MmResult<Self> {
        Ok(Self {
            va_range: VirtAddrRange::from_start_size(base, size),
            areas: MemorySet::new(),
            pt: PageTable::new(PagingAllocator).map_err(|_| MmError::NoMemory)?,
            tlb_quarantine: TlbQuarantine::new(),
        })
    }

    fn retry_tlb_quarantine(&mut self) -> MmResult {
        self.tlb_quarantine.retry().map_err(MmError::TlbShootdown)
    }

    fn finish_tlb_mutation<R>(
        &mut self,
        gather: TlbGather,
        operation_result: MmResult<R>,
    ) -> MmResult<R> {
        crate::tlb::resolve_published_mutation(
            operation_result,
            self.tlb_quarantine
                .commit(gather)
                .map_err(MmError::TlbShootdown),
        )
    }

    fn finish_confirmed_tlb_mutation<R>(
        &mut self,
        gather: TlbGather,
        operation_result: MmResult<R>,
    ) -> MmResult<R> {
        crate::tlb::resolve_confirmed_mutation(
            operation_result,
            self.tlb_quarantine
                .commit(gather)
                .map_err(MmError::TlbShootdown),
        )
    }

    /// Retries every resource release quarantined by an earlier shootdown.
    pub fn retry_quarantined_tlb_reclaims(&mut self) -> MmResult {
        self.retry_tlb_quarantine()
    }

    #[cfg(feature = "copy")]
    /// Shares page table mappings from another address space.
    ///
    /// It shares root page table entries rather than the memory regions,
    /// usually used to expose kernel mappings in a user address space.
    ///
    /// Returns an error if the two address spaces overlap.
    ///
    /// # Safety
    ///
    /// `other` must outlive `self`, and `self` must not modify or unmap the
    /// shared virtual-address range.
    pub unsafe fn share_mappings_from(&mut self, other: &AddrSpace) -> MmResult {
        if self.va_range.overlaps(other.va_range) {
            return Err(MmError::InvalidInput("address spaces overlap"));
        }
        unsafe {
            self.pt
                .share_root_entries_from(&other.pt, other.base(), other.size())
        }
        .map_err(|_| MmError::BadState("failed to share page-table root entries"))?;
        Ok(())
    }

    /// Finds a free area that can accommodate the given size.
    ///
    /// The search starts from the given hint address, and the area should be within the given limit range.
    ///
    /// Returns the start address of the free area. Returns None if no such area is found.
    pub fn find_free_area(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
    ) -> Option<VirtAddr> {
        self.find_free_area_aligned(hint, size, limit, PAGE_SIZE_4K)
    }

    /// Finds a range whose start and size satisfy the requested alignment.
    pub(crate) fn find_free_area_aligned(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        alignment: usize,
    ) -> Option<VirtAddr> {
        self.areas.find_free_area(hint, size, limit, alignment)
    }

    /// Add a new linear mapping.
    ///
    /// See [`Backend`] for more details about the mapping backends.
    ///
    /// The `flags` parameter indicates the mapping permissions and attributes.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    fn map_linear_with_overlap(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
        unmap_overlap: bool,
        kind: LinearMappingKind,
    ) -> MmResult {
        self.retry_tlb_quarantine()?;
        if !self.contains_range(start_vaddr, size) {
            return Err(MmError::InvalidInput(
                "mapping range is outside address space",
            ));
        }
        if !start_vaddr.is_aligned_4k() || !start_paddr.is_aligned_4k() || !is_aligned_4k(size) {
            return Err(MmError::InvalidInput("mapping range is not page aligned"));
        }

        if unmap_overlap
            && self
                .areas
                .overlaps(VirtAddrRange::from_start_size(start_vaddr, size))
        {
            // Complete invalidation before installing a replacement into the
            // same VA, so no CPU can use a stale translation after reuse.
            self.unmap(start_vaddr, size)?;
            self.retry_tlb_quarantine()?;
        }

        let backend = match kind {
            LinearMappingKind::Mutable => Backend::new_linear(start_vaddr, start_paddr),
            LinearMappingKind::Boot { max_leaf_size } => {
                Backend::new_boot_linear(start_vaddr, start_paddr, max_leaf_size)
            }
        };
        let area = MemoryArea::new(start_vaddr, size, flags, backend);
        let mut gather = TlbGather::new();
        let mapping = self
            .areas
            .map(area, &mut gather, &mut self.pt, false)
            .map_err(Into::into);
        // A fresh VA has no translation to invalidate. Only a failed backend
        // map can populate this gather by rolling published PTEs back.
        self.finish_tlb_mutation(gather, mapping)
    }

    pub(crate) fn map_boot_linear(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
        max_leaf_size: Option<usize>,
    ) -> MmResult {
        self.map_linear_with_overlap(
            start_vaddr,
            start_paddr,
            size,
            flags,
            false,
            LinearMappingKind::Boot { max_leaf_size },
        )
    }

    pub fn map_linear(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> MmResult {
        self.map_linear_with_overlap(
            start_vaddr,
            start_paddr,
            size,
            flags,
            false,
            LinearMappingKind::Mutable,
        )
    }

    /// Maps a physical page list into one contiguous virtual range.
    ///
    /// All page-sized areas are committed through one TLB gather. If a later
    /// page cannot be mapped, the published prefix is removed before the
    /// original error is returned.
    pub fn map_linear_pages(
        &mut self,
        start: VirtAddr,
        pages: &[PhysAddr],
        flags: MappingFlags,
    ) -> MmResult {
        self.retry_tlb_quarantine()?;
        let size = pages
            .len()
            .checked_mul(PAGE_SIZE_4K)
            .filter(|size| *size != 0)
            .ok_or(MmError::InvalidInput(
                "physical page list is empty or overflows",
            ))?;
        if !self.contains_range(start, size) || !start.is_aligned_4k() {
            return Err(MmError::InvalidInput("page-list mapping range is invalid"));
        }
        if pages.iter().any(|page| !page.is_aligned_4k()) {
            return Err(MmError::InvalidInput(
                "physical page list contains an unaligned frame",
            ));
        }

        let mut gather = TlbGather::new();
        let mut mapped_size = 0usize;
        let mapping = (|| {
            for page in pages {
                let vaddr = start + mapped_size;
                let area = MemoryArea::new(
                    vaddr,
                    PAGE_SIZE_4K,
                    flags,
                    Backend::new_linear(vaddr, *page),
                );
                self.areas
                    .map(area, &mut gather, &mut self.pt, false)
                    .map_err(MmError::from)?;
                mapped_size += PAGE_SIZE_4K;
            }
            Ok(())
        })();
        let mapping = match mapping {
            Ok(()) => Ok(()),
            Err(mapping_error) if mapped_size == 0 => Err(mapping_error),
            Err(mapping_error) => {
                match self
                    .areas
                    .unmap(start, mapped_size, &mut gather, &mut self.pt)
                {
                    Ok(()) => Err(mapping_error),
                    Err(rollback_error) => {
                        error!(
                            "page-list mapping rollback failed: start={start:?}, \
                             mapped_size={mapped_size:#x}, mapping_error={mapping_error}, \
                             rollback_error={rollback_error:?}"
                        );
                        Err(MmError::BadState(
                            "failed to roll back a partial page-list mapping",
                        ))
                    }
                }
            }
        };
        // LoongArch may already cache an invalid half of a valid TLB pair.
        // Publish fresh leaves before users of the new kernel alias run.
        #[cfg(target_arch = "loongarch64")]
        if mapping.is_ok() {
            gather.invalidate(start, size);
        }
        self.finish_tlb_mutation(gather, mapping)
    }

    /// Maps contiguous pages through a new uncached kernel alias.
    ///
    /// The existing direct mapping is deliberately left unchanged. The caller
    /// owns the returned alias and must remove it with
    /// [`Self::unmap_dma_coherent_alias`] before releasing the physical pages.
    pub fn map_dma_coherent_alias(
        &mut self,
        start_paddr: PhysAddr,
        size: usize,
    ) -> MmResult<NonNull<u8>> {
        if !start_paddr.is_aligned_4k() || !is_aligned_4k(size) || size == 0 {
            return Err(MmError::InvalidInput(
                "DMA coherent range is not page aligned",
            ));
        }
        start_paddr
            .as_usize()
            .checked_add(size)
            .ok_or(MmError::InvalidInput("DMA coherent range overflows"))?;

        let range = VirtAddrRange::new(self.base(), self.end());
        let search_start = dma_alias_search_start(self.base());
        let alias = self
            .find_free_area(search_start, size, range)
            .ok_or(MmError::NoMemory)?;
        let alias_ptr = NonNull::new(alias.as_mut_ptr()).ok_or(MmError::BadState(
            "DMA alias allocator returned the null page",
        ))?;
        self.map_linear(
            alias,
            start_paddr,
            size,
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::UNCACHED,
        )?;
        Ok(alias_ptr)
    }

    /// Removes a DMA-coherent alias without releasing its physical pages.
    pub fn unmap_dma_coherent_alias(&mut self, alias: NonNull<u8>, size: usize) -> MmResult {
        let start = VirtAddr::from_usize(alias.as_ptr() as usize);
        self.retry_tlb_quarantine()?;
        if !self.contains_range(start, size) {
            return Err(MmError::InvalidInput(
                "DMA alias range is outside address space",
            ));
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return Err(MmError::InvalidInput("DMA alias range is not page aligned"));
        }

        let mut gather = TlbGather::new();
        let operation = self
            .areas
            .unmap(start, size, &mut gather, &mut self.pt)
            .map_err(Into::into);
        self.finish_confirmed_tlb_mutation(gather, operation)
    }

    /// Add or replace a linear mapping.
    ///
    /// This is intended for idempotent kernel MMIO mappings where multiple
    /// device-tree resources may describe overlapping syscon windows.
    pub fn map_linear_overwrite(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> MmResult {
        self.map_linear_with_overlap(
            start_vaddr,
            start_paddr,
            size,
            flags,
            true,
            LinearMappingKind::Mutable,
        )
    }

    /// Add a new allocation mapping.
    ///
    /// See [`Backend`] for more details about the mapping backends.
    ///
    /// The `flags` parameter indicates the mapping permissions and attributes.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn map_alloc(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        populate: bool,
    ) -> MmResult {
        self.retry_tlb_quarantine()?;
        if !self.contains_range(start, size) {
            return Err(MmError::InvalidInput(
                "mapping range is outside address space",
            ));
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return Err(MmError::InvalidInput("mapping range is not page aligned"));
        }

        let area = MemoryArea::new(start, size, flags, Backend::new_alloc(populate));
        let mut gather = TlbGather::new();
        let mapping = self
            .areas
            .map(area, &mut gather, &mut self.pt, false)
            .map_err(Into::into);
        // Successful fresh mappings cannot race an old translation: reuse is
        // admitted only after the prior unmap transaction completes. A failed
        // populate may instead leave rollback frames in the gather.
        self.finish_tlb_mutation(gather, mapping)
    }

    pub(crate) fn reserve_kernel_virtual_allocation(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        allocation: &KernelVirtualAllocationBackend,
    ) -> MmResult {
        if !self.contains_range(start, size) || !start.is_aligned_4k() || !is_aligned_4k(size) {
            return Err(MmError::InvalidInput("invalid kernel virtual reservation"));
        }
        let (_, mapped_size) =
            kernel_virtual_mapped_range(start, size, allocation.leading_guard_pages()).ok_or(
                MmError::InvalidInput("kernel virtual reservation has no usable pages"),
            )?;
        if mapped_size / PAGE_SIZE_4K != allocation.frame_count() {
            return Err(MmError::InvalidInput(
                "kernel virtual reservation frame count differs",
            ));
        }
        // Reserve the VA and its frame owner before installing any PTE. The
        // caller retains a second owner across insertion failure and arms a
        // retire token before the fallible, lock-external page-table prepare.
        self.areas
            .insert_prepared_area(MemoryArea::new(
                start,
                size,
                flags,
                Backend::KernelVirtualAllocation(allocation.clone()),
            ))
            .map_err(Into::into)
    }

    pub(crate) fn exact_kernel_virtual_allocation(
        &self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
    ) -> MmResult<KernelVirtualAllocationBackend> {
        let area = self
            .areas
            .find(start)
            .filter(|area| area.start() == start && area.size() == size)
            .ok_or(MmError::BadAddress)?;
        let allocation = area
            .backend()
            .kernel_virtual_allocation()
            .filter(|allocation| allocation.id() == id)
            .ok_or(MmError::BadAddress)?;
        Ok(allocation.clone())
    }

    pub(crate) fn mark_kernel_virtual_retiring(
        &mut self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
    ) -> MmResult {
        let allocation = self.exact_kernel_virtual_allocation(id, start, size)?;
        if allocation.state() == KernelVirtualAllocationState::Live {
            self.areas.replace_exact_backend(
                start,
                size,
                Backend::KernelVirtualAllocation(
                    allocation.with_state(KernelVirtualAllocationState::Retiring),
                ),
            )?;
        }
        Ok(())
    }

    pub(crate) fn prepare_kernel_virtual_release(
        &mut self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
    ) -> MmResult<VirtAddrRange> {
        let allocation = self.exact_kernel_virtual_allocation(id, start, size)?;
        let (mapped_start, mapped_size) =
            kernel_virtual_mapped_range(start, size, allocation.leading_guard_pages()).ok_or(
                MmError::BadState("kernel virtual allocation range is invalid"),
            )?;

        match allocation.state() {
            KernelVirtualAllocationState::Live => {
                return Err(MmError::BadState(
                    "kernel virtual allocation was not marked retiring",
                ));
            }
            KernelVirtualAllocationState::Retiring => {
                let previous = self.areas.replace_exact_backend(
                    start,
                    size,
                    Backend::KernelVirtualAllocation(
                        allocation.with_state(KernelVirtualAllocationState::Quarantined),
                    ),
                )?;
                debug_assert_eq!(
                    previous
                        .kernel_virtual_allocation()
                        .map(KernelVirtualAllocationBackend::id),
                    Some(id)
                );
            }
            KernelVirtualAllocationState::Quarantined => {}
        }

        // Clear only matching leaves and retain directory pages for reuse,
        // as Linux vunmap_pte_range does. This also accepts the holes left by
        // a failed allocation. The metadata still owns every data frame until
        // the later shootdown acknowledges the entire usable range.
        if !Backend::KernelVirtualAllocation(allocation).unmap_kernel_virtual_allocation(
            start,
            size,
            &mut self.pt,
        ) {
            return Err(MmError::BadState("failed to detach kernel virtual leaves"));
        }
        Ok(VirtAddrRange::from_start_size(mapped_start, mapped_size))
    }

    pub(crate) fn retire_kernel_virtual_allocation(
        &mut self,
        id: KernelVirtualAllocationId,
        start: VirtAddr,
        size: usize,
    ) -> MmResult<MemoryArea<Backend>> {
        let allocation = self.exact_kernel_virtual_allocation(id, start, size)?;
        if allocation.state() != KernelVirtualAllocationState::Quarantined {
            return Err(MmError::BadState(
                "kernel virtual allocation was not quarantined",
            ));
        }
        let mut gather = TlbGather::new();
        self.areas
            .unmap_exact(start, size, &mut gather, &mut self.pt)
            .map_err(Into::into)
    }

    pub(crate) fn next_kernel_virtual_retire_after(
        &self,
        after: Option<VirtAddr>,
    ) -> Option<(KernelVirtualAllocationId, VirtAddr, usize)> {
        self.areas.iter().find_map(|area| {
            if after.is_some_and(|cursor| area.start() <= cursor) {
                return None;
            }
            let allocation = area.backend().kernel_virtual_allocation()?;
            matches!(
                allocation.state(),
                KernelVirtualAllocationState::Retiring | KernelVirtualAllocationState::Quarantined
            )
            .then_some((allocation.id(), area.start(), area.size()))
        })
    }

    /// Removes mappings within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn unmap(&mut self, start: VirtAddr, size: usize) -> MmResult {
        self.retry_tlb_quarantine()?;
        if !self.contains_range(start, size) {
            return Err(MmError::InvalidInput(
                "unmap range is outside address space",
            ));
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return Err(MmError::InvalidInput("unmap range is not page aligned"));
        }

        let mut gather = TlbGather::new();
        let operation = self
            .areas
            .unmap(start, size, &mut gather, &mut self.pt)
            .map_err(Into::into);
        self.finish_tlb_mutation(gather, operation)
    }

    /// To process data in this area with the given function.
    ///
    /// Now it supports reading and writing data in the given interval.
    fn process_area_data<F>(&self, start: VirtAddr, size: usize, mut f: F) -> MmResult
    where
        F: FnMut(VirtAddr, usize, usize),
    {
        if !self.contains_range(start, size) {
            return Err(MmError::InvalidInput(
                "access range is outside address space",
            ));
        }
        let mut cnt = 0;
        // If start is aligned to 4K, start_align_down will be equal to start_align_up.
        let end_align_up = (start + size).align_up_4k();
        for vaddr in PageIter4K::new(start.align_down_4k(), end_align_up)
            .expect("Failed to create page iterator")
        {
            let (mut paddr, ..) = self.pt.query(vaddr).map_err(|_| MmError::BadAddress)?;

            let mut copy_size = (size - cnt).min(PAGE_SIZE_4K);

            if copy_size == 0 {
                break;
            }
            if vaddr == start.align_down_4k() && start.align_offset_4k() != 0 {
                let align_offset = start.align_offset_4k();
                copy_size = copy_size.min(PAGE_SIZE_4K - align_offset);
                paddr += align_offset;
            }
            f(phys_to_virt(paddr), cnt, copy_size);
            cnt += copy_size;
        }
        Ok(())
    }

    /// To read data from the address space.
    ///
    /// # Arguments
    ///
    /// * `start` - The start virtual address to read.
    /// * `buf` - The buffer to store the data.
    pub fn read(&self, start: VirtAddr, buf: &mut [u8]) -> MmResult {
        self.process_area_data(start, buf.len(), |src, offset, read_size| unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), buf.as_mut_ptr().add(offset), read_size);
        })
    }

    /// To write data to the address space.
    ///
    /// # Arguments
    ///
    /// * `start_vaddr` - The start virtual address to write.
    /// * `buf` - The buffer to write to the address space.
    pub fn write(&self, start: VirtAddr, buf: &[u8]) -> MmResult {
        self.process_area_data(start, buf.len(), |dst, offset, write_size| unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr().add(offset), dst.as_mut_ptr(), write_size);
        })
    }

    /// Updates mapping within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn protect(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> MmResult {
        self.retry_tlb_quarantine()?;
        if !self.contains_range(start, size) {
            return Err(MmError::InvalidInput(
                "protect range is outside address space",
            ));
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return Err(MmError::InvalidInput("protect range is not page aligned"));
        }

        let mut gather = TlbGather::new();
        let operation = self
            .areas
            .protect(start, size, |_| Some(flags), &mut gather, &mut self.pt)
            .map_err(Into::into);
        self.finish_tlb_mutation(gather, operation)
    }

    /// Removes all mappings in the address space.
    pub fn clear(&mut self) -> MmResult {
        self.retry_tlb_quarantine()?;
        let mut gather = TlbGather::new();
        let operation = self
            .areas
            .clear(&mut gather, &mut self.pt)
            .map_err(Into::into);
        self.finish_tlb_mutation(gather, operation)
    }

    /// Checks whether an access to the specified memory region is valid.
    ///
    /// Returns `true` if the memory region given by `range` is all mapped and
    /// has proper permission flags (i.e. containing `access_flags`).
    pub fn can_access_range(
        &self,
        start: VirtAddr,
        size: usize,
        access_flags: MappingFlags,
    ) -> bool {
        let mut range = VirtAddrRange::from_start_size(start, size);
        for area in self.areas.iter() {
            if area.end() <= range.start {
                continue;
            }
            if area.start() > range.start {
                return false;
            }

            // This area overlaps with the memory region
            if !area.flags().contains(access_flags) {
                return false;
            }

            range.start = area.end();
            if range.is_empty() {
                return true;
            }
        }

        false
    }

    /// Handles a page fault at the given address.
    ///
    /// `access_flags` indicates the access type that caused the page fault.
    ///
    /// Returns `true` if the page fault is handled successfully (not a real
    /// fault).
    pub fn handle_page_fault(&mut self, vaddr: VirtAddr, access_flags: PageFaultFlags) -> bool {
        if self.retry_tlb_quarantine().is_err() {
            return false;
        }
        if !self.va_range.contains(vaddr) {
            return false;
        }
        let access_flags = MappingFlags::from(access_flags);
        if let Some(area) = self.areas.find(vaddr) {
            let orig_flags = area.flags();
            if orig_flags.contains(access_flags) {
                let mut gather = TlbGather::new();
                let handled =
                    area.backend()
                        .handle_page_fault(vaddr, orig_flags, &mut gather, &mut self.pt);
                let handled = self
                    .finish_tlb_mutation(gather, Ok(handled))
                    .expect("page-fault TLB completion preserves the operation result");
                if !handled {
                    return false;
                }
                ax_cpu::mmu::update_mmu_cache(vaddr);
                return true;
            }
        }
        false
    }
}

impl fmt::Debug for AddrSpace {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("AddrSpace")
            .field("va_range", &self.va_range)
            .field("page_table_root", &self.pt.root_paddr())
            .field("areas", &self.areas)
            .finish()
    }
}

impl Drop for AddrSpace {
    fn drop(&mut self) {
        if let Err(error) = self.clear() {
            error!(
                "address-space teardown retained quarantined TLB resources: root={:#x}, \
                 pending={}, failures={}, last_error={:?}, error={error}",
                self.page_table_root(),
                self.tlb_quarantine.pending_count(),
                self.tlb_quarantine.failures(),
                self.tlb_quarantine.last_error(),
            );
            panic!("address-space teardown cannot release an unconfirmed page-table owner");
        }
        if let Err(error) = self.retry_tlb_quarantine() {
            error!(
                "address-space teardown could not confirm its final TLB gather: root={:#x}, \
                 pending={}, failures={}, last_error={:?}, error={error}",
                self.page_table_root(),
                self.tlb_quarantine.pending_count(),
                self.tlb_quarantine.failures(),
                self.tlb_quarantine.last_error(),
            );
            panic!("address-space teardown cannot release its final quarantined owner");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_alias_search_reserves_the_null_page() {
        assert_eq!(
            dma_alias_search_start(VirtAddr::from_usize(0)),
            VirtAddr::from_usize(PAGE_SIZE_4K)
        );

        let high_base = VirtAddr::from_usize(0xffff_0000_0000_0000);
        assert_eq!(dma_alias_search_start(high_base), high_base);
    }

    #[test]
    fn linear_physical_interval_follows_each_area_delta() {
        let linear = MemoryArea::new(
            VirtAddr::from_usize(0xffff_8000_0000_0000),
            PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::WRITE,
            Backend::new_linear(
                VirtAddr::from_usize(0xffff_8000_0000_0000),
                PhysAddr::from_usize(0x4000_0000),
            ),
        );
        assert_eq!(
            linear_physical_interval(&linear),
            Some((0x4000_0000, 0x4000_0000 + PAGE_SIZE_4K as i128)),
        );

        let populated = MemoryArea::new(
            VirtAddr::from_usize(0x8000),
            PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::WRITE,
            Backend::new_alloc(true),
        );
        assert_eq!(linear_physical_interval(&populated), None);
    }
}
