use alloc::vec::Vec;
use core::fmt;

use ax_memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr, VirtAddrRange, is_aligned_4k,
};
use ax_memory_set::{MemoryArea, MemorySet};
use ax_plat::{arch::trap::PageFaultFlags, mem::phys_to_virt};

use crate::{
    MmError, MmResult,
    backend::{
        Backend, KernelVirtualAllocationBackend, KernelVirtualAllocationId,
        KernelVirtualAllocationState, alloc::kernel_virtual_mapped_range,
    },
    paging::{MappingFlags, PageTable, PagingAllocator, PagingError, normalized_leaf_flags},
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

/// Leaf attributes the kernel direct map installs for allocatable RAM.
pub(crate) const DIRECT_MAP_WRITE_BACK_FLAGS: MappingFlags =
    MappingFlags::READ.union(MappingFlags::WRITE);

/// Constant the kernel direct map adds to a physical address.
fn direct_map_pa_to_va_delta() -> usize {
    phys_to_virt(PhysAddr::from_usize(0)).as_usize()
}

/// Whether two half-open byte intervals share a byte.
///
/// An interval that overflows is reported as overlapping, so a malformed request
/// is refused instead of silently accepted next to a recorded range.
fn intervals_overlap(a_start: usize, a_size: usize, b_start: usize, b_size: usize) -> bool {
    match (a_start.checked_add(a_size), b_start.checked_add(b_size)) {
        (Some(a_end), Some(b_end)) => a_start < b_end && b_start < a_end,
        _ => true,
    }
}

/// State of one physical range whose kernel direct-map leaves are not
/// write-back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectMapState {
    /// The address-space lock is inside a transaction over these leaves.
    Switching,
    /// The leaves are non-cacheable and one owner holds the pages.
    NonCacheable,
    /// The host leaves were withdrawn for an exclusive external owner.
    #[cfg(target_arch = "aarch64")]
    Withdrawn,
    /// Either the attributes are unconfirmed, or the leaves are non-cacheable
    /// without a recoverable owner. The range must never be handed out again.
    Quarantined,
}

/// One physical range whose kernel direct-map leaves are not write-back.
///
/// The canonical direct-map address is recorded next to the physical range so
/// that both views can be compared: a new mapping can alias the frames through
/// an unrelated virtual address, and a virtual interval can be reused for other
/// frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectMapRecord {
    pub(crate) vaddr: VirtAddr,
    pub(crate) paddr: PhysAddr,
    pub(crate) size: usize,
    pub(crate) state: DirectMapState,
}

impl DirectMapRecord {
    pub(crate) const fn new(
        vaddr: VirtAddr,
        paddr: PhysAddr,
        size: usize,
        state: DirectMapState,
    ) -> Self {
        Self {
            vaddr,
            paddr,
            size,
            state,
        }
    }

    fn intersects(&self, vaddr: VirtAddr, size: usize, paddr: Option<PhysAddr>) -> bool {
        intervals_overlap(self.vaddr.as_usize(), self.size, vaddr.as_usize(), size)
            || paddr.is_some_and(|paddr| {
                intervals_overlap(self.paddr.as_usize(), self.size, paddr.as_usize(), size)
            })
    }
}

/// Outcome of registering one record under the address-space lock.
pub(crate) enum RecordInsertion {
    /// The record is registered at `index`. `retired` is the table this
    /// registration replaced and must be dropped after the lock is released.
    Registered {
        index: usize,
        retired: Option<Vec<DirectMapRecord>>,
    },
    /// The table has no room and cannot grow under the lock. The caller must
    /// reserve `needed` records outside the lock and retry.
    NeedCapacity { needed: usize },
    /// The range overlaps a record this address space already holds, so it may
    /// not become a second one.
    Rejected(MmError),
}

/// Physical ranges whose kernel direct-map leaves are not write-back.
///
/// Every other address space keeps this table empty, so the guard on the
/// ordinary mapping paths costs one emptiness test.
#[derive(Default)]
pub(crate) struct DirectMapTable {
    records: Vec<DirectMapRecord>,
}

impl DirectMapTable {
    fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Returns the first record whose virtual or physical interval overlaps.
    fn conflict(
        &self,
        vaddr: VirtAddr,
        size: usize,
        paddr: Option<PhysAddr>,
    ) -> Option<&DirectMapRecord> {
        self.records
            .iter()
            .find(|record| record.intersects(vaddr, size, paddr))
    }

    /// Marks the exact live record of this range as switching.
    ///
    /// Returns `None` when no live record can be claimed. A record that exists in
    /// another state is quarantined here rather than reused: only a live record
    /// may start a restore.
    fn claim_restore(
        &mut self,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        size: usize,
        expected: DirectMapState,
    ) -> Option<usize> {
        let index = self.exact(vaddr, paddr, size)?;
        if self.state(index) != Some(expected) {
            self.set_state(index, DirectMapState::Quarantined);
            return None;
        }
        self.set_state(index, DirectMapState::Switching);
        Some(index)
    }

    /// Returns the index of the record describing exactly this range.
    fn exact(&self, vaddr: VirtAddr, paddr: PhysAddr, size: usize) -> Option<usize> {
        self.records.iter().position(|record| {
            record.vaddr == vaddr && record.paddr == paddr && record.size == size
        })
    }

    fn state(&self, index: usize) -> Option<DirectMapState> {
        self.records.get(index).map(|record| record.state)
    }

    fn set_state(&mut self, index: usize, state: DirectMapState) {
        if let Some(record) = self.records.get_mut(index) {
            record.state = state;
        }
    }

    fn remove(&mut self, index: usize) {
        if index < self.records.len() {
            self.records.remove(index);
        }
    }

    /// Registers `record`, growing only from a table the caller reserved
    /// outside the lock with room for at least `len + 1` records.
    fn register(
        &mut self,
        record: DirectMapRecord,
        spare: &mut Option<Vec<DirectMapRecord>>,
    ) -> RecordInsertion {
        if self
            .conflict(record.vaddr, record.size, Some(record.paddr))
            .is_some()
        {
            return RecordInsertion::Rejected(MmError::BadState(
                "direct-map run overlaps a protected direct-map range",
            ));
        }
        self.insert(record, spare)
    }

    /// Appends `record` once `register` accepted the range.
    fn insert(
        &mut self,
        record: DirectMapRecord,
        spare: &mut Option<Vec<DirectMapRecord>>,
    ) -> RecordInsertion {
        let needed = self.records.len().saturating_add(1);
        if self.records.len() < self.records.capacity() {
            self.records.push(record);
            return RecordInsertion::Registered {
                index: self.records.len() - 1,
                retired: None,
            };
        }
        // The reservation was sized for a length this table had earlier; a
        // concurrent registration may have moved that target, in which case the
        // prepared table is handed back and the caller retries.
        match spare.take() {
            Some(mut prepared) if prepared.capacity() >= needed => {
                prepared.extend_from_slice(&self.records);
                prepared.push(record);
                let retired = core::mem::replace(&mut self.records, prepared);
                RecordInsertion::Registered {
                    index: self.records.len() - 1,
                    retired: Some(retired),
                }
            }
            other => {
                *spare = other;
                RecordInsertion::NeedCapacity { needed }
            }
        }
    }
}

fn linear_delta(area: &MemoryArea<Backend>) -> Option<i128> {
    match area.backend() {
        Backend::Linear { pa_to_va_delta } | Backend::BootLinear { pa_to_va_delta, .. } => {
            Some(*pa_to_va_delta)
        }
        _ => None,
    }
}

/// Physical interval one linear area maps.
///
/// Returns `None` for a backend that materializes its frames on demand, whose
/// physical ranges are therefore not part of the area metadata.
fn linear_physical_interval(area: &MemoryArea<Backend>) -> Option<(i128, i128)> {
    let delta = linear_delta(area)?;
    Some((
        area.start().as_usize() as i128 - delta,
        area.end().as_usize() as i128 - delta,
    ))
}

/// Checks that the complete VMA set covering `range` describes one linear run.
fn linear_areas_cover_mapping(
    areas: &MemorySet<Backend>,
    range: VirtAddrRange,
    start_paddr: PhysAddr,
    flags: MappingFlags,
) -> bool {
    let delta = range.start.as_usize() as i128 - start_paddr.as_usize() as i128;
    let mut covered = range.start;
    for area in areas.iter_overlapping(range) {
        if area.start() > covered || area.flags() != flags || linear_delta(area) != Some(delta) {
            return false;
        }
        covered = area.end();
    }
    covered >= range.end
}

/// Checks every actual leaf covering `range`, allowing a request to start or
/// end inside a block leaf. Only NotMapped and mismatched leaves request the
/// replacement path; an unreadable hierarchy is an error, not a cache miss.
fn verify_linear_leaves(
    range: VirtAddrRange,
    start_paddr: PhysAddr,
    mut query: impl FnMut(VirtAddr) -> Result<(PhysAddr, MappingFlags, usize), PagingError>,
    mut expected_flags: impl FnMut(bool) -> MappingFlags,
) -> MmResult<bool> {
    let end = range.end.as_usize();
    let mut cursor = range.start;
    while cursor.as_usize() < end {
        let (paddr, flags, leaf_size) = match query(cursor) {
            Ok(leaf) => leaf,
            Err(PagingError::NotMapped) => return Ok(false),
            Err(PagingError::NoMemory) => return Err(MmError::NoMemory),
            Err(_) => return Err(MmError::BadState("linear page-table query failed")),
        };
        if leaf_size < PAGE_SIZE_4K || !leaf_size.is_power_of_two() {
            return Err(MmError::BadState("linear page-table leaf size is invalid"));
        }
        let leaf_end = cursor
            .align_down(leaf_size)
            .as_usize()
            .checked_add(leaf_size)
            .ok_or(MmError::BadState("linear page-table leaf overflows"))?;
        if leaf_end <= cursor.as_usize() {
            return Err(MmError::BadState("linear page-table leaf does not advance"));
        }
        let offset = cursor
            .as_usize()
            .checked_sub(range.start.as_usize())
            .ok_or(MmError::BadState("linear mapping cursor precedes range"))?;
        let expected_paddr =
            start_paddr
                .as_usize()
                .checked_add(offset)
                .ok_or(MmError::BadState(
                    "linear mapping physical address overflows",
                ))?;
        if paddr.as_usize() != expected_paddr {
            return Ok(false);
        }
        if flags != expected_flags(leaf_size > PAGE_SIZE_4K) {
            return Ok(false);
        }
        let next = leaf_end.min(end);
        if next <= cursor.as_usize() {
            return Err(MmError::BadState("linear mapping cursor did not advance"));
        }
        cursor = VirtAddr::from_usize(next);
    }
    Ok(true)
}

/// The virtual memory address space.
pub struct AddrSpace {
    va_range: VirtAddrRange,
    areas: MemorySet<Backend>,
    pt: PageTable,
    tlb_quarantine: TlbQuarantine,
    /// Physical ranges whose kernel direct-map leaves are not write-back.
    direct_map_records: DirectMapTable,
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

    /// Borrows the page table for an internal transaction.
    ///
    /// This deliberately bypasses the direct-map guard of the ordinary
    /// mapping paths: the whole-leaf attribute switch has to reach the descriptors
    /// of a recorded range. Every other caller inherits the same obligations, and a
    /// mapping installed through this borrow is invisible to that guard.
    pub(crate) const fn page_table_mut(&mut self) -> &mut PageTable {
        &mut self.pt
    }

    /// Returns the root physical address of the inner page table.
    pub(crate) const fn page_table_root(&self) -> PhysAddr {
        self.pt.root_paddr()
    }

    /// The active process borrows kernel subtrees, never copies their leaves.
    #[cfg(target_arch = "riscv64")]
    pub(crate) fn shares_active_kernel_tables(&self, start: VirtAddr, size: usize) -> bool {
        use crate::paging::PageTableRef;

        let active = crate::KernelMmu::read_kernel_page_table();
        if active == self.page_table_root() {
            return true;
        }
        if active.as_usize() == 0 || !active.is_aligned_4k() || ax_percpu::cpu_num() != 1 {
            return false;
        }
        // SAFETY: The kernel address-space lock masks local interrupts on
        // the sole hart. The loaded satp root and its frames stay live and
        // mapped through this read-only comparison of kernel directories.
        let current = unsafe { PageTableRef::from_paddr(active, PagingAllocator) };
        self.pt
            .shares_root_tables(&current, start, size)
            .unwrap_or(false)
    }

    /// Checks if the address space contains the given address range.
    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        self.va_range
            .contains_range(VirtAddrRange::from_start_size(start, size))
    }

    /// Checks that one physical run is a whole kernel direct-map range whose
    /// leaf attributes can be switched without changing what it translates to.
    ///
    /// The run must be covered by whole live leaves of the direct map's own
    /// linear area, each mapping the address the platform translates that page
    /// to and carrying exactly `expected_flags`. A whole-leaf request is what
    /// the replacement transaction accepts: it never splits, merges, attaches or
    /// detaches a descriptor. A run that another linear kernel area also maps is
    /// refused, because that alias would keep answering with the old attributes
    /// and an attribute replacement cannot revoke a translation it does not
    /// replace.
    pub(crate) fn verify_direct_map_run(
        &self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        expected_flags: MappingFlags,
    ) -> MmResult<usize> {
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
        if linear_delta(direct_area) != Some(delta as i128) {
            return Err(MmError::BadState(
                "direct-map run is not one kernel linear mapping",
            ));
        }
        if direct_area.end().as_usize() < end {
            return Err(MmError::BadState(
                "direct-map run crosses the end of its linear mapping",
            ));
        }

        let mut count = 0;
        let mut cursor = start_vaddr.as_usize();
        while cursor < end {
            let vaddr = VirtAddr::from_usize(cursor);
            let (paddr, flags, leaf_size) = self
                .pt
                .query(vaddr)
                .map_err(|_| MmError::BadState("direct-map run is not mapped"))?;
            let Some(leaf_end) = cursor.checked_add(leaf_size) else {
                return Err(MmError::BadState("direct-map leaf size overflows"));
            };
            // A request that starts inside a leaf or ends inside one would make
            // the transaction change the attributes of neighbouring frames.
            if leaf_size < PAGE_SIZE_4K || !cursor.is_multiple_of(leaf_size) || leaf_end > end {
                return Err(MmError::BadState(
                    "direct-map run is not covered by whole live leaves",
                ));
            }
            if Some(paddr.as_usize()) != cursor.checked_sub(delta) {
                return Err(MmError::BadState(
                    "direct-map run does not translate like the kernel linear map",
                ));
            }
            if flags != expected_flags {
                return Err(MmError::BadState(
                    "direct-map leaf attributes are not the expected ones",
                ));
            }
            count += 1;
            cursor = leaf_end;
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
        Ok(count)
    }

    /// Creates a new empty address space.
    pub(crate) fn new_empty(base: VirtAddr, size: usize) -> MmResult<Self> {
        Ok(Self {
            va_range: VirtAddrRange::from_start_size(base, size),
            areas: MemorySet::new(),
            pt: PageTable::new(PagingAllocator)?,
            tlb_quarantine: TlbQuarantine::new(),
            direct_map_records: DirectMapTable::default(),
        })
    }

    /// Build the private kernel root before any CPU or process can borrow it.
    /// The initializer may only install boot linear areas and table descriptors.
    pub(super) fn build_kernel(
        range: VirtAddrRange,
        initialize: impl FnOnce(&mut Self) -> MmResult,
    ) -> MmResult<Self> {
        let mut space = Self::new_empty(range.start, range.size())?;
        if let Err(error) = initialize(&mut space) {
            // Boot areas own no data frames. Forget only their metadata so
            // normal teardown doesn't allocate an unmap batch or shoot down
            // the active boot root. PageTable::drop reclaims the private tree.
            debug_assert!(
                space
                    .areas
                    .iter()
                    .all(|area| matches!(area.backend(), Backend::BootLinear { .. }))
            );
            space.areas = MemorySet::new();
            return Err(error);
        }
        Ok(space)
    }

    /// Rejects a mapping or permission change that would touch a registered
    /// protected direct-map range, whatever state its record is in.
    ///
    /// This is the whole guard of the ordinary mapping paths: a range recorded
    /// here may be reachable only through the non-cacheable leaves that the owner
    /// manages, and a new alias of those frames, or a permission change over those
    /// addresses, would restore write-back answers this module cannot confirm or
    /// revoke. Only the kernel address space holds records, so a mapping made in
    /// another address space is not visible here and stays the caller's
    /// obligation.
    fn reject_direct_map_conflict(
        &self,
        vaddr: VirtAddr,
        size: usize,
        paddr: Option<PhysAddr>,
    ) -> MmResult {
        if self.direct_map_records.is_empty() {
            return Ok(());
        }
        if self
            .direct_map_records
            .conflict(vaddr, size, paddr)
            .is_some()
        {
            return Err(MmError::BadState(
                "mutation overlaps a protected direct-map range",
            ));
        }
        Ok(())
    }

    /// Reserves a direct-map range before changing or withdrawing its leaves.
    ///
    /// Runs under the address-space lock and therefore never allocates: the only
    /// storage it may grow into is the caller's `spare` table, reserved outside
    /// the lock.
    pub(crate) fn begin_direct_map_change(
        &mut self,
        record: DirectMapRecord,
        spare: &mut Option<Vec<DirectMapRecord>>,
    ) -> RecordInsertion {
        self.direct_map_records.register(record, spare)
    }

    /// Claims the live direct-map record of this range for a restore.
    ///
    /// A restore has to claim its record before it checks anything else, so that
    /// every later failure inside the same critical section can quarantine
    /// exactly this range. `None` therefore means either that the record is not
    /// live (it was quarantined here) or, which is an invariant violation, that a
    /// published owner's record disappeared.
    pub(crate) fn claim_direct_map_restore(
        &mut self,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        size: usize,
        expected: DirectMapState,
    ) -> Option<usize> {
        self.direct_map_records
            .claim_restore(vaddr, paddr, size, expected)
    }

    /// Moves one record to its new state under the address-space lock.
    pub(crate) fn mark_direct_map(&mut self, index: usize, state: DirectMapState) {
        self.direct_map_records.set_state(index, state);
    }

    /// Drops one record, so the range becomes ordinary memory again.
    pub(crate) fn forget_direct_map(&mut self, index: usize) {
        self.direct_map_records.remove(index);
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

    // Metadata covers only the shape of the VMA set. A previous partial
    // unmap can leave those VMAs intact while their leaves are missing, so
    // reuse also has to inspect the materialized page table under this lock.
    fn covers_linear_mapping(
        &self,
        range: VirtAddrRange,
        paddr: PhysAddr,
        flags: MappingFlags,
    ) -> MmResult<bool> {
        if !linear_areas_cover_mapping(&self.areas, range, paddr, flags) {
            return Ok(false);
        }
        verify_linear_leaves(
            range,
            paddr,
            |vaddr| self.pt.query(vaddr),
            |huge| normalized_leaf_flags(flags, huge),
        )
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
        // A new linear mapping is the one path that can alias frames an owner
        // already switched to non-cacheable, including the overwrite fallback of
        // the generic I/O mapper.
        self.reject_direct_map_conflict(start_vaddr, size, Some(start_paddr))?;

        let range = VirtAddrRange::from_start_size(start_vaddr, size);
        if unmap_overlap && self.areas.overlaps(range) {
            // A boot console may still be writing through this mapping, even
            // from a diagnostic inside the replacement path itself.
            if self.covers_linear_mapping(range, start_paddr, flags)? {
                return Ok(());
            }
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
        // Only a kernel address space with a recorded run pays for the scan, and
        // the list carries the frames themselves, so the guard sees the real
        // physical pages of every entry instead of one interval.
        if !self.direct_map_records.is_empty() {
            let mut checked = start;
            for page in pages {
                self.reject_direct_map_conflict(checked, PAGE_SIZE_4K, Some(*page))?;
                checked += PAGE_SIZE_4K;
            }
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

    /// Add or replace a linear mapping.
    ///
    /// Keeps existing translations live when the entire range already has
    /// the requested linear backing and attributes. Other overlaps are
    /// invalidated before replacement.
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
        self.reject_direct_map_conflict(start, size, None)?;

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
        // A permission change would rewrite the very attributes the owner holds.
        self.reject_direct_map_conflict(start, size, None)?;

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
        // Teardown cannot drop a recorded range: its leaves are the only
        // remaining statement about attributes the owner gave up confirming.
        // The kernel address space is a static that is never torn down, and no
        // user address space can hold a record.
        if !self.direct_map_records.is_empty() {
            return Err(MmError::BadState(
                "address space still holds a protected direct-map range",
            ));
        }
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
        let access_flags = crate::paging::page_fault_mapping_flags(access_flags);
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
                crate::KernelMmu::update_mmu_cache(vaddr);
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

    const LINEAR_VA: usize = 0x1000_0000;
    const LINEAR_PA: usize = 0x4000_0000;
    const LINEAR_RW: MappingFlags = MappingFlags::READ.union(MappingFlags::WRITE);
    const LINEAR_DEVICE: MappingFlags = LINEAR_RW.union(MappingFlags::DEVICE);
    const LINEAR_UNCACHED: MappingFlags = LINEAR_RW.union(MappingFlags::UNCACHED);

    fn linear_set(areas: &[(usize, usize, usize, MappingFlags)]) -> MemorySet<Backend> {
        let mut set = MemorySet::new();
        for &(vaddr, paddr, size, flags) in areas {
            let vaddr = VirtAddr::from_usize(vaddr);
            set.insert_prepared_area(MemoryArea::new(
                vaddr,
                size,
                flags,
                Backend::new_linear(vaddr, PhysAddr::from_usize(paddr)),
            ))
            .expect("synthetic linear areas are disjoint");
        }
        set
    }

    #[test]
    fn linear_metadata_requires_one_complete_linear_run() {
        let range =
            VirtAddrRange::from_start_size(VirtAddr::from_usize(LINEAR_VA), 2 * PAGE_SIZE_4K);
        let one = linear_set(&[(LINEAR_VA, LINEAR_PA, 2 * PAGE_SIZE_4K, LINEAR_RW)]);
        assert!(linear_areas_cover_mapping(
            &one,
            range,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_RW
        ));
        assert!(linear_areas_cover_mapping(
            &one,
            VirtAddrRange::from_start_size(
                VirtAddr::from_usize(LINEAR_VA + PAGE_SIZE_4K),
                PAGE_SIZE_4K,
            ),
            PhysAddr::from_usize(LINEAR_PA + PAGE_SIZE_4K),
            LINEAR_RW,
        ));

        let adjacent = linear_set(&[
            (LINEAR_VA, LINEAR_PA, PAGE_SIZE_4K, LINEAR_DEVICE),
            (
                LINEAR_VA + PAGE_SIZE_4K,
                LINEAR_PA + PAGE_SIZE_4K,
                PAGE_SIZE_4K,
                LINEAR_DEVICE,
            ),
        ]);
        assert!(linear_areas_cover_mapping(
            &adjacent,
            range,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_DEVICE
        ));

        let hole = linear_set(&[
            (LINEAR_VA, LINEAR_PA, PAGE_SIZE_4K, LINEAR_RW),
            (
                LINEAR_VA + 2 * PAGE_SIZE_4K,
                LINEAR_PA + 2 * PAGE_SIZE_4K,
                PAGE_SIZE_4K,
                LINEAR_RW,
            ),
        ]);
        let whole =
            VirtAddrRange::from_start_size(VirtAddr::from_usize(LINEAR_VA), 3 * PAGE_SIZE_4K);
        assert!(!linear_areas_cover_mapping(
            &hole,
            whole,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_RW
        ));
        let disjoint_physical = linear_set(&[
            (LINEAR_VA, LINEAR_PA, PAGE_SIZE_4K, LINEAR_RW),
            (
                LINEAR_VA + PAGE_SIZE_4K,
                LINEAR_PA + 2 * PAGE_SIZE_4K,
                PAGE_SIZE_4K,
                LINEAR_RW,
            ),
        ]);
        assert!(!linear_areas_cover_mapping(
            &disjoint_physical,
            range,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_RW
        ));
        let different_permissions = linear_set(&[
            (LINEAR_VA, LINEAR_PA, PAGE_SIZE_4K, LINEAR_RW),
            (
                LINEAR_VA + PAGE_SIZE_4K,
                LINEAR_PA + PAGE_SIZE_4K,
                PAGE_SIZE_4K,
                MappingFlags::READ,
            ),
        ]);
        assert!(!linear_areas_cover_mapping(
            &different_permissions,
            range,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_RW
        ));
        let different_flags = linear_set(&[
            (LINEAR_VA, LINEAR_PA, PAGE_SIZE_4K, LINEAR_DEVICE),
            (
                LINEAR_VA + PAGE_SIZE_4K,
                LINEAR_PA + PAGE_SIZE_4K,
                PAGE_SIZE_4K,
                LINEAR_UNCACHED,
            ),
        ]);
        assert!(!linear_areas_cover_mapping(
            &different_flags,
            range,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_DEVICE
        ));
        assert!(!linear_areas_cover_mapping(
            &different_flags,
            range,
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_UNCACHED
        ));
        let mut alloc = MemorySet::new();
        alloc
            .insert_prepared_area(MemoryArea::new(
                VirtAddr::from_usize(LINEAR_VA),
                PAGE_SIZE_4K,
                LINEAR_RW,
                Backend::new_alloc(false),
            ))
            .unwrap();
        assert!(!linear_areas_cover_mapping(
            &alloc,
            VirtAddrRange::from_start_size(VirtAddr::from_usize(LINEAR_VA), PAGE_SIZE_4K),
            PhysAddr::from_usize(LINEAR_PA),
            LINEAR_RW
        ));
    }

    #[test]
    fn linear_leaf_scan_checks_every_leaf_and_propagates_errors() {
        let range =
            VirtAddrRange::from_start_size(VirtAddr::from_usize(LINEAR_VA), 2 * PAGE_SIZE_4K);
        let mut visited = Vec::new();
        let matched = verify_linear_leaves(
            range,
            PhysAddr::from_usize(LINEAR_PA),
            |vaddr| {
                visited.push(vaddr);
                let offset = vaddr.as_usize() - LINEAR_VA;
                Ok((
                    PhysAddr::from_usize(LINEAR_PA + offset),
                    LINEAR_RW,
                    PAGE_SIZE_4K,
                ))
            },
            |_| LINEAR_RW,
        );
        assert_eq!(matched, Ok(true));
        assert_eq!(
            visited,
            [
                VirtAddr::from_usize(LINEAR_VA),
                VirtAddr::from_usize(LINEAR_VA + PAGE_SIZE_4K)
            ]
        );

        // Start in the middle of a block and cross into a mismatched next
        // leaf: advancing by leaf_size from the unaligned cursor would skip it.
        const BLOCK: usize = 2 * 1024 * 1024;
        let block_range =
            VirtAddrRange::from_start_size(VirtAddr::from_usize(LINEAR_VA + PAGE_SIZE_4K), BLOCK);
        let mut visited = Vec::new();
        let crossed = verify_linear_leaves(
            block_range,
            PhysAddr::from_usize(LINEAR_PA + PAGE_SIZE_4K),
            |vaddr| {
                visited.push(vaddr);
                if vaddr.as_usize() == LINEAR_VA + PAGE_SIZE_4K {
                    Ok((
                        PhysAddr::from_usize(LINEAR_PA + PAGE_SIZE_4K),
                        LINEAR_RW,
                        BLOCK,
                    ))
                } else {
                    Ok((
                        PhysAddr::from_usize(LINEAR_PA + BLOCK),
                        MappingFlags::READ,
                        PAGE_SIZE_4K,
                    ))
                }
            },
            |_| LINEAR_RW,
        );
        assert_eq!(crossed, Ok(false));
        assert_eq!(
            visited,
            [
                VirtAddr::from_usize(LINEAR_VA + PAGE_SIZE_4K),
                VirtAddr::from_usize(LINEAR_VA + BLOCK)
            ]
        );

        let missing = verify_linear_leaves(
            range,
            PhysAddr::from_usize(LINEAR_PA),
            |_| Err(PagingError::NotMapped),
            |_| LINEAR_RW,
        );
        assert_eq!(missing, Ok(false));
        let broken = verify_linear_leaves(
            range,
            PhysAddr::from_usize(LINEAR_PA),
            |_| Err(PagingError::hierarchy_error("synthetic malformed table")),
            |_| LINEAR_RW,
        );
        assert!(matches!(broken, Err(MmError::BadState(_))));
        let invalid_size = verify_linear_leaves(
            range,
            PhysAddr::from_usize(LINEAR_PA),
            |_| Ok((PhysAddr::from_usize(LINEAR_PA), LINEAR_RW, PAGE_SIZE_4K / 2)),
            |_| LINEAR_RW,
        );
        assert!(matches!(invalid_size, Err(MmError::BadState(_))));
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

    const RUN: usize = 0xffff_8000_0000_0000;
    const PHYS: usize = 0x4000_0000;

    fn record(vaddr: usize, paddr: usize, size: usize, state: DirectMapState) -> DirectMapRecord {
        DirectMapRecord::new(
            VirtAddr::from_usize(vaddr),
            PhysAddr::from_usize(paddr),
            size,
            state,
        )
    }

    /// Registers one record the way the address-space lock does: the table grows
    /// only into capacity the caller reserved before taking the lock.
    fn record_run(table: &mut DirectMapTable, run: DirectMapRecord) -> usize {
        let mut spare = None;
        match table.register(run, &mut spare) {
            RecordInsertion::Registered { index, .. } => index,
            RecordInsertion::Rejected(_) => panic!("unexpected overlap"),
            RecordInsertion::NeedCapacity { needed } => {
                let mut prepared = Vec::new();
                prepared
                    .try_reserve(needed)
                    .expect("host test reserves a table");
                spare = Some(prepared);
                match table.register(run, &mut spare) {
                    RecordInsertion::Registered { index, .. } => index,
                    RecordInsertion::Rejected(_) => panic!("unexpected overlap"),
                    RecordInsertion::NeedCapacity { .. } => {
                        panic!("a table reserved for {needed} records was refused")
                    }
                }
            }
        }
    }

    #[test]
    fn recorded_run_refuses_aliases_and_permission_changes() {
        let mut table = DirectMapTable::default();
        let switched = record(RUN, PHYS, 2 * PAGE_SIZE_4K, DirectMapState::NonCacheable);
        record_run(&mut table, switched);

        // A conversion of the same frames through another direct-map address,
        // and one of the same physical page at an unrelated address, are both
        // refused before a second record can be registered.
        let mut spare = None;
        assert!(matches!(
            table.register(
                record(RUN + 0x1000, PHYS, PAGE_SIZE_4K, DirectMapState::Switching),
                &mut spare,
            ),
            RecordInsertion::Rejected(_)
        ));
        assert!(matches!(
            table.register(
                record(
                    0x2000,
                    PHYS + PAGE_SIZE_4K,
                    PAGE_SIZE_4K,
                    DirectMapState::Switching
                ),
                &mut spare,
            ),
            RecordInsertion::Rejected(_)
        ));

        // The same frames at an unrelated virtual address: what a new linear
        // mapping of the direct-map frames would look like, and what `protect`
        // or `unmap` of the canonical range looks like without frames.
        assert!(
            table
                .conflict(
                    VirtAddr::from_usize(0x1000),
                    PAGE_SIZE_4K,
                    Some(PhysAddr::from_usize(PHYS + PAGE_SIZE_4K)),
                )
                .is_some()
        );
        assert!(table.conflict(switched.vaddr, PAGE_SIZE_4K, None).is_some());

        // Neighbouring memory stays ordinary.
        assert!(
            table
                .conflict(
                    VirtAddr::from_usize(RUN + 2 * PAGE_SIZE_4K),
                    PAGE_SIZE_4K,
                    Some(PhysAddr::from_usize(PHYS + 2 * PAGE_SIZE_4K)),
                )
                .is_none()
        );
    }

    #[test]
    fn restore_frees_the_range_and_failure_keeps_the_guard() {
        let mut table = DirectMapTable::default();
        let run = record(RUN, PHYS, PAGE_SIZE_4K, DirectMapState::Switching);
        let index = record_run(&mut table, run);

        // A restore starts from the live record and only from it.
        table.set_state(index, DirectMapState::NonCacheable);
        assert_eq!(table.state(index), Some(DirectMapState::NonCacheable));
        assert!(
            table
                .conflict(run.vaddr, run.size, Some(run.paddr))
                .is_some()
        );

        // A committed restore drops the record, and the same frames may be
        // switched again afterwards.
        table.remove(index);
        assert!(
            table
                .conflict(run.vaddr, run.size, Some(run.paddr))
                .is_none()
        );
        let again = record_run(
            &mut table,
            record(RUN, PHYS, PAGE_SIZE_4K, DirectMapState::Switching),
        );
        assert_eq!(again, 0);

        // A refused or unconfirmed restore keeps the range recorded, so no
        // conversion and no ordinary mapping may touch it again.
        table.set_state(again, DirectMapState::Quarantined);
        assert!(
            table
                .conflict(run.vaddr, run.size, Some(run.paddr))
                .is_some()
        );
        let mut spare = None;
        assert!(matches!(
            table.register(
                record(RUN, PHYS, PAGE_SIZE_4K, DirectMapState::Switching),
                &mut spare,
            ),
            RecordInsertion::Rejected(_)
        ));
    }

    #[test]
    fn restore_claim_only_accepts_a_live_record() {
        let mut table = DirectMapTable::default();
        let run = record(RUN, PHYS, PAGE_SIZE_4K, DirectMapState::Switching);
        let index = record_run(&mut table, run);
        let untouched = record(
            RUN + 0x10_0000,
            PHYS + 0x10_0000,
            PAGE_SIZE_4K,
            DirectMapState::NonCacheable,
        );
        let untouched_index = record_run(&mut table, untouched);

        // A live record is claimed and marked as switching.
        table.set_state(index, DirectMapState::NonCacheable);
        assert_eq!(
            table.claim_restore(run.vaddr, run.paddr, run.size, DirectMapState::NonCacheable),
            Some(index)
        );
        assert_eq!(table.state(index), Some(DirectMapState::Switching));

        // A record that is not live cannot start a restore: it is quarantined
        // rather than reused, and no other range is touched.
        assert_eq!(
            table.claim_restore(run.vaddr, run.paddr, run.size, DirectMapState::NonCacheable),
            None
        );
        assert_eq!(table.state(index), Some(DirectMapState::Quarantined));
        assert_eq!(
            table.state(untouched_index),
            Some(DirectMapState::NonCacheable)
        );

        // A range without a record reports the invariant violation and leaves the
        // surviving records alone.
        assert_eq!(
            table.claim_restore(
                VirtAddr::from_usize(0x1000),
                PhysAddr::from_usize(0x2000),
                PAGE_SIZE_4K,
                DirectMapState::NonCacheable,
            ),
            None
        );
        assert_eq!(
            table.state(untouched_index),
            Some(DirectMapState::NonCacheable)
        );
    }

    #[test]
    fn record_table_grows_only_into_reserved_capacity() {
        let mut table = DirectMapTable::default();
        let run = record(RUN, PHYS, PAGE_SIZE_4K, DirectMapState::Switching);
        let mut spare = None;
        assert!(matches!(
            table.register(run, &mut spare),
            RecordInsertion::NeedCapacity { needed: 1 }
        ));

        // One reserved record is enough, and the replaced table leaves the lock
        // with the caller.
        let mut prepared = Vec::new();
        prepared.try_reserve(1).expect("host test reserves a table");
        spare = Some(prepared);
        match table.register(run, &mut spare) {
            RecordInsertion::Registered { index, retired } => {
                assert_eq!(index, 0);
                assert!(retired.is_some(), "the first table is replaced");
            }
            RecordInsertion::Rejected(_) => panic!("unexpected overlap"),
            RecordInsertion::NeedCapacity { .. } => panic!("reserved capacity was refused"),
        }
        assert!(
            spare.is_none(),
            "the prepared table moved into the record table"
        );
    }
}
