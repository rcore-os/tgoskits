use alloc::{
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{io::BorrowedBuf, mem::MaybeUninit, slice};

use ax_fs_ng::{file::CachedFile, vfs::FileBackend};
use ax_memory_addr::{
    MemoryAddr, PAGE_SIZE_2M, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange, align_down_4k,
};
use ax_mm::paging::{MappingFlags, PageTable, PageTableEntry, PagingError};
use ax_plat::mem::phys_to_virt;

#[cfg(all(test, axtest))]
use super::super::PageOrder;
#[cfg(all(test, axtest))]
use super::super::{AddrSpace, HugePageAdvice, MappingPermissions};
use super::{
    super::{
        AddressSpaceId,
        lifecycle::{MmPin, RmapMmLookupError, pin_mm_for_rmap},
        objects::{FrameLease, PageId, PageObject},
        vma::{
            AnonymousSource, FileSource, MappingId, MappingSource, PageOffset, PageSizePolicy,
            VmaDescriptor, allocate_mapping_id,
        },
    },
    FaultFallback, FaultMaterialization, FaultPteSnapshot, MappingExecution, MappingFileInfo,
    MappingMutationContext, MappingOperation, PopulateRequest, PreparedPteOwner,
    ProviderPublication, PteMaterialization, RssKind, alloc_frame, collect_occupied_leaves,
    file::{CachedFilePage, FilePageDomain},
    occupied_leaf_ranges, pages_in, rollback_live_mapped_pages, validate_occupied_leaf_range,
    zero::ZeroPage,
};
use crate::{
    StarryError, StarryResult,
    sync::{Mutex, RawSpinLock},
};

/// Non-owning lookup state scoped to one logical anonymous mapping source.
///
/// A newly allocated page is held strongly only until its PTE and
/// [`super::super::MappingSlot`] are published together.  Afterwards this
/// index keeps a `Weak` identity so the last slot remains the only mapping
/// owner and can release the [`FrameLease`] without consulting global state.
enum CowPageIndexOwner {
    Pending(Arc<PageObject>),
    Published(Weak<PageObject>),
}

pub(super) struct CowRollbackOwner {
    pages: Arc<RawSpinLock<CowPageIndex>>,
    page: Arc<PageObject>,
    cache_domain: Option<Arc<FilePageDomain>>,
}

impl CowRollbackOwner {
    pub(super) fn complete(self) -> StarryResult {
        pages_drain(&self.pages);
        if ZeroPage::owns(&self.page) {
            return Ok(());
        }
        if let Some(source) = self.page.frame().provider::<CachedFilePage>() {
            return self
                .cache_domain
                .as_ref()
                .ok_or(StarryError::BadState)?
                .cancel_page_publication(source.page_number, &self.page);
        }
        let retired = {
            let mut pages = self.pages.lock_irqsave();
            pages.discard_pending(&self.page)?
        };
        // Teardown releases its holder at once (still outside the IRQ-saving
        // index guard): the rollback contract checks the holder is gone right
        // after confirm_restored_mapping_owners, so it must not wait for a
        // later safe-point drain.
        drop(retired);
        Ok(())
    }
}

/// Reclaims one operation cycle of deferred index retirement storage.
/// Destruction runs outside every guard; the drain only swaps pointers.
fn pages_drain(pages: &Arc<RawSpinLock<CowPageIndex>>) {
    let graveyard = pages.lock_irqsave().take_graveyard();
    drop(graveyard);
}

/// Defers destruction of a retirement to the next safe-point drain.
fn pages_bury(pages: &Arc<RawSpinLock<CowPageIndex>>, reservation: CowPageIndexReservation) {
    let overflow = pages.lock_irqsave().bury(reservation);
    drop(overflow);
}

/// Defers destruction of a displaced owner the same way.
fn pages_bury_owner(pages: &Arc<RawSpinLock<CowPageIndex>>, owner: CowPageIndexOwner) {
    let overflow = pages.lock_irqsave().bury_owner(owner);
    drop(overflow);
}

impl CowPageIndexOwner {
    fn page(&self) -> Option<Arc<PageObject>> {
        match self {
            Self::Pending(page) => Some(page.clone()),
            Self::Published(page) => page.upgrade(),
        }
    }

    fn is_live(&self) -> bool {
        match self {
            Self::Pending(_) => true,
            Self::Published(page) => page.strong_count() != 0,
        }
    }

    fn owns(&self, page: &Arc<PageObject>) -> bool {
        match self {
            Self::Pending(current) => Arc::ptr_eq(current, page),
            Self::Published(current) => core::ptr::eq(current.as_ptr(), Arc::as_ptr(page)),
        }
    }
}

struct CowPageIndexEntry {
    paddr: PhysAddr,
    size: usize,
    owner: CowPageIndexOwner,
}

impl CowPageIndexEntry {
    fn pending(page: &Arc<PageObject>) -> Self {
        Self {
            paddr: page.frame().paddr(),
            size: page.frame().size(),
            owner: CowPageIndexOwner::Pending(page.clone()),
        }
    }

    fn replace_owner(&mut self, new: CowPageIndexOwner) -> CowPageIndexOwner {
        core::mem::replace(&mut self.owner, new)
    }

    fn published(page: &Arc<PageObject>) -> Self {
        Self {
            paddr: page.frame().paddr(),
            size: page.frame().size(),
            owner: CowPageIndexOwner::Published(Arc::downgrade(page)),
        }
    }

    fn end(&self) -> Option<usize> {
        self.paddr.as_usize().checked_add(self.size)
    }

    fn contains(&self, paddr: PhysAddr) -> Option<bool> {
        let address = paddr.as_usize();
        Some(self.paddr.as_usize() <= address && address < self.end()?)
    }

    fn is_live(&self) -> bool {
        self.owner.is_live()
    }
}

mod page_index;

use page_index::{CowPageIndex, CowPageIndexInsertError, CowPageIndexReservation};

fn cow_file_max_read_len(
    file_len: u64,
    file_end: Option<u64>,
    file_read_offset: u64,
    available: usize,
) -> StarryResult<usize> {
    let effective_end = match file_end {
        Some(end) => end,
        None => {
            if file_read_offset >= file_len {
                return Err(StarryError::BadAddress);
            }
            file_len
        }
    };
    Ok(effective_end
        .saturating_sub(file_read_offset)
        .min(available as u64) as usize)
}

fn cow_file_max_read(
    file: &FileBackend,
    file_end: Option<u64>,
    file_read_offset: u64,
    available: usize,
) -> StarryResult<usize> {
    let file_len = if file_end.is_none() { file.len()? } else { 0 };
    cow_file_max_read_len(file_len, file_end, file_read_offset, available)
}

#[cfg(all(test, not(axtest)))]
fn private_mmap_eof_check_for_test() -> bool {
    matches!(
        cow_file_max_read_len(4096, None, 4096, 4096),
        Err(StarryError::BadAddress)
    ) && matches!(cow_file_max_read_len(4096, None, 2048, 4096), Ok(2048))
        && matches!(
            cow_file_max_read_len(4096, Some(8192), 4096, 4096),
            Ok(4096)
        )
}

/// Copy-on-write mapping backend.
///
/// This corresponds to the `MAP_PRIVATE` flag.
pub struct CowBackend {
    start: VirtAddr,
    /// Hardware leaf size used for allocation, fault alignment and PTE walks.
    ///
    /// The logical VMA extent is owned exclusively by `MemoryArea`/`Vma`; it
    /// must never be folded into this field when a mapping is split, shrunk or
    /// moved.
    page_size: usize,
    /// Stable identity for the logical mapping.  VMA splits and fork clones
    /// retain it; a fresh mmap receives a new value.
    mapping_id: MappingId,
    /// Logical-source-local physical lookup. Published entries are weak; each
    /// installed MappingSlot is the only strong mapping owner.
    pages: Arc<RawSpinLock<CowPageIndex>>,
    /// Lazily registered only for address spaces reachable by the rmap endpoint.
    /// Forks and VMA fragments retain the same file-cache ownership domain.
    cache_domain: Arc<Mutex<Option<Arc<FilePageDomain>>>>,
    file: Option<(FileBackend, VirtAddr, u64, Option<u64>)>,
    name: Option<String>,
    shared: bool,
}

impl Clone for CowBackend {
    fn clone(&self) -> Self {
        Self {
            start: self.start,
            page_size: self.page_size,
            mapping_id: self.mapping_id,
            pages: self.pages.clone(),
            cache_domain: self.cache_domain.clone(),
            file: self.file.clone(),
            name: self.name.clone(),
            shared: self.shared,
        }
    }
}

impl CowBackend {
    pub(super) fn is_unnamed_base_anonymous(&self) -> bool {
        self.file.is_none()
            && !self.shared
            && self.page_size == PAGE_SIZE_4K
            && self.name.as_deref() == Some("")
    }

    fn cache_epoch(&self) -> StarryResult<u64> {
        match &self.file {
            Some((FileBackend::Cached(cache), ..)) => Ok(cache.mapping_epoch()),
            _ => Err(StarryError::BadState),
        }
    }

    fn private_cached_offset(
        &self,
        vaddr: VirtAddr,
        leaf_size: usize,
        flags: MappingFlags,
    ) -> StarryResult<Option<(&CachedFile, u64, Option<u64>)>> {
        if self.shared || leaf_size != PAGE_SIZE_4K || flags.contains(MappingFlags::WRITE) {
            return Ok(None);
        }
        let Some((FileBackend::Cached(cache), base, start, end)) = &self.file else {
            return Ok(None);
        };
        let Some(relative) = vaddr.as_usize().checked_sub(base.as_usize()) else {
            return Ok(None);
        };
        let offset = start
            .checked_add(relative as u64)
            .ok_or(StarryError::InvalidInput)?;
        Ok(Some((cache, offset, *end)))
    }

    fn private_cached_leaf_offset(
        &self,
        vaddr: VirtAddr,
        leaf_size: usize,
        flags: MappingFlags,
    ) -> StarryResult<Option<(&CachedFile, u64)>> {
        let Some((cache, offset, end)) = self.private_cached_offset(vaddr, leaf_size, flags)?
        else {
            return Ok(None);
        };
        let limit = offset
            .checked_add(PAGE_SIZE_4K as u64)
            .ok_or(StarryError::InvalidInput)?;
        if !offset.is_multiple_of(PAGE_SIZE_4K as u64) || end.is_some_and(|end| limit > end) {
            return Ok(None);
        }
        Ok(Some((cache, offset)))
    }

    fn cached_page_number(offset: u64) -> StarryResult<u32> {
        u32::try_from(offset / PAGE_SIZE_4K as u64).map_err(|_| StarryError::InvalidInput)
    }

    fn private_cached_leaf_page(
        &self,
        vaddr: VirtAddr,
        leaf_size: usize,
        flags: MappingFlags,
    ) -> StarryResult<Option<u32>> {
        let Some((_, offset)) = self.private_cached_leaf_offset(vaddr, leaf_size, flags)? else {
            return Ok(None);
        };
        Self::cached_page_number(offset).map(Some)
    }

    /// Uses the existing shared-file endpoint for private read-only pages.
    /// Bare exec/fork preparation keeps its bounded copy path until the MM is
    /// registered; an endpoint must be able to reach every published rmap.
    fn prepare_read_cache_page(
        &self,
        space_id: AddressSpaceId,
        mm_pin: Option<&MmPin>,
        vaddr: VirtAddr,
        leaf_size: usize,
        access: MappingFlags,
    ) -> StarryResult<Option<Arc<PageObject>>> {
        let Some((cache, offset)) = self.private_cached_leaf_offset(vaddr, leaf_size, access)?
        else {
            return Ok(None);
        };
        let _mm_pin = match mm_pin {
            Some(pin) => match pin.check_for_rmap(space_id) {
                Ok(()) => None,
                Err(RmapMmLookupError::Gone) => return Ok(None),
                Err(RmapMmLookupError::Busy) => return Err(StarryError::ResourceBusy),
            },
            None => match pin_mm_for_rmap(space_id) {
                Ok(pin) => Some(pin),
                Err(RmapMmLookupError::Gone) => return Ok(None),
                Err(RmapMmLookupError::Busy) => return Err(StarryError::ResourceBusy),
            },
        };
        let number = Self::cached_page_number(offset)?;
        let registered = self.cache_domain.lock().clone();
        let domain = if let Some(domain) = registered {
            domain
        } else {
            let domain = FilePageDomain::get_or_create(cache)?;
            let mut owner = self.cache_domain.lock();
            owner.get_or_insert_with(|| domain.clone()).clone()
        };
        let epoch = cache.mapping_epoch();
        let pin = { cache.pin_read_page(number)? };
        let Some(pin) = pin else {
            return Ok(None);
        };
        let page = domain.reserve_page(epoch, number, pin)?;
        if let Err(error) = self.ensure_weak_page_identity(&page) {
            domain.cancel_page_publication(number, &page)?;
            return Err(error);
        }
        Ok(Some(page))
    }

    pub(super) fn with_current_page_backing<T, E>(
        &self,
        page: &PageObject,
        publish: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let Some(source) = page.frame().provider::<CachedFilePage>() else {
            return publish().map(Some);
        };
        let Some((FileBackend::Cached(cache), ..)) = &self.file else {
            warn!(
                "cached file page {} lost cached backend on mapping {:?}",
                source.page_number, self.mapping_id
            );
            return Ok(None);
        };
        cache.with_current_read_backing(
            source.page_number,
            cache.mapping_epoch(),
            &source.backing,
            publish,
        )
    }

    pub(super) fn can_defer_busy_cached_leaf(
        &self,
        vaddr: VirtAddr,
        page_size: usize,
        leaf_flags: MappingFlags,
        page: &PageObject,
    ) -> bool {
        // Defensively recheck hardware WRITE even though clone_map strips it from child leaves.
        let Ok(Some(number)) = self.private_cached_leaf_page(vaddr, page_size, leaf_flags) else {
            return false;
        };
        page.frame()
            .provider::<CachedFilePage>()
            .is_some_and(|source| source.page_number == number)
    }

    pub(crate) const fn mapping_id(&self) -> MappingId {
        self.mapping_id
    }

    pub(crate) fn page_object_for_frame(&self, paddr: PhysAddr) -> Option<Arc<PageObject>> {
        pages_drain(&self.pages);
        self.pages.lock_irqsave().get(paddr)
    }

    /// Swap-out safe point: destroys the previous operation cycle's
    /// deferred retirement outside every guard, exactly like the entry
    /// drains above. Keeps `Arc::strong_count` sole-ownership checks honest
    /// while preserving the graveyard deferral design.
    pub(crate) fn drain_deferred_retirement(&self) {
        pages_drain(&self.pages);
    }

    pub(crate) fn publish_page_object(&self, page: &Arc<PageObject>) -> StarryResult {
        pages_drain(&self.pages);
        if ZeroPage::owns(page) {
            return Ok(());
        }
        if let Some(source) = page.frame().provider::<CachedFilePage>() {
            let domain = self
                .cache_domain
                .lock()
                .clone()
                .ok_or(StarryError::BadState)?;
            return domain.finish_page_publication(self.cache_epoch()?, source.page_number, page);
        }
        let displaced = {
            let mut pages = self.pages.lock_irqsave();
            pages.publish(page)?
        };
        pages_bury_owner(&self.pages, displaced);
        Ok(())
    }

    pub(crate) fn restore_page_identity(&self, page: &Arc<PageObject>) -> StarryResult {
        pages_drain(&self.pages);
        if ZeroPage::owns(page) {
            return self
                .pages
                .lock_irqsave()
                .zero_page
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, page))
                .then_some(())
                .ok_or(StarryError::BadState);
        }
        if let Some(source) = page.frame().provider::<CachedFilePage>() {
            let domain = self
                .cache_domain
                .lock()
                .clone()
                .ok_or(StarryError::BadState)?;
            domain.ensure_page_identity(self.cache_epoch()?, source.page_number, page)?;
        }
        self.ensure_weak_page_identity(page)
    }

    fn ensure_weak_page_identity(&self, page: &Arc<PageObject>) -> StarryResult {
        loop {
            let capacity = {
                let pages = self.pages.lock_irqsave();
                pages.ensure_published_reservation_capacity(page)?
            };
            let mut reservation = CowPageIndexReservation::try_with_capacity(capacity)?;
            let result = {
                let mut pages = self.pages.lock_irqsave();
                pages.ensure_published_reserved(page, &mut reservation)
            };
            // A missing identity may replace storage and expired Weak owners;
            // an existing identity returns its displaced strong/weak owner.
            // Release both only after the IRQ-saving index guard is gone —
            // deferred through the graveyard to the next safe-point drain.
            pages_bury(&self.pages, reservation);
            match result {
                Ok(displaced) => {
                    if let Some(displaced) = displaced {
                        pages_bury_owner(&self.pages, displaced);
                    }
                    return Ok(());
                }
                Err(CowPageIndexInsertError::StaleReservation) => continue,
                Err(CowPageIndexInsertError::Invalid(error)) => return Err(error),
            }
        }
    }

    pub(super) fn fork_zeroed(&self, start: VirtAddr) -> MappingOperation {
        MappingOperation::from_cow(Self {
            start,
            page_size: self.page_size,
            mapping_id: allocate_mapping_id(),
            pages: Arc::new(RawSpinLock::new(CowPageIndex::new())),
            cache_domain: Arc::new(Mutex::new(None)),
            file: None,
            name: self.name.clone(),
            shared: false,
        })
    }

    pub fn is_anonymous(&self) -> bool {
        self.file.is_none()
    }

    pub(super) fn mincore_location(&self) -> Option<&axfs_ng_vfs::Location> {
        self.file.as_ref().map(|(file, ..)| file.location())
    }

    pub(crate) fn page_cache_resident(&self, va: VirtAddr) -> bool {
        let Some((FileBackend::Cached(cache), file_vaddr_base, file_start, file_end)) = &self.file
        else {
            return false;
        };
        let relative = va.as_usize().saturating_sub(file_vaddr_base.as_usize()) as u64;
        let Some(offset) = file_start.checked_add(relative) else {
            return false;
        };
        if file_end.is_some_and(|end| offset >= end) {
            return false;
        }
        let Ok(page) = u32::try_from(offset / PAGE_SIZE_4K as u64) else {
            return false;
        };
        cache.is_page_cached(page)
    }

    pub(crate) fn willneed_prefetch_lease(
        &self,
        range: VirtAddrRange,
    ) -> Option<super::CachedFilePrefetchLease> {
        let Some((FileBackend::Cached(cache), file_vaddr_base, file_start, file_end)) = &self.file
        else {
            return None;
        };
        if range.is_empty() || range.end <= *file_vaddr_base {
            return None;
        }
        let effective_start = range.start.max(*file_vaddr_base);
        let rel_start = (effective_start.as_usize() - file_vaddr_base.as_usize()) as u64;
        let rel_end = (range.end.as_usize() - file_vaddr_base.as_usize()) as u64;
        let byte_start = file_start.checked_add(rel_start)?;
        let mut byte_end = file_start.saturating_add(rel_end);
        if let Some(limit) = *file_end {
            byte_end = byte_end.min(limit);
        }
        if byte_start >= byte_end {
            return None;
        }
        let start_pn_u64 = byte_start / PAGE_SIZE_4K as u64;
        let end_pn_u64 = byte_end.div_ceil(PAGE_SIZE_4K as u64);
        if start_pn_u64 >= u64::from(u32::MAX) {
            return None;
        }
        let start_pn = start_pn_u64 as u32;
        let end_pn = end_pn_u64.min(u64::from(u32::MAX)) as u32;
        super::CachedFilePrefetchLease::new(cache.clone(), start_pn, end_pn)
    }

    pub fn with_start(&self, new_start: VirtAddr) -> StarryResult<Self> {
        let mut relocated = self.clone();
        if let Some((_, virtual_base, ..)) = &mut relocated.file {
            // Move immutable file coordinates by the same signed displacement
            // as this fragment, preserving both split offsets and ELF prefixes.
            let delta = new_start.as_usize() as i128 - self.start.as_usize() as i128;
            let base = usize::try_from(virtual_base.as_usize() as i128 + delta)
                .map_err(|_| StarryError::InvalidInput)?;
            *virtual_base = VirtAddr::from(base);
        }
        relocated.start = new_start;
        Ok(relocated)
    }

    pub(crate) fn for_extent(&self, size: usize) -> StarryResult<Self> {
        if size == 0 || !size.is_multiple_of(PAGE_SIZE_4K) {
            return Err(StarryError::InvalidInput);
        }
        Ok(self.clone())
    }

    fn validate_materialized_leaf_range(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        validate_occupied_leaf_range(range, None, pt)
    }

    fn rss_kind_for_fault(&self, access_flags: MappingFlags) -> RssKind {
        let is_file = self.file.is_some();
        let is_read = !access_flags.contains(MappingFlags::WRITE);
        if is_file && is_read {
            RssKind::File
        } else {
            RssKind::Anon
        }
    }

    /// PTE flags applied by [`super::MappingOperation::protect`].
    ///
    /// Every private (Cow) mapping — file-backed AND anonymous — keeps its PTEs
    /// read-only after `mprotect(+W)`, so the first store faults into
    /// [`Self::handle_cow_fault`], which COW-breaks a shared frame (refcount > 1,
    /// after fork: copy + remap + drop the shared ref) or simply re-enables write
    /// on an exclusive frame (refcount == 1). Without this an anonymous COW-shared
    /// page got a writable PTE on the shared frame with no break, so a store in one
    /// forked process was visible in the other (inter-process corruption). File-backed
    /// mappings additionally use the deferred fault for RSS reclassify.
    pub(super) fn pte_flags_for_protect(&self, new_flags: MappingFlags) -> MappingFlags {
        if new_flags.contains(MappingFlags::WRITE) {
            new_flags - MappingFlags::WRITE
        } else {
            new_flags
        }
    }

    /// PTE flags for fault-in of file-backed private pages.
    ///
    /// Read faults keep PTEs read-only so the first store still faults into
    /// [`Self::handle_cow_fault`] for RSS reclassify (Linux `PAGE_COPY` path).
    fn pte_flags_for_fault_in(
        &self,
        vma_flags: MappingFlags,
        access_flags: MappingFlags,
        page: &PageObject,
    ) -> MappingFlags {
        if ZeroPage::owns(page)
            || (self.file.is_some() && !access_flags.contains(MappingFlags::WRITE))
        {
            vma_flags - MappingFlags::WRITE
        } else {
            vma_flags
        }
    }

    fn discard_pending_page(&self, page: &Arc<PageObject>) {
        if let Err(error) = self.discard_pending_index_entry(page) {
            warn!(
                "failed to discard pending COW page {:?}: {error}",
                page.frame().paddr()
            );
        }
    }

    pub(super) fn cancel_page_publication(&self, page: &Arc<PageObject>) -> StarryResult {
        self.discard_pending_index_entry(page)
    }

    fn rollback_owner(&self, page: Arc<PageObject>) -> CowRollbackOwner {
        CowRollbackOwner {
            pages: self.pages.clone(),
            page,
            cache_domain: self.cache_domain.lock().clone(),
        }
    }

    fn discard_pending_index_entry(&self, page: &Arc<PageObject>) -> StarryResult {
        pages_drain(&self.pages);
        if ZeroPage::owns(page) {
            return Ok(());
        }
        if let Some(source) = page.frame().provider::<CachedFilePage>() {
            let domain = self
                .cache_domain
                .lock()
                .clone()
                .ok_or(StarryError::BadState)?;
            return domain.cancel_page_publication(source.page_number, page);
        }
        let retired = {
            let mut pages = self.pages.lock_irqsave();
            pages.discard_pending(page)?
        };
        // Teardown releases its holder at once (still outside the IRQ-saving
        // index guard): the rollback contract checks the holder is gone right
        // after confirm_restored_mapping_owners, so it must not wait for a
        // later safe-point drain.
        drop(retired);
        Ok(())
    }

    fn insert_pending_page(&self, page: &Arc<PageObject>) -> StarryResult {
        pages_drain(&self.pages);
        loop {
            let capacity = {
                let pages = self.pages.lock_irqsave();
                pages.insert_reservation_capacity(page)?
            };
            let mut reservation = CowPageIndexReservation::try_with_capacity(capacity)?;
            let result = {
                let mut pages = self.pages.lock_irqsave();
                pages.insert_pending_reserved(page, &mut reservation)
            };
            // This owns both replaced storage and expired Weak entries.
            // Neither is allowed to reach its allocator destructor under the
            // IRQ-saving index guard, so both are deferred through the
            // graveyard and only destroyed at the next safe-point drain.
            pages_bury(&self.pages, reservation);
            match result {
                Ok(()) => return Ok(()),
                Err(CowPageIndexInsertError::StaleReservation) => continue,
                Err(CowPageIndexInsertError::Invalid(error)) => return Err(error),
            }
        }
    }

    pub(super) fn prepare_swap_fault(
        &self,
        address: VirtAddr,
        flags: MappingFlags,
        stored: &super::super::swap::SwapPage,
    ) -> StarryResult<FaultMaterialization> {
        if self.file.is_some() || self.shared || self.page_size != PAGE_SIZE_4K {
            return Err(StarryError::BadState);
        }
        let frame = alloc_frame(true, PAGE_SIZE_4K)?;
        // SAFETY: this is the unique fresh allocation; the lease owns release.
        let lease = unsafe { FrameLease::owned(frame, PAGE_SIZE_4K) };
        // SAFETY: alloc_frame(true, ...) initialized every byte before this
        // slice is formed. No PTE or provider index exposes the owned frame;
        // decode failure drops the lease without publishing partial contents.
        let destination =
            unsafe { slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), PAGE_SIZE_4K) };
        stored.read_into(destination)?;
        let page = self.index_new_frame(lease, RssKind::Anon)?;
        let owner = PreparedPteOwner::installed(
            address,
            frame,
            PAGE_SIZE_4K,
            page,
            Some(RssKind::Anon),
            ProviderPublication::Pending,
        );
        Ok(FaultMaterialization::with_owner(1, owner, flags))
    }

    fn prepare_zero_page(&self) -> StarryResult<Arc<PageObject>> {
        if let Some(page) = self.pages.lock_irqsave().zero_page.clone() {
            return Ok(page);
        }
        let prepared = ZeroPage::object()?;
        let page = {
            let mut pages = self.pages.lock_irqsave();
            pages
                .zero_page
                .get_or_insert_with(|| prepared.clone())
                .clone()
        };
        // A competing initializer's unused object is destroyed after IRQs are
        // restored, just like a discarded private-frame reservation.
        drop(prepared);
        Ok(page)
    }

    fn alloc_new_frame(
        &self,
        zeroed: bool,
        resident_kind: RssKind,
    ) -> StarryResult<Arc<PageObject>> {
        self.alloc_new_frame_sized(zeroed, resident_kind, self.page_size)
    }

    fn alloc_new_frame_sized(
        &self,
        zeroed: bool,
        resident_kind: RssKind,
        size: usize,
    ) -> StarryResult<Arc<PageObject>> {
        if size < PAGE_SIZE_4K || !size.is_power_of_two() {
            return Err(StarryError::InvalidInput);
        }
        let frame = { alloc_frame(zeroed, size)? };
        // SAFETY: alloc_frame returned this unique allocation with the same
        // size, and the lease takes over its only release duty.
        self.index_new_frame(unsafe { FrameLease::owned(frame, size) }, resident_kind)
    }

    fn index_new_frame(
        &self,
        frame: FrameLease,
        resident_kind: RssKind,
    ) -> StarryResult<Arc<PageObject>> {
        let page = PageObject::new_present_with_resident_kind(
            PageId::allocate(),
            frame,
            Some(resident_kind),
        );
        // The source-local index owns this page only while the PTE/slot pair
        // is prepared. The returned typed materialization publishes the slot
        // before downgrading this entry to Weak, so there is no second mapping
        // owner.
        self.insert_pending_page(&page)?;
        Ok(page)
    }

    fn alloc_new_at(
        &self,
        vaddr: VirtAddr,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<Arc<PageObject>> {
        self.alloc_new_at_sized(vaddr, self.page_size, flags, access_flags, pt)
    }

    fn alloc_new_at_sized(
        &self,
        vaddr: VirtAddr,
        leaf_size: usize,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<Arc<PageObject>> {
        let page = self.prepare_new_at_sized(vaddr, leaf_size, access_flags)?;
        let frame = page.frame().paddr();
        let pte_flags = self.pte_flags_for_fault_in(flags, access_flags, &page);
        page.prepare_executable_mapping(frame, leaf_size, pte_flags);
        if let Err(err) = pt.map_page(vaddr, frame, leaf_size, pte_flags) {
            self.discard_pending_page(&page);
            return Err(err.into());
        }
        Ok(page)
    }

    /// Allocates and fills one private fault page without publishing a PTE.
    ///
    /// The returned page remains Pending in the source-local index until the
    /// address-space mutation publishes its MappingSlot. This is the same
    /// prepare/apply split Linux uses when it allocates a COW folio before
    /// taking the page-table lock.
    fn prepare_new_at_sized(
        &self,
        vaddr: VirtAddr,
        leaf_size: usize,
        access_flags: MappingFlags,
    ) -> StarryResult<Arc<PageObject>> {
        let kind = self.rss_kind_for_fault(access_flags);
        let Some((file, file_vaddr_base, file_start, file_end)) = &self.file else {
            if !self.shared
                && leaf_size == PAGE_SIZE_4K
                && !access_flags.contains(MappingFlags::WRITE)
            {
                return self.prepare_zero_page();
            }
            return self.alloc_new_frame_sized(true, kind, leaf_size);
        };
        if leaf_size < PAGE_SIZE_4K || !leaf_size.is_power_of_two() {
            return Err(StarryError::InvalidInput);
        }
        let frame = { alloc_frame(false, leaf_size)? };
        // SAFETY: this unique allocation is not indexed or mapped. The lease
        // releases it on every error before an initialized PageObject exists.
        let lease = unsafe { FrameLease::owned(frame, leaf_size) };
        // SAFETY: the lease exclusively owns this writable direct-map range;
        // MaybeUninit does not assert validity of the allocator's contents.
        let buf = unsafe {
            slice::from_raw_parts_mut(
                phys_to_virt(frame).as_mut_ptr().cast::<MaybeUninit<u8>>(),
                leaf_size,
            )
        };
        // vaddr can be smaller than file_vaddr_base (at most 1 page) due to
        // non-aligned mappings; compute page-internal write offset accordingly.
        // The mapping invariant is: a virtual address `V` corresponds to
        // file offset `file_start + (V - file_vaddr_base)`. The file-backed
        // bytes of this page begin at buf[start] (= virtual address
        // `file_vaddr_base` when the page starts below it, i.e. the
        // unaligned first page), which therefore reads from `file_start`.
        // `saturating_sub` yields exactly that: 0 when vaddr < file_vaddr_base
        // (read from file_start) and the positive delta otherwise. Do NOT
        // subtract the gap here — doing so reads the segment's bytes from
        // the wrong offset and corrupts e.g. the dynamic linker's
        // .dynamic/GOT, making ld-musl jump to a null pointer.
        let start = file_vaddr_base.as_usize().saturating_sub(vaddr.as_usize());
        if start >= leaf_size {
            return Err(StarryError::InvalidInput);
        }

        let relative = vaddr.as_usize().saturating_sub(file_vaddr_base.as_usize());
        let file_read_offset = (*file_start)
            .checked_add(relative as u64)
            .ok_or(StarryError::InvalidInput)?;
        let available = buf
            .len()
            .checked_sub(start)
            .ok_or(StarryError::InvalidInput)?;
        let max_read = cow_file_max_read(file, *file_end, file_read_offset, available)?;
        let filled = {
            let mut destination = BorrowedBuf::from(&mut buf[start..start + max_read]);
            file.read_buf_at(destination.unfilled(), file_read_offset)?;
            destination.len()
        };
        // File I/O owns the filled bytes. Clear only the unaligned prefix
        // and unread suffix before publishing the frame in the page index.
        buf[..start].fill(MaybeUninit::new(0));
        buf[start + filled..].fill(MaybeUninit::new(0));
        self.index_new_frame(lease, kind)
    }

    fn rollback_new_pages(
        &self,
        pages: &mut Vec<(VirtAddr, Arc<PageObject>)>,
        range: VirtAddrRange,
        context: MappingMutationContext,
        pt: &mut PageTable,
    ) {
        let complete = rollback_live_mapped_pages(
            pt,
            pages
                .iter()
                .rev()
                .map(|(vaddr, page)| (*vaddr, page.frame().paddr(), self.page_size)),
            range,
            context,
        );
        if complete {
            for (_, page) in pages.drain(..).rev() {
                self.discard_pending_page(&page);
            }
        } else {
            // A stale translation or surviving PTE may still refer to any of
            // these frames. Keep both the frame and registry owner alive.
            core::mem::forget(core::mem::take(pages));
        }
    }

    /// Fill a run of consecutive not-mapped FILE-backed pages with a single
    /// `read_at` (readahead), then allocate + map each page.
    fn alloc_file_run(
        &self,
        space_id: AddressSpaceId,
        run: &[VirtAddr],
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        let mut materialization = PteMaterialization::with_capacity(run.len())?;
        let rollback_size = run
            .len()
            .checked_mul(self.page_size)
            .ok_or(StarryError::InvalidInput)?;
        let rollback_range = VirtAddrRange::try_from_start_size(run[0], rollback_size)
            .ok_or(StarryError::InvalidInput)?;
        let rollback_context = MappingMutationContext::for_rollback(run.len())?;
        // Keep bulk copying for unregistered exec preparation, direct files,
        // and unaligned ELF segments. Only a registered MM can be reached by
        // the shared cache endpoint when backing mappings are invalidated.
        let cache_read_pin = if matches!(
            self.private_cached_offset(run[0], self.page_size, access_flags),
            Ok(Some((_, offset, _))) if offset.is_multiple_of(PAGE_SIZE_4K as u64)
        ) {
            match pin_mm_for_rmap(space_id) {
                Ok(pin) => Some(pin),
                Err(RmapMmLookupError::Gone) => None,
                Err(RmapMmLookupError::Busy) => return Err(StarryError::ResourceBusy),
            }
        } else {
            None
        };
        if let Some(cache_read_pin) = cache_read_pin {
            let mut mapped = Vec::new();
            mapped
                .try_reserve(run.len())
                .map_err(|_| StarryError::NoMemory)?;
            for &addr in run {
                let prepared = self.prepare_read_cache_page(
                    space_id,
                    Some(&cache_read_pin),
                    addr,
                    self.page_size,
                    access_flags,
                );
                let page = match prepared {
                    Ok(Some(page)) => {
                        let pte_flags = self.pte_flags_for_fault_in(flags, access_flags, &page);
                        page.prepare_executable_mapping(
                            page.frame().paddr(),
                            self.page_size,
                            pte_flags,
                        );
                        let deposit = pt
                            .plan_map_page(addr, self.page_size)
                            .and_then(|plan| plan.prepare(page.frame().paddr(), pte_flags));
                        let deposit = match deposit {
                            Ok(deposit) => deposit,
                            Err(error) => {
                                self.discard_pending_page(&page);
                                self.rollback_new_pages(
                                    &mut mapped,
                                    rollback_range,
                                    rollback_context,
                                    pt,
                                );
                                return Err(error.into());
                            }
                        };
                        let mut deposit = Some(deposit);
                        let applied = self.with_current_page_backing(&page, || {
                            match pt.try_map_page_with(
                                deposit
                                    .take()
                                    .expect("prepared read page owns its map deposit"),
                            ) {
                                Ok(()) => Ok(()),
                                Err(failure) => {
                                    let (error, returned) = failure.into_parts();
                                    deposit = Some(returned);
                                    Err(error)
                                }
                            }
                        });
                        // Loser page tables are released outside cache exclusion.
                        drop(deposit);
                        match applied {
                            Ok(Some(())) => Ok(page),
                            Ok(None) => {
                                self.discard_pending_page(&page);
                                Err(StarryError::ResourceBusy)
                            }
                            Err(error) => {
                                self.discard_pending_page(&page);
                                Err(error.into())
                            }
                        }
                    }
                    Ok(None) => self.alloc_new_at(addr, flags, access_flags, pt),
                    Err(error) => Err(error),
                };
                let page = match page {
                    Ok(page) => page,
                    Err(error) => {
                        self.rollback_new_pages(&mut mapped, rollback_range, rollback_context, pt);
                        return Err(error);
                    }
                };
                materialization.push(PreparedPteOwner::installed(
                    addr,
                    page.frame().paddr(),
                    self.page_size,
                    page.clone(),
                    page.resident_kind(),
                    ProviderPublication::Pending,
                ));
                mapped.push((addr, page));
            }
            materialization.set_satisfied_pages(run.len());
            return Ok(materialization);
        }
        let Some((file, file_vaddr_base, file_start, file_end)) = &self.file else {
            let mut mapped = Vec::new();
            mapped
                .try_reserve(run.len())
                .map_err(|_| StarryError::NoMemory)?;
            for &addr in run {
                let page = match self.alloc_new_at(addr, flags, access_flags, pt) {
                    Ok(page) => page,
                    Err(error) => {
                        self.rollback_new_pages(&mut mapped, rollback_range, rollback_context, pt);
                        return Err(error);
                    }
                };
                materialization.push(PreparedPteOwner::installed(
                    addr,
                    page.frame().paddr(),
                    self.page_size,
                    page.clone(),
                    page.resident_kind(),
                    ProviderPublication::Pending,
                ));
                mapped.push((addr, page));
            }
            materialization.set_satisfied_pages(run.len());
            return Ok(materialization);
        };
        let ps = self.page_size;
        let v0 = run[0];
        if v0.as_usize() < file_vaddr_base.as_usize() {
            let mut mapped = Vec::new();
            mapped
                .try_reserve(run.len())
                .map_err(|_| StarryError::NoMemory)?;
            for &addr in run {
                let page = match self.alloc_new_at(addr, flags, access_flags, pt) {
                    Ok(page) => page,
                    Err(error) => {
                        self.rollback_new_pages(&mut mapped, rollback_range, rollback_context, pt);
                        return Err(error);
                    }
                };
                materialization.push(PreparedPteOwner::installed(
                    addr,
                    page.frame().paddr(),
                    self.page_size,
                    page.clone(),
                    page.resident_kind(),
                    ProviderPublication::Pending,
                ));
                mapped.push((addr, page));
            }
            materialization.set_satisfied_pages(run.len());
            return Ok(materialization);
        }
        let n = run.len();
        let total = n.checked_mul(ps).ok_or(StarryError::InvalidInput)?;
        let file_read_offset = file_start
            .checked_add((v0.as_usize() - file_vaddr_base.as_usize()) as u64)
            .ok_or(StarryError::InvalidInput)?;
        let max_read = cow_file_max_read(file, *file_end, file_read_offset, total)?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(total)
            .map_err(|_| StarryError::NoMemory)?;
        buf.resize(total, 0);
        if max_read > 0 {
            let mut destination = BorrowedBuf::from(&mut buf[..max_read]);
            file.read_buf_at(destination.unfilled(), file_read_offset)?;
        }
        let kind = self.rss_kind_for_fault(access_flags);
        let mut mapped_pages = Vec::new();
        mapped_pages
            .try_reserve(n)
            .map_err(|_| StarryError::NoMemory)?;
        for (k, &addr) in run.iter().enumerate() {
            let page = match self.alloc_new_frame(false, kind) {
                Ok(page) => page,
                Err(error) => {
                    self.rollback_new_pages(
                        &mut mapped_pages,
                        rollback_range,
                        rollback_context,
                        pt,
                    );
                    return Err(error);
                }
            };
            let frame = page.frame().paddr();
            let Some(chunk_start) = k.checked_mul(ps) else {
                self.discard_pending_page(&page);
                self.rollback_new_pages(&mut mapped_pages, rollback_range, rollback_context, pt);
                return Err(StarryError::InvalidInput);
            };
            let Some(chunk_end) = chunk_start.checked_add(ps) else {
                self.discard_pending_page(&page);
                self.rollback_new_pages(&mut mapped_pages, rollback_range, rollback_context, pt);
                return Err(StarryError::InvalidInput);
            };
            let dst = unsafe { slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), ps) };
            dst.copy_from_slice(&buf[chunk_start..chunk_end]);
            let pte_flags = self.pte_flags_for_fault_in(flags, access_flags, &page);
            page.prepare_executable_mapping(frame, self.page_size, pte_flags);
            if let Err(err) = pt.map_page(addr, frame, self.page_size, pte_flags) {
                self.discard_pending_page(&page);
                self.rollback_new_pages(&mut mapped_pages, rollback_range, rollback_context, pt);
                return Err(err.into());
            }
            materialization.push(PreparedPteOwner::installed(
                addr,
                frame,
                self.page_size,
                page.clone(),
                page.resident_kind(),
                ProviderPublication::Pending,
            ));
            mapped_pages.push((addr, page));
        }
        materialization.set_satisfied_pages(n);
        Ok(materialization)
    }

    fn handle_cow_fault(
        &self,
        space_id: AddressSpaceId,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        leaf_size: usize,
        vma_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PreparedPteOwner> {
        // Fast path: decide frame exclusivity AND flip the write bit in one
        // `mapping_graph` critical section.  The previous unlock-to-flip gap
        // between `prepare_cow_fault`'s `exclusively_mapped_by` and this
        // function's `protect_page` let a concurrent fork/reap publish or
        // detach another address space's reverse-mapping key in between, so
        // two address spaces could hold writable PTEs to one frame
        // (double-sided single-frame corruption).  When the gate declines,
        // the copy fallback below is always correct.
        if leaf_size >= PAGE_SIZE_4K
            && leaf_size.is_power_of_two()
            && let Some(page) = self.page_object_for_frame(paddr)
        {
            let zero = ZeroPage::owns(&page);
            let cached_source = page.frame().provider::<CachedFilePage>();
            if !zero && cached_source.is_none() {
                let flipped = page.try_exclusive_write_flip(space_id, || {
                    // Preserve the original ordering: publish CPU-written
                    // bytes before the write-enable becomes visible.
                    page.prepare_executable_mapping(paddr, leaf_size, vma_flags);
                    pt.protect_page(vaddr, vma_flags)
                        .map(|installed| installed == leaf_size)
                        .unwrap_or(false)
                });
                if flipped {
                    let resident_kind =
                        if self.file.is_some() && vma_flags.contains(MappingFlags::WRITE) {
                            Some(RssKind::Anon)
                        } else {
                            page.resident_kind()
                        };
                    return Ok(PreparedPteOwner::updated(
                        vaddr,
                        paddr,
                        leaf_size,
                        page.clone(),
                        resident_kind,
                    ));
                }
            }
        }

        // Copy path (shared / zero / cached source / gate declined): unchanged
        // semantics.  The unlocked `Updated` decision is disabled here because
        // the gate above already made that decision atomically; re-deciding
        // without the graph lock would reopen the window just closed.
        let owner = self.prepare_cow_fault_copy(space_id, vaddr, paddr, leaf_size, vma_flags)?;
        owner
            .page
            .prepare_executable_mapping(owner.paddr, leaf_size, vma_flags);
        let apply_result = pt.remap_page(vaddr, owner.paddr, vma_flags);
        match apply_result {
            Ok(installed_size) if installed_size == leaf_size => Ok(owner),
            Ok(_) => {
                if owner.provider_publication == ProviderPublication::Pending {
                    self.discard_pending_page(&owner.page);
                }
                Err(StarryError::BadState)
            }
            Err(error) => {
                if owner.provider_publication == ProviderPublication::Pending {
                    self.discard_pending_page(&owner.page);
                }
                Err(error.into())
            }
        }
    }

    /// Batch/populate flow: the PTE write-enable is applied later by the
    /// outer mutation gate, so the `Updated` decision cannot be fused with
    /// the flip here and keeps its historical unlocked check.  The single
    /// fault flow (`handle_cow_fault`) fuses both under
    /// `PageObject::try_exclusive_write_flip`.
    fn prepare_cow_fault(
        &self,
        space_id: AddressSpaceId,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        leaf_size: usize,
        vma_flags: MappingFlags,
    ) -> StarryResult<PreparedPteOwner> {
        self.prepare_cow_fault_inner(space_id, vaddr, paddr, leaf_size, vma_flags, true)
    }

    /// Copy-only variant used by `handle_cow_fault`'s post-gate fallback: the
    /// atomic gate already decided the `Updated` outcome, so a second unlocked
    /// exclusivity decision here would reopen the decide/act window.
    fn prepare_cow_fault_copy(
        &self,
        space_id: AddressSpaceId,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        leaf_size: usize,
        vma_flags: MappingFlags,
    ) -> StarryResult<PreparedPteOwner> {
        self.prepare_cow_fault_inner(space_id, vaddr, paddr, leaf_size, vma_flags, false)
    }

    fn prepare_cow_fault_inner(
        &self,
        space_id: AddressSpaceId,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        leaf_size: usize,
        vma_flags: MappingFlags,
        allow_exclusive_update: bool,
    ) -> StarryResult<PreparedPteOwner> {
        let page = self
            .page_object_for_frame(paddr)
            .ok_or(StarryError::BadAddress)?;
        // A live zero-fill PTE always keeps one mapping reference on its zero
        // page; zero with none left is an obsolete plan's stale identity, and
        // the copy path below would replace the current mapping with a fresh
        // zero frame. Reject it so the caller retries against live state.
        if ZeroPage::owns(&page) && page.mapping_refs() == 0 {
            return Err(StarryError::BadState);
        }
        // A non-zero PTE can outlive a transient/rebuilding reverse-mapping
        // graph during THP split publication.  In that case do not reject the
        // fault; the copy path below restores a valid independent page.
        if leaf_size < PAGE_SIZE_4K || !leaf_size.is_power_of_two() {
            return Err(StarryError::BadState);
        }
        let zero = ZeroPage::owns(&page);
        let cached_source = page.frame().provider::<CachedFilePage>();
        if allow_exclusive_update
            && !zero
            && cached_source.is_none()
            && page.exclusively_mapped_by(space_id)
        {
            let resident_kind = if self.file.is_some() && vma_flags.contains(MappingFlags::WRITE) {
                Some(RssKind::Anon)
            } else {
                page.resident_kind()
            };
            return Ok(PreparedPteOwner::updated(
                vaddr,
                paddr,
                leaf_size,
                page.clone(),
                resident_kind,
            ));
        }

        let new_page = self.alloc_new_frame_sized(zero, RssKind::Anon, leaf_size)?;
        let new_frame = new_page.frame().paddr();
        if !zero {
            if let Some(source) = cached_source {
                // SAFETY: new_page owns an unpublished, exclusive 4 KiB frame.
                // The source capability retains storage and serializes copies
                // against kernel buffered writes without taking cache/MM locks.
                let destination = unsafe {
                    slice::from_raw_parts_mut::<MaybeUninit<u8>>(
                        phys_to_virt(new_frame).as_mut_ptr().cast(),
                        leaf_size,
                    )
                };
                if let Err(error) = source
                    .backing
                    .copy_to(BorrowedBuf::from(destination).unfilled())
                {
                    self.discard_pending_page(&new_page);
                    return Err(error.into());
                }
            } else {
                // SAFETY: the retained source page stays alive through the copy;
                // the destination is an unpublished, distinct owned allocation.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        phys_to_virt(paddr).as_ptr(),
                        phys_to_virt(new_frame).as_mut_ptr(),
                        leaf_size,
                    );
                }
            }
        }
        // The enclosing address-space transaction replaces the MappingSlot,
        // records the old PageObject in its retire batch, and performs the
        // tagged TLB acknowledgement.  This backend must not run a second
        // shootdown or release an independent physical-address reference.

        Ok(PreparedPteOwner::replaced(
            vaddr,
            new_frame,
            leaf_size,
            new_page,
            Some(RssKind::Anon),
            ProviderPublication::Pending,
        ))
    }

    /// Unmap one resident page. MappingSlot owns resident classification; the
    /// backend only retires the registry reference after the PTE is cleared.
    fn unmap_page(
        &self,
        addr: VirtAddr,
        context: &mut super::MappingMutationContext,
        pt: &mut PageTable,
    ) -> StarryResult {
        // Inspect the occupied leaf before changing it.  Calling
        // `unmap_page` first and checking its size afterwards could silently
        // remove a huge mapping when a stale backend descriptor disagreed
        // with the materialized page table.
        let (expected_frame, _expected_flags, expected_size) = match pt.query(addr) {
            Ok(mapping) => mapping,
            Err(PagingError::NotMapped) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if expected_size < PAGE_SIZE_4K || !expected_size.is_power_of_two() {
            return Err(StarryError::BadState);
        }
        let rollback_owner = if context.backend_owners_deferred() {
            None
        } else {
            self.page_object_for_frame(expected_frame)
                .filter(|page| page.mapping_refs() == 0)
                .map(|page| self.rollback_owner(page))
        };
        let (frame, _flags, page_size, deferred) =
            pt.unmap_page_deferred(addr).map_err(StarryError::from)?;
        context.record_unmap(deferred);
        if let Some(owner) = rollback_owner {
            context.defer_cow_cleanup(owner);
        }
        if page_size != expected_size || frame != expected_frame {
            // This indicates a concurrent or corrupted page-table update.  A
            // caller holding the address-space gate will mark NeedsRepair;
            // never release either frame under an identity mismatch.
            return Err(StarryError::BadState);
        }
        // Removing the software PTE is not enough to retire its frame.  The
        // address-space owner detaches the MappingSlot only after this step;
        // rollback/teardown callers without a receipt still invalidate before
        // that unique mapping owner is released.
        Ok(())
    }

    pub fn file_info(&self) -> StarryResult<MappingFileInfo> {
        let source = self
            .file
            .as_ref()
            .map(|(file, file_vaddr_base, file_start, ..)| (file, *file_vaddr_base, *file_start));
        if let Some((file, file_vaddr_base, file_start)) = source {
            // Same invariant as `alloc_new_at`: a virtual address maps to
            // `file_start + (vaddr - file_vaddr_base)`, clamped to file_start
            // for the unaligned first page (where self.start < file_vaddr_base).
            let relative = self
                .start
                .as_usize()
                .saturating_sub(file_vaddr_base.as_usize()) as u64;
            let offset = file_start
                .checked_add(relative)
                .ok_or(StarryError::InvalidInput)?;
            let offset =
                align_down_4k(usize::try_from(offset).map_err(|_| StarryError::InvalidInput)?)
                    as u64;
            return super::file::mapping_file_info(file.location(), offset, self.shared);
        }
        if let Some(name) = &self.name {
            return Ok(MappingFileInfo {
                path: name.clone(),
                offset: None,
                inode: None,
                dev: None,
                shared: self.shared,
            });
        }
        Err(StarryError::InvalidInput)
    }
}

fn allocate_transparent_fault_with<T>(
    preferred_start: VirtAddr,
    fault_address: VirtAddr,
    preferred_size: usize,
    mut allocate: impl FnMut(VirtAddr, usize) -> StarryResult<T>,
) -> StarryResult<(VirtAddr, usize, T)> {
    match allocate(preferred_start, preferred_size) {
        Ok(value) => Ok((preferred_start, preferred_size, value)),
        Err(StarryError::NoMemory) => {
            let base = fault_address.align_down_4k();
            allocate(base, PAGE_SIZE_4K).map(|value| (base, PAGE_SIZE_4K, value))
        }
        Err(error) => Err(error),
    }
}

struct CowChildCloneTransaction<'a> {
    mapped_pages: Vec<(VirtAddr, PhysAddr, usize)>,
    rollback: PageTableCowCloneRollback<'a>,
    committed: bool,
}

impl<'a> CowChildCloneTransaction<'a> {
    fn new(child_page_table: &'a mut PageTable, capacity: usize) -> StarryResult<Self> {
        let mut mapped_pages = Vec::new();
        mapped_pages
            .try_reserve_exact(capacity)
            .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            mapped_pages,
            rollback: PageTableCowCloneRollback {
                page_table: child_page_table,
            },
            committed: false,
        })
    }

    fn page_table_mut(&mut self) -> &mut PageTable {
        self.rollback.page_table
    }

    fn record_mapped_page(&mut self, vaddr: VirtAddr, paddr: PhysAddr, page_size: usize) {
        self.mapped_pages.push((vaddr, paddr, page_size));
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for CowChildCloneTransaction<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mapped_pages = core::mem::take(&mut self.mapped_pages);
        for (vaddr, paddr, page_size) in mapped_pages.into_iter().rev() {
            // The child page table is unpublished, nevertheless a local
            // speculative walk may have cached the entry. The parent
            // MappingSlot keeps the PageObject alive while this child PTE is
            // cleared and synchronously invalidated.
            if !self.rollback.rollback_page(vaddr, paddr, page_size) {
                warn!("could not confirm COW child rollback for frame {paddr:?} at {vaddr:?}");
            }
        }
    }
}

struct PageTableCowCloneRollback<'a> {
    page_table: &'a mut PageTable,
}

impl PageTableCowCloneRollback<'_> {
    fn rollback_page(
        &mut self,
        vaddr: VirtAddr,
        expected_paddr: PhysAddr,
        expected_size: usize,
    ) -> bool {
        let (pte, level) = match self.page_table.query_occupied(vaddr) {
            Ok(occupied) => occupied,
            Err(PagingError::NotMapped) => return true,
            Err(err) => {
                warn!("failed to query cloned COW page {vaddr:?} during rollback: {err}");
                return false;
            }
        };
        if self.page_table.mapping_size_for_level(level) != Some(expected_size)
            || !vaddr.is_aligned(expected_size)
            || pte.paddr(level > 1) != expected_paddr
        {
            warn!(
                "COW rollback leaf identity differs from frame {expected_paddr:?}, size \
                 {expected_size} at {vaddr:?}"
            );
            return false;
        }
        let deferred = match self.page_table.unmap_page_deferred(vaddr) {
            Ok((_, _, _, deferred)) => deferred,
            Err(err) => {
                warn!("failed to unmap cloned COW page {vaddr:?} during rollback: {err}");
                return false;
            }
        };
        // SAFETY: the child root has never been published, so no hardware
        // page-table walker can retain the detached hierarchy.
        unsafe { deferred.reclaim() };
        true
    }
}

impl MappingExecution for CowBackend {
    fn page_size(&self) -> usize {
        self.page_size
    }

    fn vma_descriptor(&self, area_start: VirtAddr) -> VmaDescriptor {
        let (source, source_offset) = if let Some((file, base, file_start, _)) = &self.file {
            let relative = area_start.as_usize().saturating_sub(base.as_usize());
            let offset = file_start.checked_add(relative as u64).unwrap_or(u64::MAX);
            // `inode` is a stable VFS identity and, unlike an `Arc` address,
            // remains meaningful after a mapping is cloned or relocated.  A
            // mount-specific epoch can be added by the filesystem adapter
            // without changing this VMA-facing contract.
            let file_id = file.location().inode();
            (
                MappingSource::File(FileSource {
                    file_id,
                    epoch: 0,
                    shared: false,
                }),
                PageOffset::new(
                    usize::try_from(offset).unwrap_or(usize::MAX) & !(PAGE_SIZE_4K - 1),
                ),
            )
        } else {
            (MappingSource::Anonymous(AnonymousSource), PageOffset::ZERO)
        };
        VmaDescriptor {
            mapping: self.mapping_id,
            source,
            page_policy: if self.file.is_none() && self.page_size == PAGE_SIZE_4K {
                PageSizePolicy::TRANSPARENT_2M
            } else {
                PageSizePolicy::for_size(self.page_size)
            },
            source_offset,
        }
    }

    fn map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        _pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        debug!("Cow::map: {range:?} {flags:?}",);
        let _ = flags;
        Ok(PteMaterialization::empty())
    }

    fn validate_map(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        // A private VMA keeps its THP policy when Linux splits or carves the
        // logical mapping at a base-page boundary.  The policy controls later
        // fault allocation; it does not make every VMA extent 2 MiB aligned.
        // Validate the currently empty materialized view at PTE granularity so
        // a partial mremap can publish a 4 KiB VMA that still prefers THP for
        // future fully aligned, completely empty policy units.
        if range.is_empty() || !range.start.is_aligned_4k() || !range.end.is_aligned_4k() {
            return false;
        }
        pt.walk_occupied_range(range.start, range.end)
            .next()
            .is_none()
    }

    fn on_protect(
        &self,
        _range: VirtAddrRange,
        new_flags: MappingFlags,
        _pt: &mut PageTable,
    ) -> StarryResult {
        let _ = new_flags;
        Ok(())
    }

    fn validate_protect(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        self.validate_materialized_leaf_range(range, pt)
    }

    fn validate_unmap(&self, range: VirtAddrRange, pt: &PageTable) -> bool {
        self.validate_materialized_leaf_range(range, pt)
    }

    fn unmap(
        &self,
        range: VirtAddrRange,
        context: &mut super::MappingMutationContext,
        pt: &mut PageTable,
    ) -> StarryResult {
        debug!("Cow::unmap: {range:?}");
        if context.backend_owners_deferred() {
            pt.unmap_range_deferred(range.start..range.end, |tables| {
                context.record_unmap(tables)
            })?;
            return Ok(());
        }
        for (leaf_start, _) in occupied_leaf_ranges(range, pt)? {
            self.unmap_page(leaf_start, context, pt)?;
        }
        Ok(())
    }

    fn prepare_fault(
        &self,
        space_id: AddressSpaceId,
        mm_pin: Option<&MmPin>,
        request: PopulateRequest,
        flags: MappingFlags,
        access_flags: MappingFlags,
        preimage: FaultPteSnapshot,
    ) -> StarryResult<FaultMaterialization> {
        let range = request.range();
        let preferred_leaf_size = request.preferred_leaf_size();
        let transparent_huge_fault = self.file.is_none()
            && self.page_size == PAGE_SIZE_4K
            && preferred_leaf_size == PAGE_SIZE_2M
            && request.fault_address().is_some()
            && request.fallback() == FaultFallback::BasePage
            && range.size() == PAGE_SIZE_2M
            && range.start.is_aligned(PAGE_SIZE_2M);
        let split_base_fault = self.page_size > PAGE_SIZE_4K
            && preferred_leaf_size == PAGE_SIZE_4K
            && range.size() == PAGE_SIZE_4K;
        if preferred_leaf_size != self.page_size && !transparent_huge_fault && !split_base_fault {
            return Err(StarryError::OperationNotSupported);
        }

        match preimage {
            FaultPteSnapshot::Mapped {
                paddr,
                flags: page_flags,
                page_size,
            } => {
                if page_size != preferred_leaf_size {
                    return Err(StarryError::BadState);
                }
                if access_flags.contains(MappingFlags::WRITE)
                    && !page_flags.contains(MappingFlags::WRITE)
                {
                    let owner =
                        self.prepare_cow_fault(space_id, range.start, paddr, page_size, flags)?;
                    Ok(FaultMaterialization::with_owner(1, owner, flags))
                } else {
                    Ok(FaultMaterialization::satisfied(usize::from(
                        page_flags.contains(access_flags),
                    )))
                }
            }
            FaultPteSnapshot::NotMapped => {
                let (installed_addr, installed_size, page) = if transparent_huge_fault {
                    let fault_address = request.fault_address().ok_or(StarryError::BadState)?;
                    allocate_transparent_fault_with(
                        range.start,
                        fault_address,
                        preferred_leaf_size,
                        |allocation_address, allocation_size| {
                            self.prepare_new_at_sized(
                                allocation_address,
                                allocation_size,
                                access_flags,
                            )
                        },
                    )?
                } else {
                    let page = match self.prepare_read_cache_page(
                        space_id,
                        mm_pin,
                        range.start,
                        preferred_leaf_size,
                        access_flags,
                    )? {
                        Some(page) => page,
                        None => self.prepare_new_at_sized(
                            range.start,
                            preferred_leaf_size,
                            access_flags,
                        )?,
                    };
                    (range.start, preferred_leaf_size, page)
                };
                let pte_flags = self.pte_flags_for_fault_in(flags, access_flags, &page);
                let owner = PreparedPteOwner::installed(
                    installed_addr,
                    page.frame().paddr(),
                    installed_size,
                    page.clone(),
                    page.resident_kind(),
                    ProviderPublication::Pending,
                );
                Ok(FaultMaterialization::with_owner(1, owner, pte_flags))
            }
        }
    }

    fn populate(
        &self,
        space_id: AddressSpaceId,
        request: PopulateRequest,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTable,
    ) -> StarryResult<PteMaterialization> {
        let range = request.range();
        let preferred_leaf_size = request.preferred_leaf_size();
        let transparent_huge_fault = self.file.is_none()
            && self.page_size == PAGE_SIZE_4K
            && preferred_leaf_size == PAGE_SIZE_2M
            && request.fault_address().is_some()
            && request.fallback() == FaultFallback::BasePage
            && range.size() == PAGE_SIZE_2M
            && range.start.is_aligned(PAGE_SIZE_2M);
        let split_base_fault = self.page_size > PAGE_SIZE_4K
            && preferred_leaf_size == PAGE_SIZE_4K
            && range.size() == PAGE_SIZE_4K;
        if preferred_leaf_size != self.page_size && !transparent_huge_fault && !split_base_fault {
            return Err(StarryError::OperationNotSupported);
        }

        // A PMD-mapped THP keeps its logical mapping policy after a boundary
        // operation splits it into base PTEs.  Fault the materialized 4 KiB
        // leaf, not the backend's nominal 2 MiB policy unit; Linux likewise
        // enters do_wp_page() after a PMD split and copies/reuses one subpage.
        if split_base_fault {
            let addr = range.start;
            return match pt.query(addr) {
                Ok((paddr, page_flags, PAGE_SIZE_4K)) => {
                    let mut materialization = PteMaterialization::with_capacity(1)?;
                    if access_flags.contains(MappingFlags::WRITE)
                        && !page_flags.contains(MappingFlags::WRITE)
                    {
                        materialization.push(self.handle_cow_fault(
                            space_id,
                            addr,
                            paddr,
                            PAGE_SIZE_4K,
                            flags,
                            pt,
                        )?);
                        materialization.set_satisfied_pages(1);
                    } else {
                        materialization
                            .set_satisfied_pages(usize::from(page_flags.contains(access_flags)));
                    }
                    Ok(materialization)
                }
                Err(PagingError::NotMapped) => {
                    let page =
                        self.alloc_new_at_sized(addr, PAGE_SIZE_4K, flags, access_flags, pt)?;
                    let mut materialization = PteMaterialization::with_capacity(1)?;
                    materialization.push(PreparedPteOwner::installed(
                        addr,
                        page.frame().paddr(),
                        PAGE_SIZE_4K,
                        page.clone(),
                        page.resident_kind(),
                        ProviderPublication::Pending,
                    ));
                    materialization.set_satisfied_pages(1);
                    Ok(materialization)
                }
                Ok(_) => Err(StarryError::BadState),
                Err(error) => Err(error.into()),
            };
        }
        // Batch consecutive not-mapped FILE-backed pages into one readahead read.
        let addrs: alloc::vec::Vec<VirtAddr> = pages_in(range, preferred_leaf_size)?.collect();
        let mut materialization = PteMaterialization::with_capacity(addrs.len())?;
        let mut i = 0;
        while i < addrs.len() {
            let addr = addrs[i];
            match pt.query(addr) {
                Ok((paddr, page_flags, page_size)) => {
                    if preferred_leaf_size != page_size {
                        return Err(StarryError::BadState);
                    }
                    if access_flags.contains(MappingFlags::WRITE)
                        && !page_flags.contains(MappingFlags::WRITE)
                    {
                        materialization.push(
                            self.handle_cow_fault(space_id, addr, paddr, page_size, flags, pt)?,
                        );
                        materialization.increment_satisfied(1)?;
                    } else if page_flags.contains(access_flags) {
                        materialization.increment_satisfied(1)?;
                    }
                    i += 1;
                }
                Err(PagingError::NotMapped) => {
                    if self.file.is_some() {
                        let run_start = i;
                        while i < addrs.len()
                            && matches!(pt.query(addrs[i]), Err(PagingError::NotMapped))
                        {
                            i += 1;
                        }
                        materialization.append(self.alloc_file_run(
                            space_id,
                            &addrs[run_start..i],
                            flags,
                            access_flags,
                            pt,
                        )?)?;
                    } else {
                        let (installed_addr, installed_size, page) = if transparent_huge_fault {
                            let fault_address =
                                request.fault_address().ok_or(StarryError::BadState)?;
                            allocate_transparent_fault_with(
                                addr,
                                fault_address,
                                preferred_leaf_size,
                                |allocation_address, allocation_size| {
                                    self.alloc_new_at_sized(
                                        allocation_address,
                                        allocation_size,
                                        flags,
                                        access_flags,
                                        pt,
                                    )
                                },
                            )?
                        } else {
                            let page = self.alloc_new_at_sized(
                                addr,
                                preferred_leaf_size,
                                flags,
                                access_flags,
                                pt,
                            )?;
                            (addr, preferred_leaf_size, page)
                        };
                        materialization.push(PreparedPteOwner::installed(
                            installed_addr,
                            page.frame().paddr(),
                            installed_size,
                            page.clone(),
                            page.resident_kind(),
                            ProviderPublication::Pending,
                        ));
                        materialization.increment_satisfied(1)?;
                        i += 1;
                    }
                }
                Err(_) => return Err(StarryError::BadAddress),
            }
        }
        Ok(materialization)
    }

    fn clone_map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pt: &mut PageTable,
        new_pt: &mut PageTable,
    ) -> StarryResult<(MappingOperation, PteMaterialization)> {
        let cow_flags = flags - MappingFlags::WRITE;
        let leaves =
            collect_occupied_leaves(range, old_pt, |vaddr, size, paddr, _| (vaddr, size, paddr))?;
        let capacity = leaves.len();
        let mut transaction = CowChildCloneTransaction::new(new_pt, capacity)?;
        let mut materialization = PteMaterialization::with_capacity(capacity)?;
        for (vaddr, page_size, paddr) in leaves {
            // PROT_NONE disables translation while retaining the physical
            // owner. Fork preserves private owners and their inaccessible PTEs;
            // busy cache-backed leaves that remain rebuildable from the file
            // cache are deferred during child slot publication.
            let page = self
                .page_object_for_frame(paddr)
                .ok_or(StarryError::BadState)?;
            if page.mapping_refs() == 0 {
                return Err(StarryError::BadState);
            }
            page.prepare_executable_mapping(paddr, page_size, cow_flags);
            if let Err(err) = transaction
                .page_table_mut()
                .map_page(vaddr, paddr, page_size, cow_flags)
            {
                return Err(err.into());
            }
            // The parent's slot is the strong owner until the unpublished
            // child address space reconciles and publishes its own MappingSlot.
            transaction.record_mapped_page(vaddr, paddr, page_size);
            materialization.push(PreparedPteOwner::installed(
                vaddr,
                paddr,
                page_size,
                page.clone(),
                page.resident_kind(),
                ProviderPublication::Complete,
            ));
            materialization.increment_satisfied(page_size / PAGE_SIZE_4K)?;
        }
        transaction.commit();
        Ok((MappingOperation::from_cow(self.clone()), materialization))
    }

    fn split(&mut self, align_diff: usize) -> Option<MappingOperation> {
        if align_diff == 0 || !align_diff.is_multiple_of(PAGE_SIZE_4K) {
            return None;
        }
        let mut right = self.clone();
        right.start = self.start.checked_add(align_diff)?;
        Some(MappingOperation::from_cow(right))
    }

    fn shrink_left(&mut self, shrink_size: usize) -> bool {
        if shrink_size == 0 || !shrink_size.is_multiple_of(PAGE_SIZE_4K) {
            return false;
        }
        if let Some(start) = self.start.checked_add(shrink_size) {
            self.start = start;
            true
        } else {
            false
        }
    }

    fn shrink_right(&mut self, shrink_size: usize) -> bool {
        shrink_size != 0 && shrink_size.is_multiple_of(PAGE_SIZE_4K)
    }
}

impl MappingOperation {
    pub fn new_cow(
        start: VirtAddr,
        size: usize,
        file: FileBackend,
        file_start: u64,
        file_end: Option<u64>,
        shared: bool,
    ) -> StarryResult<Self> {
        let mount_use = file.location().mountpoint().acquire_use()?;
        Ok(Self::from_cow(CowBackend {
            start: start.align_down_4k(),
            page_size: size,
            mapping_id: allocate_mapping_id(),
            pages: Arc::new(RawSpinLock::new(CowPageIndex::new())),
            cache_domain: Arc::new(Mutex::new(None)),
            file: Some((file, start, file_start, file_end)),
            name: None,
            shared,
        })
        .with_mount_use(mount_use))
    }

    pub fn new_alloc(start: VirtAddr, size: usize, name: &str) -> Self {
        Self::from_cow(CowBackend {
            start: start.align_down_4k(),
            page_size: size,
            mapping_id: allocate_mapping_id(),
            pages: Arc::new(RawSpinLock::new(CowPageIndex::new())),
            cache_domain: Arc::new(Mutex::new(None)),
            file: None,
            name: Some(name.to_string()),
            shared: false,
        })
    }
}

#[cfg(all(test, not(axtest)))]
fn cow_file_max_read_len_boundary_rules_hold_for_test() -> bool {
    // Zero-length file without an explicit end rejects any offset (offset 0 is
    // already >= file_len 0).
    matches!(cow_file_max_read_len(0, None, 0, 4096), Err(StarryError::BadAddress))
        // Offset past the file end without an explicit end is BadAddress.
        && matches!(
            cow_file_max_read_len(4096, None, 8192, 4096),
            Err(StarryError::BadAddress)
        )
        // Offset at exactly file_len without an explicit end is also BadAddress.
        && matches!(
            cow_file_max_read_len(4096, None, 4096, 4096),
            Err(StarryError::BadAddress)
        )
        // Explicit end below the file length caps the returned size.
        && matches!(cow_file_max_read_len(8192, Some(4096), 0, 8192), Ok(4096))
        // Returned size is always clamped by the caller-supplied capacity.
        && matches!(cow_file_max_read_len(8192, None, 0, 2048), Ok(2048))
        // Saturating subtraction never underflows when offset >= explicit end.
        && matches!(cow_file_max_read_len(8192, Some(4096), 8192, 4096), Ok(0))
        // Explicit end == offset yields zero (EOF reached within bounds).
        && matches!(cow_file_max_read_len(8192, Some(4096), 4096, 4096), Ok(0))
}

#[cfg(all(test, axtest))]
fn cow_clone_map_failure_restores_resources() -> bool {
    let start = VirtAddr::from(0x4000_0000);
    let second_page = start + PAGE_SIZE_4K;
    let mapping_size = 2 * PAGE_SIZE_4K;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let backend = CowBackend {
        start,
        page_size: PAGE_SIZE_4K,
        mapping_id: allocate_mapping_id(),
        pages: Arc::new(RawSpinLock::new(CowPageIndex::new())),
        cache_domain: Arc::new(Mutex::new(None)),
        file: None,
        name: Some("[cow-clone-rollback-test]".to_string()),
        shared: false,
    };

    let Ok(mut parent) = AddrSpace::new_empty(start, mapping_size) else {
        return false;
    };
    if parent
        .map(
            start,
            mapping_size,
            flags,
            true,
            MappingOperation::from_cow(backend.clone()),
        )
        .is_err()
    {
        return false;
    }
    let Ok((first_frame, first_parent_flags, ..)) = parent.pt.query(start) else {
        return false;
    };
    let Ok((second_frame, second_parent_flags, ..)) = parent.pt.query(second_page) else {
        return false;
    };

    let Ok(mut child) = AddrSpace::new_empty(start, mapping_size) else {
        return false;
    };
    if child
        .pt
        .map_page(second_page, second_frame, PAGE_SIZE_4K, flags)
        .is_err()
    {
        return false;
    }
    let AddrSpace { pt: parent_pt, .. } = &mut parent;
    let AddrSpace { pt: child_pt, .. } = &mut child;

    let result = backend.clone_map(
        VirtAddrRange::from_start_size(start, mapping_size),
        flags,
        parent_pt,
        child_pt,
    );

    let first_frame_count = backend
        .page_object_for_frame(first_frame)
        .map(|page| page.mapping_refs());
    let second_frame_count = backend
        .page_object_for_frame(second_frame)
        .map(|page| page.mapping_refs());

    matches!(
        result,
        Err(StarryError::Paging(PagingError::MappingConflict {
            vaddr,
            existing_paddr,
        })) if vaddr == second_page && existing_paddr == second_frame
    ) && matches!(child_pt.query(start), Err(PagingError::NotMapped))
        && matches!(
            parent_pt.query(start),
            Ok((paddr, parent_flags, page_size))
                if paddr == first_frame
                    && parent_flags == first_parent_flags
                    && page_size == PAGE_SIZE_4K
        )
        && matches!(
            parent_pt.query(second_page),
            Ok((paddr, parent_flags, page_size))
                if paddr == second_frame
                    && parent_flags == second_parent_flags
                    && page_size == PAGE_SIZE_4K
        )
        && matches!(
            child_pt.query(second_page),
            Ok((paddr, _, page_size))
                if paddr == second_frame && page_size == PAGE_SIZE_4K
        )
        && first_frame_count == Some(1)
        && second_frame_count == Some(1)
}

#[cfg(all(test, axtest))]
fn cow_clone_failure_rollback_rules_hold_for_test() -> bool {
    cow_clone_map_failure_restores_resources()
}

#[cfg(all(test, axtest))]
fn cow_try_clone_publishes_parent_and_child_for_test() -> bool {
    let start = VirtAddr::from(0x5000_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut parent) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if parent
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[cow-fork-receipt-test]"),
        )
        .is_err()
    {
        return false;
    }

    let parent_epoch_before = parent.vm_epoch();
    let Ok((frame, parent_flags_before, page_size)) = parent.pt.query(start) else {
        let _ = parent.reset_uninstalled_for_loader();
        return false;
    };
    let key = super::super::MappingSlotKey {
        space_id: parent.id,
        va: start,
    };
    let Some(page) = parent.mapping_slots.get(&key).map(|slot| slot.page.clone()) else {
        let _ = parent.reset_uninstalled_for_loader();
        return false;
    };
    let child = match parent.try_clone() {
        Ok(child) => child,
        Err(_) => {
            let _ = parent.reset_uninstalled_for_loader();
            return false;
        }
    };

    let (published, child_cleared) = {
        let mut child = child.lock();
        let parent_mapping = parent.pt.query(start);
        let child_mapping = child.pt.query(start);
        let published = page_size == PAGE_SIZE_4K
            && parent_flags_before.contains(MappingFlags::WRITE)
            && parent.vm_epoch() == parent_epoch_before.next()
            && child.vm_epoch().get() == 1
            && matches!(
                parent_mapping,
                Ok((parent_frame, parent_flags, mapped_size))
                    if parent_frame == frame
                        && !parent_flags.contains(MappingFlags::WRITE)
                        && mapped_size == PAGE_SIZE_4K
            )
            && matches!(
                child_mapping,
                Ok((child_frame, child_flags, mapped_size))
                    if child_frame == frame
                        && !child_flags.contains(MappingFlags::WRITE)
                        && mapped_size == PAGE_SIZE_4K
            )
            && child.mapping_slots.len() == 1
            && page.mapping_refs() == 2;
        let child_cleared =
            child.reset_uninstalled_for_loader().is_ok() && page.mapping_refs() == 1;
        (published, child_cleared)
    };
    let parent_cleared = parent.reset_uninstalled_for_loader().is_ok() && page.mapping_refs() == 0;

    published && child_cleared && parent_cleared
}

#[cfg(all(test, axtest))]
fn cow_fault_unpublished_commit_failure_rolls_back_for_test() -> bool {
    let start = VirtAddr::from(0x6000_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[cow-fault-commit-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }

    let epoch_before = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let first = aspace.handle_page_fault_result(
        start,
        ax_plat::arch::trap::PageFaultFlags::READ | ax_plat::arch::trap::PageFaultFlags::USER,
    );
    let rolled_back = matches!(first, super::super::FaultResult::Retry)
        && matches!(aspace.pt.query(start), Err(PagingError::NotMapped))
        && aspace.mapping_slots.is_empty()
        && aspace.vm_epoch() == epoch_before
        && !aspace.mutation_gate.needs_repair();

    let recovered = rolled_back
        && matches!(
            aspace.handle_page_fault_result(
                start,
                ax_plat::arch::trap::PageFaultFlags::READ
                    | ax_plat::arch::trap::PageFaultFlags::USER,
            ),
            super::super::FaultResult::Handled
        )
        && aspace.pt.query(start).is_ok()
        && aspace.mapping_slots.len() == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    recovered && cleared
}

#[cfg(all(test, axtest))]
fn madv_free_uses_page_state_and_write_fault_cancels_for_test() -> bool {
    let start = VirtAddr::from(0x6100_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[madv-free-page-state-test]"),
        )
        .is_err()
    {
        return false;
    }
    let Ok((_paddr, before_flags, page_size)) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let Some(page) = aspace.mapping_slots.get(&key).map(|slot| slot.page.clone()) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };

    let marked = before_flags.contains(MappingFlags::WRITE)
        && page_size == PAGE_SIZE_4K
        && aspace.mark_lazy_free(start, PAGE_SIZE_4K).is_ok()
        && page.state() == super::super::objects::PageState::LazyFree
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(_, marked_flags, _)| !marked_flags.contains(MappingFlags::WRITE));
    let cancelled = marked
        && matches!(
            aspace.handle_page_fault_result(
                start,
                ax_plat::arch::trap::PageFaultFlags::WRITE
                    | ax_plat::arch::trap::PageFaultFlags::USER,
            ),
            super::super::FaultResult::Handled
        )
        && page.state() == super::super::objects::PageState::Present
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(_, restored_flags, _)| restored_flags.contains(MappingFlags::WRITE));
    let reclaimed = cancelled
        && aspace.mark_lazy_free(start, PAGE_SIZE_4K).is_ok()
        && matches!(aspace.reclaim_lazy_free_pages(1), Ok(1))
        && page.state() == super::super::objects::PageState::Retired
        && matches!(aspace.pt.query(start), Err(PagingError::NotMapped))
        && aspace.mapping_slots.is_empty();
    let refaulted = reclaimed
        && matches!(
            aspace.handle_page_fault_result(
                start,
                ax_plat::arch::trap::PageFaultFlags::READ
                    | ax_plat::arch::trap::PageFaultFlags::USER,
            ),
            super::super::FaultResult::Handled
        );
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    refaulted && cleared
}

#[cfg(all(test, axtest))]
fn mprotect_unpublished_commit_restores_pte_and_vma_for_test() -> bool {
    let start = VirtAddr::from(0x6200_0000);
    let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let readonly = MappingFlags::READ | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            writable,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[mprotect-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.protect(start, PAGE_SIZE_4K, readonly).is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(_, flags, size)| size == PAGE_SIZE_4K && flags == writable)
        && aspace
            .vma_root
            .lookup(start)
            .is_some_and(|vma| vma.rights == writable);
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn mmap_unpublished_commit_restores_empty_preimage_for_test() -> bool {
    let start = VirtAddr::from(0x6300_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[mmap-rollback-test]"),
        )
        .is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace.vma_root.lookup(start).is_none()
        && matches!(aspace.pt.query(start), Err(PagingError::NotMapped))
        && aspace.mapping_slots.is_empty();
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn populate_unpublished_commit_restores_nonresident_preimage_for_test() -> bool {
    let start = VirtAddr::from(0x6400_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[populate-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.populate_area(start, PAGE_SIZE_4K, flags).is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace.vma_root.lookup(start).is_some()
        && matches!(aspace.pt.query(start), Err(PagingError::NotMapped))
        && aspace.mapping_slots.is_empty();
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn populate_present_range_is_noop_for_test() -> bool {
    let start = VirtAddr::from(0x6480_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[populate-noop-test]"),
        )
        .is_err()
    {
        return false;
    }

    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let Some(slot_before) = aspace.mapping_slots.get(&key).cloned() else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Ok(pte_before) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch_before = aspace.vm_epoch();
    let pending_before = aspace.pending_tlb_obligations();

    let populated = aspace.populate_area(start, PAGE_SIZE_4K, flags).is_ok();
    let unchanged = populated
        && aspace.vm_epoch() == epoch_before
        && aspace.pending_tlb_obligations() == pending_before
        && aspace.pt.query(start).is_ok_and(|pte| pte == pte_before)
        && aspace
            .mapping_slots
            .get(&key)
            .is_some_and(|slot_after| Arc::ptr_eq(slot_after, &slot_before));
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    unchanged && cleared
}

#[cfg(all(test, axtest))]
fn munmap_unpublished_commit_restores_mapping_preimage_for_test() -> bool {
    let start = VirtAddr::from(0x6500_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[munmap-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let Ok((paddr, ..)) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.unmap(start, PAGE_SIZE_4K).is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace.vma_root.lookup(start).is_some()
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(restored, restored_flags, size)| {
                restored == paddr && restored_flags == flags && size == PAGE_SIZE_4K
            })
        && aspace.mapping_slots.len() == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn fork_parent_unpublished_commit_restores_write_for_test() -> bool {
    let start = VirtAddr::from(0x6600_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[fork-parent-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let Ok((original_paddr, original_flags, original_size)) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.try_clone().is_err();
    let observed_epoch = aspace.vm_epoch();
    let needs_repair = aspace.mutation_gate.needs_repair();
    let observed_pte = aspace.pt.query(start);
    let observed_slots = aspace.mapping_slots.len();
    let restored = original_flags == flags
        && original_size == PAGE_SIZE_4K
        && rejected
        && observed_epoch == epoch
        && !needs_repair
        && observed_pte
            .as_ref()
            .is_ok_and(|(restored_paddr, restored_flags, size)| {
                *restored_paddr == original_paddr
                    && *restored_flags == original_flags
                    && *size == original_size
            })
        && observed_slots == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn discard_unpublished_commit_restores_resident_page_for_test() -> bool {
    let start = VirtAddr::from(0x6700_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[discard-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let Ok((paddr, ..)) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.discard_range(start, PAGE_SIZE_4K).is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace.vma_root.lookup(start).is_some()
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(restored, restored_flags, size)| {
                restored == paddr && restored_flags == flags && size == PAGE_SIZE_4K
            })
        && aspace.mapping_slots.len() == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn extend_unpublished_commit_restores_vma_end_for_test() -> bool {
    let start = VirtAddr::from(0x6800_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K * 2) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[extend-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.extend_area(start, PAGE_SIZE_4K).is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace
            .vma_root
            .lookup(start)
            .is_some_and(|vma| vma.range.end == start + PAGE_SIZE_4K)
        && aspace.vma_root.lookup(start + PAGE_SIZE_4K).is_none()
        && matches!(
            aspace.pt.query(start + PAGE_SIZE_4K),
            Err(PagingError::NotMapped)
        );
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn mremap_move_uses_one_receipt_and_preserves_max_rights_for_test() -> bool {
    let base = VirtAddr::from(0x6900_0000);
    let src = base;
    let target = base + PAGE_SIZE_4K * 2;
    let current = MappingFlags::READ | MappingFlags::USER;
    let maximum = current | MappingFlags::WRITE;
    let Ok(mut aspace) = AddrSpace::new_empty(base, PAGE_SIZE_4K * 4) else {
        return false;
    };
    if aspace
        .map_with_permissions(
            src,
            PAGE_SIZE_4K,
            MappingPermissions {
                current,
                reported: current,
                maximum,
            },
            true,
            MappingOperation::new_alloc(src, PAGE_SIZE_4K, "[mremap-one-receipt-test]"),
        )
        .is_err()
    {
        return false;
    }
    let Ok((frame, ..)) = aspace.pt.query(src) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Some(source) = aspace.mremap_source(src) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch = aspace.vm_epoch();
    let moved = aspace
        .mremap_move_from_source(
            &source,
            src,
            PAGE_SIZE_4K,
            target,
            PAGE_SIZE_4K,
            HugePageAdvice::Default,
            false,
            0,
            false,
            None,
        )
        .is_ok()
        && aspace.vm_epoch() == epoch.next()
        && matches!(aspace.pt.query(src), Err(PagingError::NotMapped))
        && aspace
            .pt
            .query(target)
            .is_ok_and(|(moved_frame, flags, size)| {
                moved_frame == frame && flags == current && size == PAGE_SIZE_4K
            })
        && aspace.vma_root.lookup(src).is_none()
        && aspace
            .vma_root
            .lookup(target)
            .is_some_and(|vma| vma.rights == current && vma.max_rights == maximum)
        && aspace.mapping_slots.len() == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    moved && cleared
}

#[cfg(all(test, axtest))]
fn mremap_unpublished_commit_restores_both_ranges_for_test() -> bool {
    let base = VirtAddr::from(0x6a00_0000);
    let src = base;
    let target = base + PAGE_SIZE_4K * 2;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(base, PAGE_SIZE_4K * 4) else {
        return false;
    };
    if aspace
        .map(
            src,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(src, PAGE_SIZE_4K, "[mremap-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let Ok((frame, ..)) = aspace.pt.query(src) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Some(source) = aspace.mremap_source(src) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace
        .mremap_move_from_source(
            &source,
            src,
            PAGE_SIZE_4K,
            target,
            PAGE_SIZE_4K,
            HugePageAdvice::Default,
            false,
            0,
            false,
            None,
        )
        .is_err();
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace
            .pt
            .query(src)
            .is_ok_and(|(restored_frame, restored_flags, size)| {
                restored_frame == frame && restored_flags == flags && size == PAGE_SIZE_4K
            })
        && matches!(aspace.pt.query(target), Err(PagingError::NotMapped))
        && aspace.vma_root.lookup(src).is_some()
        && aspace.vma_root.lookup(target).is_none()
        && aspace.mapping_slots.len() == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn partial_thp_mremap_moves_one_subpage_without_copy_for_test() -> bool {
    let start = VirtAddr::from(0x7240_0000);
    let source = start + PAGE_SIZE_4K;
    let target = start + PAGE_SIZE_2M;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M * 2) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[partial-thp-mremap-test]"),
        )
        .is_err()
    {
        return false;
    }
    let source_key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: source,
    };
    let target_key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: target,
    };
    let huge_key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let Some(page) = aspace
        .mapping_slots
        .get(&huge_key)
        .map(|slot| slot.page.clone())
    else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Ok((source_paddr, _, PAGE_SIZE_2M)) = aspace.pt.query(source) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Some(source_capability) = aspace.mremap_source(source) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Some(mapping_id) = aspace.find_area_snapshot(start).map(|vma| vma.group.id) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let epoch = aspace.vm_epoch();
    let move_result = aspace.mremap_move_from_source(
        &source_capability,
        source,
        PAGE_SIZE_4K,
        target,
        PAGE_SIZE_4K,
        HugePageAdvice::Default,
        false,
        PAGE_SIZE_4K,
        false,
        None,
    );
    let moved = move_result.is_ok();
    let graph_moved = moved
        && aspace.vm_epoch() == epoch.next()
        && matches!(aspace.pt.query(source), Err(PagingError::NotMapped))
        && aspace
            .pt
            .query(target)
            .is_ok_and(|(paddr, leaf_flags, size)| {
                paddr == source_paddr && leaf_flags == flags && size == PAGE_SIZE_4K
            })
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(_, _, size)| size == PAGE_SIZE_4K)
        && aspace
            .pt
            .query(source + PAGE_SIZE_4K)
            .is_ok_and(|(_, _, size)| size == PAGE_SIZE_4K)
        && !aspace.mapping_slots.contains_key(&source_key)
        && aspace.mapping_slots.get(&target_key).is_some_and(|slot| {
            slot.mapping == mapping_id
                && Arc::ptr_eq(&slot.page, &page)
                && slot.page_order == PageOrder::BASE
        })
        && aspace.mapping_slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K
        && page.mapping_refs() == (PAGE_SIZE_2M / PAGE_SIZE_4K) as u32
        && page.rmap.snapshot().len() == PAGE_SIZE_2M / PAGE_SIZE_4K
        && !page.rmap.snapshot().contains(&source_key)
        && page.rmap.snapshot().contains(&target_key)
        && aspace.vma_root.lookup(source).is_none()
        && aspace
            .vma_root
            .lookup(target)
            .is_some_and(|vma| vma.group.id == mapping_id);
    let cleared = aspace.reset_uninstalled_for_loader().is_ok() && page.mapping_refs() == 0;
    graph_moved && cleared
}

#[cfg(all(test, axtest))]
fn huge_mapping_publishes_a_bound_split_deposit_for_test() -> bool {
    let start = VirtAddr::from(0x7000_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[huge-deposit-test]"),
        )
        .is_err()
    {
        return false;
    }
    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let deposited = aspace
        .mapping_slots
        .get(&key)
        .is_some_and(|slot| slot.page_order == PageOrder::new(9) && slot.has_huge_split_deposit());
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    deposited && cleared
}

#[cfg(all(test, axtest))]
fn transparent_huge_advice_faults_one_pmd_for_test() -> bool {
    let start = VirtAddr::from(0x7800_0000);
    let fault = start + PAGE_SIZE_4K;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[transparent-huge-fault-test]"),
        )
        .is_err()
        || aspace
            .advise_huge_pages(start, PAGE_SIZE_2M, HugePageAdvice::Prefer)
            .is_err()
    {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    }

    let handled = matches!(
        aspace.handle_page_fault_result(
            fault,
            ax_plat::arch::trap::PageFaultFlags::WRITE | ax_plat::arch::trap::PageFaultFlags::USER,
        ),
        super::super::FaultResult::Handled
    );
    let materialized_as_pmd = aspace
        .pt
        .query(fault)
        .is_ok_and(|(_, _, leaf_size)| leaf_size == PAGE_SIZE_2M)
        && aspace.mapping_slots.values().any(|slot| {
            slot.va == start
                && slot.page_order == PageOrder::new(9)
                && slot.has_huge_split_deposit()
        });
    let subpage_range = VirtAddrRange::from_start_size(fault, PAGE_SIZE_4K);
    let predecessor_is_visible = aspace
        .mapping_slots_overlapping(subpage_range)
        .next()
        .is_some_and(|(_, slot)| slot.va == start && slot.page_order == PageOrder::new(9));
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    handled && materialized_as_pmd && predecessor_is_visible && cleared
}

#[cfg(all(test, axtest))]
fn transparent_huge_allocation_falls_back_to_faulting_base_page_for_test() -> bool {
    let preferred_start = VirtAddr::from(0x7a00_0000);
    let fault = preferred_start + 7 * PAGE_SIZE_4K;
    let preferred_request = PopulateRequest::fault(
        VirtAddrRange::from_start_size(preferred_start, PAGE_SIZE_2M),
        PAGE_SIZE_2M,
        fault,
        FaultFallback::BasePage,
    )
    .expect("valid transparent-huge fault request");
    let narrowed_request = preferred_request.into_base_page_fallback();
    let mut attempts = Vec::new();
    let outcome =
        allocate_transparent_fault_with(preferred_start, fault, PAGE_SIZE_2M, |address, size| {
            attempts.push((address, size));
            if size == PAGE_SIZE_2M {
                Err(StarryError::NoMemory)
            } else {
                Ok(0x5a_u8)
            }
        });
    outcome.is_ok_and(|(address, size, value)| {
        address == fault.align_down_4k() && size == PAGE_SIZE_4K && value == 0x5a
    }) && narrowed_request.is_some_and(|request| {
        request.range() == VirtAddrRange::from_start_size(fault.align_down_4k(), PAGE_SIZE_4K)
            && request.preferred_leaf_size() == PAGE_SIZE_4K
            && request.fault_address() == Some(fault)
            && request.fallback() == FaultFallback::Forbidden
    }) && attempts
        == [
            (preferred_start, PAGE_SIZE_2M),
            (fault.align_down_4k(), PAGE_SIZE_4K),
        ]
}

#[cfg(all(test, axtest))]
fn unpublished_huge_unmap_restores_its_split_deposit_for_test() -> bool {
    let start = VirtAddr::from(0x7040_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[huge-deposit-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }
    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.unmap(start, PAGE_SIZE_2M).is_err();
    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let restored = rejected
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(_, restored_flags, size)| restored_flags == flags && size == PAGE_SIZE_2M)
        && aspace
            .mapping_slots
            .get(&key)
            .is_some_and(|slot| slot.has_huge_split_deposit());
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn partial_huge_mprotect_splits_slots_without_copying_the_page_for_test() -> bool {
    let start = VirtAddr::from(0x7080_0000);
    let protected = start + PAGE_SIZE_4K;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let read_only = flags - MappingFlags::WRITE;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[partial-huge-mprotect-test]"),
        )
        .is_err()
    {
        return false;
    }

    let changed = aspace.protect(protected, PAGE_SIZE_4K, read_only).is_ok();
    let protected_query = aspace.pt.query(protected);
    let neighbor_query = aspace.pt.query(start);
    let ptes_split = protected_query
        .as_ref()
        .is_ok_and(|(_, leaf_flags, size)| *size == PAGE_SIZE_4K && *leaf_flags == read_only)
        && neighbor_query
            .as_ref()
            .is_ok_and(|(_, leaf_flags, size)| *size == PAGE_SIZE_4K && *leaf_flags == flags);
    let slots: Vec<_> = aspace.mapping_slots.values().cloned().collect();
    let slots_share_page = slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K
        && slots.iter().all(|slot| {
            slot.page_order == PageOrder::BASE && Arc::ptr_eq(&slot.page, &slots[0].page)
        })
        && slots[0].page.mapping_refs() as usize == slots.len()
        && slots[0].page.rmap.snapshot().len() == slots.len();
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    changed && ptes_split && slots_share_page && cleared
}

#[cfg(all(test, axtest))]
fn partial_huge_mprotect_unpublished_commit_restores_huge_leaf_for_test() -> bool {
    let start = VirtAddr::from(0x70c0_0000);
    let protected = start + PAGE_SIZE_4K;
    let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let readonly = writable - MappingFlags::WRITE;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            writable,
            true,
            MappingOperation::new_alloc(
                start,
                PAGE_SIZE_2M,
                "[partial-huge-mprotect-rollback-test]",
            ),
        )
        .is_err()
    {
        return false;
    }

    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let Some(original_slot) = aspace.mapping_slots.get(&key).cloned() else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Ok((original_paddr, _, original_size)) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let original_epoch = aspace.vm_epoch();

    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.protect(protected, PAGE_SIZE_4K, readonly).is_err();
    let restored_slot = aspace.mapping_slots.get(&key);
    let restored = rejected
        && original_size == PAGE_SIZE_2M
        && aspace.vm_epoch() == original_epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace.pt.query(start).is_ok_and(|(paddr, flags, size)| {
            paddr == original_paddr && flags == writable && size == PAGE_SIZE_2M
        })
        && aspace
            .find_area_snapshot(protected)
            .is_some_and(|vma| vma.rights == writable && vma.range.size() == PAGE_SIZE_2M)
        && aspace.mapping_slots.len() == 1
        && restored_slot.is_some_and(|slot| {
            Arc::ptr_eq(slot, &original_slot)
                && slot.page_order == PageOrder::new(9)
                && slot.state() == super::super::objects::SlotState::Present
                && slot.has_huge_split_deposit()
                && slot.page.mapping_refs() == 1
                && slot.page.rmap.snapshot().as_slice() == [key]
        });
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn partial_huge_munmap_retires_only_selected_slot_for_test() -> bool {
    let start = VirtAddr::from(0x7100_0000);
    let removed = start + PAGE_SIZE_4K;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[partial-huge-munmap-test]"),
        )
        .is_err()
    {
        return false;
    }

    let removed_one = aspace.unmap(removed, PAGE_SIZE_4K).is_ok();
    let slots: Vec<_> = aspace.mapping_slots.values().cloned().collect();
    let vmas = aspace
        .vma_snapshots_in_range(start, PAGE_SIZE_2M)
        .unwrap_or_default();
    let retained = removed_one
        && matches!(aspace.pt.query(removed), Err(PagingError::NotMapped))
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(_, leaf_flags, size)| size == PAGE_SIZE_4K && leaf_flags == flags)
        && aspace
            .pt
            .query(removed + PAGE_SIZE_4K)
            .is_ok_and(|(_, leaf_flags, size)| size == PAGE_SIZE_4K && leaf_flags == flags)
        && aspace.find_area_snapshot(removed).is_none()
        && vmas.len() == 2
        && Arc::ptr_eq(&vmas[0].group, &vmas[1].group)
        && slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K - 1
        && slots.iter().all(|slot| {
            slot.page_order == PageOrder::BASE && Arc::ptr_eq(&slot.page, &slots[0].page)
        })
        && slots[0].page.mapping_refs() as usize == slots.len()
        && slots[0].page.rmap.snapshot().len() == slots.len();
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    retained && cleared
}

#[cfg(all(test, axtest))]
fn partial_huge_munmap_unpublished_commit_restores_huge_leaf_for_test() -> bool {
    let start = VirtAddr::from(0x7140_0000);
    let removed = start + PAGE_SIZE_4K;
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[partial-huge-munmap-rollback-test]"),
        )
        .is_err()
    {
        return false;
    }

    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: start,
    };
    let Some(original_slot) = aspace.mapping_slots.get(&key).cloned() else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Ok((original_paddr, ..)) = aspace.pt.query(start) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let original_epoch = aspace.vm_epoch();

    aspace.mutation_gate.fail_next_commit_before_publish();
    let rejected = aspace.unmap(removed, PAGE_SIZE_4K).is_err();
    let restored = rejected
        && aspace.vm_epoch() == original_epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace
            .pt
            .query(start)
            .is_ok_and(|(paddr, restored_flags, size)| {
                paddr == original_paddr && restored_flags == flags && size == PAGE_SIZE_2M
            })
        && aspace
            .find_area_snapshot(removed)
            .is_some_and(|vma| vma.rights == flags && vma.range.size() == PAGE_SIZE_2M)
        && aspace.mapping_slots.len() == 1
        && aspace.mapping_slots.get(&key).is_some_and(|slot| {
            Arc::ptr_eq(slot, &original_slot)
                && slot.page_order == PageOrder::new(9)
                && slot.state() == super::super::objects::SlotState::Present
                && slot.has_huge_split_deposit()
                && slot.page.mapping_refs() == 1
                && slot.page.rmap.snapshot().as_slice() == [key]
        });
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    restored && cleared
}

#[cfg(all(test, axtest))]
fn split_exclusive_thp_write_reuses_subpage_without_copy_for_test() -> bool {
    let start = VirtAddr::from(0x7180_0000);
    let target = start + PAGE_SIZE_4K;
    let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let readonly = writable - MappingFlags::WRITE;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            writable,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[split-exclusive-thp-write-test]"),
        )
        .is_err()
        || aspace.protect(target, PAGE_SIZE_4K, readonly).is_err()
        || aspace.protect(target, PAGE_SIZE_4K, writable).is_err()
    {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    }
    let target_key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: target,
    };
    let Some(original_slot) = aspace.mapping_slots.get(&target_key).cloned() else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Ok((original_paddr, original_flags, original_size)) = aspace.pt.query(target) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };

    let handled = matches!(
        aspace.handle_page_fault_result(
            target,
            ax_plat::arch::trap::PageFaultFlags::WRITE | ax_plat::arch::trap::PageFaultFlags::USER,
        ),
        super::super::FaultResult::Handled
    );
    let reused = handled
        && original_size == PAGE_SIZE_4K
        && !original_flags.contains(MappingFlags::WRITE)
        && aspace.pt.query(target).is_ok_and(|(paddr, flags, size)| {
            paddr == original_paddr && flags.contains(MappingFlags::WRITE) && size == PAGE_SIZE_4K
        })
        && aspace.mapping_slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K
        && aspace.mapping_slots.get(&target_key).is_some_and(|slot| {
            Arc::ptr_eq(slot, &original_slot)
                && Arc::ptr_eq(&slot.page, &original_slot.page)
                && slot.page.mapping_refs() as usize == aspace.mapping_slots.len()
                && slot.page.rmap.snapshot().len() == aspace.mapping_slots.len()
        });
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    reused && cleared
}

#[cfg(all(test, axtest))]
fn forked_split_thp_write_copies_only_faulting_subpage_for_test() -> bool {
    let start = VirtAddr::from(0x71c0_0000);
    let protected = start + PAGE_SIZE_4K;
    let written = protected + PAGE_SIZE_4K;
    let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let readonly = writable - MappingFlags::WRITE;
    let Ok(mut parent) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if parent
        .map(
            start,
            PAGE_SIZE_2M,
            writable,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[forked-split-thp-write-test]"),
        )
        .is_err()
        || parent.protect(protected, PAGE_SIZE_4K, readonly).is_err()
    {
        let _ = parent.reset_uninstalled_for_loader();
        return false;
    }
    let parent_key = super::super::MappingSlotKey {
        space_id: parent.id,
        va: written,
    };
    let Some(shared_page) = parent
        .mapping_slots
        .get(&parent_key)
        .map(|slot| slot.page.clone())
    else {
        let _ = parent.reset_uninstalled_for_loader();
        return false;
    };
    let Ok((old_paddr, _, PAGE_SIZE_4K)) = parent.pt.query(written) else {
        let _ = parent.reset_uninstalled_for_loader();
        return false;
    };
    unsafe { phys_to_virt(old_paddr).as_mut_ptr().write_volatile(0x5au8) };

    let child = match parent.try_clone() {
        Ok(child) => child,
        Err(_) => {
            let _ = parent.reset_uninstalled_for_loader();
            return false;
        }
    };
    let (copied_one_subpage, child_cleared) = {
        let mut child = child.lock();
        let child_key = super::super::MappingSlotKey {
            space_id: child.id,
            va: written,
        };
        let cloned_graph = parent.mapping_slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K
            && child.mapping_slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K
            && shared_page.mapping_refs() == (2 * PAGE_SIZE_2M / PAGE_SIZE_4K) as u32
            && shared_page.rmap.snapshot().len() == 2 * PAGE_SIZE_2M / PAGE_SIZE_4K
            && parent.pt.query(written).is_ok_and(|(paddr, flags, size)| {
                paddr == old_paddr && !flags.contains(MappingFlags::WRITE) && size == PAGE_SIZE_4K
            })
            && child.pt.query(written).is_ok_and(|(paddr, flags, size)| {
                paddr == old_paddr && !flags.contains(MappingFlags::WRITE) && size == PAGE_SIZE_4K
            });
        let handled = cloned_graph
            && matches!(
                child.handle_page_fault_result(
                    written,
                    ax_plat::arch::trap::PageFaultFlags::WRITE
                        | ax_plat::arch::trap::PageFaultFlags::USER,
                ),
                super::super::FaultResult::Handled
            );
        let child_mapping = child.pt.query(written);
        let copied_one_subpage = handled
            && child_mapping.is_ok_and(|(paddr, flags, size)| {
                paddr != old_paddr
                    && flags.contains(MappingFlags::WRITE)
                    && size == PAGE_SIZE_4K
                    && unsafe { phys_to_virt(paddr).as_ptr().read_volatile() } == 0x5a
            })
            && parent
                .pt
                .query(written)
                .is_ok_and(|(paddr, _, size)| paddr == old_paddr && size == PAGE_SIZE_4K)
            && child.mapping_slots.get(&child_key).is_some_and(|slot| {
                !Arc::ptr_eq(&slot.page, &shared_page)
                    && slot.page.frame().size() == PAGE_SIZE_4K
                    && slot.page.mapping_refs() == 1
                    && slot.page.rmap.snapshot().as_slice() == [child_key]
            })
            && child
                .mapping_slots
                .get(&super::super::MappingSlotKey {
                    space_id: child.id,
                    va: start,
                })
                .is_some_and(|slot| Arc::ptr_eq(&slot.page, &shared_page))
            && shared_page.mapping_refs() == (2 * PAGE_SIZE_2M / PAGE_SIZE_4K - 1) as u32
            && shared_page.rmap.snapshot().len() == 2 * PAGE_SIZE_2M / PAGE_SIZE_4K - 1;
        let child_cleared = child.reset_uninstalled_for_loader().is_ok()
            && shared_page.mapping_refs() == (PAGE_SIZE_2M / PAGE_SIZE_4K) as u32;
        (copied_one_subpage, child_cleared)
    };
    let parent_cleared =
        parent.reset_uninstalled_for_loader().is_ok() && shared_page.mapping_refs() == 0;
    copied_one_subpage && child_cleared && parent_cleared
}

#[cfg(all(test, axtest))]
fn discarded_split_thp_refaults_only_one_base_page_for_test() -> bool {
    let start = VirtAddr::from(0x7200_0000);
    let protected = start + PAGE_SIZE_4K;
    let discarded = protected + PAGE_SIZE_4K;
    let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let readonly = writable - MappingFlags::WRITE;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_2M) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_2M,
            writable,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_2M, "[discarded-split-thp-test]"),
        )
        .is_err()
        || aspace.protect(protected, PAGE_SIZE_4K, readonly).is_err()
    {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    }

    let key = super::super::MappingSlotKey {
        space_id: aspace.id,
        va: discarded,
    };
    let Some(old_page) = aspace.mapping_slots.get(&key).map(|slot| slot.page.clone()) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Some(mapping_id) = aspace.find_area_snapshot(discarded).map(|vma| vma.group.id) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let Ok((old_paddr, _, PAGE_SIZE_4K)) = aspace.pt.query(discarded) else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    unsafe { phys_to_virt(old_paddr).as_mut_ptr().write_volatile(0x5au8) };

    let discarded_one = aspace.discard_range(discarded, PAGE_SIZE_4K).is_ok()
        && matches!(aspace.pt.query(discarded), Err(PagingError::NotMapped))
        && !aspace.mapping_slots.contains_key(&key)
        && old_page.mapping_refs() == (PAGE_SIZE_2M / PAGE_SIZE_4K - 1) as u32
        && old_page.rmap.snapshot().len() == PAGE_SIZE_2M / PAGE_SIZE_4K - 1;
    let handled = discarded_one
        && matches!(
            aspace.handle_page_fault_result(
                discarded,
                ax_plat::arch::trap::PageFaultFlags::READ
                    | ax_plat::arch::trap::PageFaultFlags::USER,
            ),
            super::super::FaultResult::Handled
        );
    let Some(new_slot) = aspace.mapping_slots.get(&key).cloned() else {
        let _ = aspace.reset_uninstalled_for_loader();
        return false;
    };
    let refaulted_one = handled
        && aspace.pt.query(discarded).is_ok_and(|(paddr, _, size)| {
            paddr != old_paddr
                && size == PAGE_SIZE_4K
                && unsafe { phys_to_virt(paddr).as_ptr().read_volatile() } == 0
        })
        && new_slot.mapping == mapping_id
        && new_slot.page.frame().size() == PAGE_SIZE_4K
        && new_slot.page.mapping_refs() == 1
        && new_slot.page.rmap.snapshot().as_slice() == [key]
        && old_page.mapping_refs() == (PAGE_SIZE_2M / PAGE_SIZE_4K - 1) as u32
        && old_page.rmap.snapshot().len() == PAGE_SIZE_2M / PAGE_SIZE_4K - 1
        && aspace.mapping_slots.len() == PAGE_SIZE_2M / PAGE_SIZE_4K;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok()
        && old_page.mapping_refs() == 0
        && new_slot.page.mapping_refs() == 0;
    discarded_one && refaulted_one && cleared
}

#[cfg(all(test, axtest))]
fn unpublished_loader_abort_is_not_a_published_mutation_for_test() -> bool {
    let start = VirtAddr::from(0x7800_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            true,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[unpublished-loader-abort-test]"),
        )
        .is_err()
    {
        return false;
    }

    let epoch = aspace.vm_epoch();
    aspace.mutation_gate.fail_next_commit_before_publish();
    let aborted = aspace.reset_uninstalled_for_loader().is_ok();

    aborted
        && aspace.vm_epoch() == epoch
        && !aspace.mutation_gate.needs_repair()
        && aspace.vma_root.is_empty()
        && aspace.mapping_slots.is_empty()
        && matches!(aspace.pt.query(start), Err(PagingError::NotMapped))
}

#[cfg(all(test, axtest))]
fn fault_receipt_records_resident_delta_for_test() -> bool {
    let start = VirtAddr::from(0x7900_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[resident-receipt-test]"),
        )
        .is_err()
    {
        return false;
    }

    // Mapping publication still owns a graph preimage. The fault itself must
    // derive MappingDelta/RSS from its prepared owner receipt and never scan
    // the complete slot graph before and after installing one page.
    aspace.reset_mapping_graph_snapshot_calls_for_test();

    let handled = matches!(
        aspace.handle_page_fault_result(
            start,
            ax_plat::arch::trap::PageFaultFlags::WRITE | ax_plat::arch::trap::PageFaultFlags::USER,
        ),
        super::super::FaultResult::Handled
    );
    let recorded = aspace
        .mutation_gate
        .last_retired_receipt()
        .is_some_and(|receipt| {
            receipt.resident_delta.anon == 1
                && receipt.resident_delta.file == 0
                && receipt.resident_delta.shmem == 0
        });
    let incremental = aspace.mapping_graph_snapshot_calls_for_test() == 0
        && aspace.resident_page_counts().anon == 1;
    let cleared = aspace.reset_uninstalled_for_loader().is_ok();
    handled && recorded && incremental && cleared
}

#[cfg(all(test, axtest))]
fn stale_prepared_fault_cannot_reinstall_unmapped_page_for_test() -> bool {
    let start = VirtAddr::from(0x7940_0000);
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let Ok(mut aspace) = AddrSpace::new_empty(start, PAGE_SIZE_4K) else {
        return false;
    };
    if aspace
        .map(
            start,
            PAGE_SIZE_4K,
            flags,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[stale-fault-test]"),
        )
        .is_err()
    {
        return false;
    }
    let plan = match aspace.plan_page_fault(
        start,
        ax_plat::arch::trap::PageFaultFlags::READ | ax_plat::arch::trap::PageFaultFlags::USER,
        super::super::TransparentHugePageMode::default(),
    ) {
        Ok(plan) => plan,
        Err(_) => return false,
    };
    let prepared = match AddrSpace::prepare_page_fault(plan) {
        Ok(prepared) => prepared,
        Err(_) => return false,
    };
    if aspace.unmap(start, PAGE_SIZE_4K).is_err() {
        let _ = prepared.cancel();
        return false;
    }
    let mut attempt = prepared.into_apply_attempt();
    let rejected = match aspace.apply_prepared_page_fault(&mut attempt) {
        super::super::PageFaultApplyOutcome::Cancel(result) => {
            matches!(result, super::super::FaultResult::Retry) && attempt.cancel().is_ok()
        }
        _ => false,
    };
    rejected
        && matches!(aspace.pt.query(start), Err(PagingError::NotMapped))
        && aspace.mapping_slots.is_empty()
        && aspace.resident_page_counts().total() == 0
        && aspace.reset_uninstalled_for_loader().is_ok()
}

#[cfg(all(test, axtest))]
fn sparse_mapping_mutations_walk_only_occupied_leaves_for_test() -> bool {
    const SPARSE_SIZE: usize = 1usize << 38;

    let start = VirtAddr::from(0x2000_0000);
    let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let readonly = writable - MappingFlags::WRITE;
    let Ok(mut aspace) = AddrSpace::new_empty(start, SPARSE_SIZE) else {
        return false;
    };
    if aspace
        .map(
            start,
            SPARSE_SIZE,
            writable,
            false,
            MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[sparse-leaf-walk-test]"),
        )
        .is_err()
    {
        return false;
    }

    let forked = match aspace.try_clone() {
        Ok(child) => child.lock().reset_uninstalled_for_loader().is_ok(),
        Err(_) => false,
    };
    let protected = forked
        && aspace.protect(start, SPARSE_SIZE, readonly).is_ok()
        && aspace.mapping_slots.is_empty()
        && aspace.resident_page_counts().total() == 0;
    let unmapped = aspace.unmap(start, SPARSE_SIZE).is_ok()
        && aspace.vma_root.is_empty()
        && aspace.mapping_slots.is_empty();
    protected && unmapped && aspace.reset_uninstalled_for_loader().is_ok()
}

#[cfg(test)]
mod tests {
    #[cfg(axtest)]
    #[axtest::axtest]
    fn anonymous_zero_reads_share_backing_and_forced_writes_remain_private() {
        use super::{AddrSpace, MappingFlags, MappingOperation, PAGE_SIZE_4K, VirtAddr, ZeroPage};

        let start = VirtAddr::from_usize(0x7b00_0000);
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        let mut parent = AddrSpace::new_empty(start, PAGE_SIZE_4K * 3).unwrap();
        parent
            .map(
                start,
                PAGE_SIZE_4K * 2,
                flags,
                false,
                MappingOperation::new_alloc(start, PAGE_SIZE_4K, "[zero-read-test]"),
            )
            .unwrap();
        parent
            .populate_area(start, PAGE_SIZE_4K * 2, MappingFlags::READ)
            .unwrap();
        let first = parent.pt.query(start).unwrap();
        let second = parent.pt.query(start + PAGE_SIZE_4K).unwrap();
        assert_eq!(first.0, second.0);
        assert!(!first.1.contains(MappingFlags::WRITE));
        assert!(!second.1.contains(MappingFlags::WRITE));
        assert_eq!(parent.resident_page_counts().total(), 0);
        assert!(
            parent
                .mapping_slots
                .values()
                .all(|slot| ZeroPage::owns(&slot.page))
        );

        let child = parent.try_clone().unwrap();
        let mut child = child.lock();
        assert_eq!(child.resident_page_counts().total(), 0);
        child
            .protect(start, PAGE_SIZE_4K, MappingFlags::READ | MappingFlags::USER)
            .unwrap();
        // A forced kernel write to a read-only VMA must still break zero/COW.
        child.write(start + 17, &[0x5a]).unwrap();
        assert_ne!(child.pt.query(start).unwrap().0, first.0);
        assert!(
            !child
                .pt
                .query(start)
                .unwrap()
                .1
                .contains(MappingFlags::WRITE)
        );
        assert_eq!(child.resident_page_counts().anon, 1);
        let mut bytes = [0u8; PAGE_SIZE_4K];
        child.read(start, &mut bytes).unwrap();
        assert_eq!(bytes[17], 0x5a);
        bytes[17] = 0;
        assert!(bytes.iter().all(|byte| *byte == 0));
        parent.read(start, &mut bytes).unwrap();
        assert!(bytes.iter().all(|byte| *byte == 0));
        child.read(start + PAGE_SIZE_4K, &mut bytes).unwrap();
        assert!(bytes.iter().all(|byte| *byte == 0));
        child.reset_uninstalled_for_loader().unwrap();
        parent.discard_range(start, PAGE_SIZE_4K * 2).unwrap();
        assert_eq!(parent.resident_page_counts().total(), 0);
        parent
            .populate_area(start, PAGE_SIZE_4K, MappingFlags::READ)
            .unwrap();
        parent.mark_lazy_free(start, PAGE_SIZE_4K).unwrap();
        assert_eq!(parent.reclaim_lazy_free_pages(1).unwrap(), 0);
        assert_eq!(parent.pt.query(start).unwrap().0, first.0);
        parent.discard_range(start, PAGE_SIZE_4K).unwrap();
        parent
            .populate_area(start, PAGE_SIZE_4K, MappingFlags::WRITE)
            .unwrap();
        assert_ne!(parent.pt.query(start).unwrap().0, first.0);
        assert_eq!(parent.resident_page_counts().anon, 1);
        parent.reset_uninstalled_for_loader().unwrap();
    }

    #[cfg(axtest)]
    #[axtest::axtest]
    fn private_cache_reads_fork_cow_and_truncate_retire_cache_owners() {
        use alloc::sync::Arc;

        use ax_fs_ng::{file::CachedFile, vfs::FileBackend};
        use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr};
        use ax_mm::paging::{MappingFlags, PagingError};
        use axfs_ng_vfs::{Location, Mountpoint, NodePermission};

        use super::super::super::{AddrSpace, HugePageAdvice, lifecycle::MmHandle};
        use crate::sync::Mutex;

        let (filesystem, memory_fs) = axfs_backends::memory::tmpfs_with_handle();
        let entry = memory_fs
            .create_anonymous_file(
                "private-cache-owners",
                NodePermission::from_bits_truncate(0o600),
                0,
                0,
            )
            .unwrap();
        let cache =
            CachedFile::get_or_create(Location::new(Mountpoint::new_root(&filesystem), entry))
                .unwrap();
        let contents = alloc::vec![0x41; PAGE_SIZE_4K * 2 + 17];
        cache.write_at(contents.as_slice(), 0).unwrap();
        let start = VirtAddr::from_usize(0x4a00_0000);
        let size = PAGE_SIZE_4K * 3;
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        let parent = Arc::new(Mutex::new(
            AddrSpace::new_empty(start, PAGE_SIZE_4K * 6).unwrap(),
        ));
        let parent_owner = MmHandle::from_arc(parent.clone()).unwrap();
        let operation = super::MappingOperation::new_cow(
            start,
            PAGE_SIZE_4K,
            FileBackend::Cached(cache.clone()),
            0,
            None,
            false,
        )
        .unwrap();
        parent
            .lock()
            .map(start, size, flags, false, operation.clone())
            .unwrap();
        let super::super::MappingOperationKind::Cow(backend) = &operation.kind else {
            unreachable!();
        };
        let space_id = parent.lock().id;
        let cancelled = backend
            .prepare_read_cache_page(space_id, None, start, PAGE_SIZE_4K, MappingFlags::READ)
            .unwrap()
            .unwrap();
        backend.cancel_page_publication(&cancelled).unwrap();
        // A canceled fault still owns its prepared page until cleanup returns.
        // A racing retry must reuse that exact cache-backed identity.
        let retry = backend
            .prepare_read_cache_page(space_id, None, start, PAGE_SIZE_4K, MappingFlags::READ)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&cancelled, &retry));
        backend.cancel_page_publication(&retry).unwrap();
        drop(retry);
        drop(cancelled);
        {
            let mut aspace = parent.lock();
            aspace
                .populate_area(start, size, MappingFlags::READ)
                .unwrap();
            for number in 0..2 {
                let pin = cache.pin_cached_page(number).unwrap();
                let (physical, pte_flags, _) = aspace
                    .pt
                    .query(start + number as usize * PAGE_SIZE_4K)
                    .unwrap();
                assert_eq!(physical.as_usize(), pin.paddr());
                assert!(!pte_flags.contains(MappingFlags::WRITE));
            }
            assert_eq!(aspace.resident_page_counts().file, 3);
            // Retained PROT_NONE leaves still own their backing, but already
            // grant no writable access and need no writeback protection.
            aspace
                .protect(start, PAGE_SIZE_4K, MappingFlags::USER)
                .unwrap();
            let (key, slot) = aspace.mapping_slots.iter().next().unwrap();
            let key = *key;
            let page = slot.page.clone();
            aspace.protect_mapping_slot(key, &page).unwrap();
            aspace.protect(start, PAGE_SIZE_4K, flags).unwrap();
            assert!(
                !aspace
                    .pt
                    .query(start)
                    .unwrap()
                    .1
                    .contains(MappingFlags::WRITE)
            );
        }
        let child = parent.lock().try_clone().unwrap();
        let child_owner = MmHandle::from_arc(child.clone()).unwrap();
        {
            let mut aspace = child.lock();
            aspace
                .protect(start, PAGE_SIZE_4K, MappingFlags::READ | MappingFlags::USER)
                .unwrap();
            aspace.write(start + 13, &[0x72]).unwrap();
            assert_eq!(aspace.resident_page_counts().anon, 1);
            assert!(
                !aspace
                    .pt
                    .query(start)
                    .unwrap()
                    .1
                    .contains(MappingFlags::WRITE)
            );
        }
        cache.write_at(&[0x33][..], 13).unwrap();
        let mut byte = [0];
        parent.lock().read(start + 13, &mut byte).unwrap();
        assert_eq!(byte, [0x33]);
        child.lock().read(start + 13, &mut byte).unwrap();
        assert_eq!(byte, [0x72]);
        let moved = start + PAGE_SIZE_4K * 4;
        {
            let mut aspace = child.lock();
            let old = start + PAGE_SIZE_4K;
            let source = aspace.mremap_source(old).unwrap();
            aspace
                .mremap_move_from_source(
                    &source,
                    old,
                    PAGE_SIZE_4K,
                    moved,
                    PAGE_SIZE_4K,
                    HugePageAdvice::Default,
                    false,
                    0,
                    false,
                    None,
                )
                .unwrap();
            // Drop the moved PTE and refault through the relocated file
            // coordinates, rather than only observing the preserved old PFN.
            aspace.discard_range(moved, PAGE_SIZE_4K).unwrap();
            aspace
                .populate_area(moved, PAGE_SIZE_4K, MappingFlags::READ)
                .unwrap();
            let pin = cache.pin_cached_page(1).unwrap();
            assert_eq!(aspace.pt.query(moved).unwrap().0.as_usize(), pin.paddr());
        }
        // TODO: Linux truncate unmaps private COW pages past EOF
        // (unmap_mapping_range(..., even_cows=1)); Starry still leaves
        // their stale anonymous copies mapped. See #2524 for the known gap.
        cache.set_len(0).unwrap();
        assert!(matches!(
            parent.lock().pt.query(start),
            Err(PagingError::NotMapped)
        ));
        assert!(matches!(
            child.lock().pt.query(moved),
            Err(PagingError::NotMapped)
        ));
        parent.lock().unmap(start, size).unwrap();
        child.lock().unmap(start, size).unwrap();
        child.lock().unmap(moved, PAGE_SIZE_4K).unwrap();
        drop(child_owner);
        drop(parent_owner);
    }

    #[cfg(axtest)]
    #[axtest::axtest]
    fn private_cache_read_fault_uses_caller_mm_pin_without_registry_lookup() {
        use alloc::sync::Arc;

        use ax_fs_ng::{file::CachedFile, vfs::FileBackend};
        use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
        use ax_mm::paging::MappingFlags;
        use ax_plat::arch::trap::PageFaultFlags;
        use axfs_ng_vfs::{Location, Mountpoint, NodePermission};

        use super::super::super::{
            AddrSpace, FaultResult,
            lifecycle::{MmHandle, PopulateAccess, rmap_mm_registry_lookup_count_for_test},
        };
        use crate::sync::Mutex;

        let (filesystem, memory_fs) = axfs_backends::memory::tmpfs_with_handle();
        let entry = memory_fs
            .create_anonymous_file(
                "private-cache-pin-reuse",
                NodePermission::from_bits_truncate(0o600),
                0,
                0,
            )
            .unwrap();
        let cache =
            CachedFile::get_or_create(Location::new(Mountpoint::new_root(&filesystem), entry))
                .unwrap();
        let contents = alloc::vec![0x5a; PAGE_SIZE_4K * 6];
        cache.write_at(contents.as_slice(), 0).unwrap();

        let start = VirtAddr::from_usize(0x4b00_0000);
        let size = PAGE_SIZE_4K * 6;
        let flags = MappingFlags::READ | MappingFlags::USER;
        let aspace = Arc::new(Mutex::new(AddrSpace::new_empty(start, size).unwrap()));
        let owner = MmHandle::from_arc(aspace.clone()).unwrap();
        let operation = super::MappingOperation::new_cow(
            start,
            PAGE_SIZE_4K,
            FileBackend::Cached(cache.clone()),
            0,
            None,
            false,
        )
        .unwrap();
        aspace
            .lock()
            .map(start, size, flags, false, operation.clone())
            .unwrap();

        let pin = owner.pin().unwrap();
        let before = rmap_mm_registry_lookup_count_for_test();
        assert_eq!(
            pin.handle_page_fault_result(start, PageFaultFlags::READ),
            FaultResult::Handled
        );
        assert_eq!(
            pin.handle_page_fault_result(start + PAGE_SIZE_4K, PageFaultFlags::READ),
            FaultResult::Handled
        );
        pin.populate_advised_range(
            VirtAddrRange::from_start_size(start + PAGE_SIZE_4K * 2, PAGE_SIZE_4K),
            PopulateAccess::Read,
            || false,
        )
        .unwrap();
        assert_eq!(
            rmap_mm_registry_lookup_count_for_test() - before,
            0,
            "pinned private file read faults must not lock MM_REGISTRY"
        );

        // Verify all three pages share the cached physical frames read-only.
        {
            let guard = aspace.lock();
            for page_idx in 0..3u32 {
                let cached = cache.pin_cached_page(page_idx).unwrap();
                let (paddr, pte_flags, _) = guard
                    .pt
                    .query(start + page_idx as usize * PAGE_SIZE_4K)
                    .unwrap();
                assert_eq!(paddr.as_usize(), cached.paddr());
                assert!(!pte_flags.contains(MappingFlags::WRITE));
            }
        }

        // Unpinned populate_area should look up MM_REGISTRY at most once per run,
        // not once per page.
        let before_populate = rmap_mm_registry_lookup_count_for_test();
        aspace
            .lock()
            .populate_area(
                start + PAGE_SIZE_4K * 3,
                PAGE_SIZE_4K * 3,
                MappingFlags::READ,
            )
            .unwrap();
        assert_eq!(
            rmap_mm_registry_lookup_count_for_test() - before_populate,
            1,
            "populate_area should pin the MM once per run rather than once per page"
        );

        // Dropping the last process owner while `pin` is still held transitions
        // the MM to Retiring; the pinned check must still reject read-cache
        // publication with ResourceBusy without touching MM_REGISTRY.
        let space_id = aspace.lock().id;
        let super::super::MappingOperationKind::Cow(backend) = &operation.kind else {
            unreachable!();
        };
        let prepare_at = |offset, id, mm_pin| {
            let mut file = backend.clone();
            file.file = Some((FileBackend::Cached(cache.clone()), start, offset, None));
            file.prepare_read_cache_page(id, mm_pin, start, PAGE_SIZE_4K, MappingFlags::READ)
        };
        let oversized = 1u64 << 44;
        assert!(matches!(
            prepare_at(u64::MAX - 1, space_id, Some(&pin)),
            Err(crate::StarryError::InvalidInput)
        ));
        assert!(matches!(
            prepare_at(oversized, space_id, Some(&pin)),
            Err(crate::StarryError::InvalidInput)
        ));
        aspace.lock().unmap(start, size).unwrap();
        drop(owner);
        let before_retiring = rmap_mm_registry_lookup_count_for_test();
        assert!(matches!(
            prepare_at(oversized, space_id, Some(&pin)),
            Err(crate::StarryError::ResourceBusy)
        ));
        assert!(matches!(
            backend.prepare_read_cache_page(
                space_id,
                Some(&pin),
                start,
                PAGE_SIZE_4K,
                MappingFlags::READ,
            ),
            Err(crate::StarryError::ResourceBusy)
        ));
        assert_eq!(
            rmap_mm_registry_lookup_count_for_test() - before_retiring,
            0,
            "retiring-MM check on existing MmPin must not lock MM_REGISTRY"
        );

        // An unregistered address space (bare exec/fork preparation) must still
        // fall back to Ok(None) when no MmPin is supplied.
        let unregistered = AddrSpace::new_empty(start, PAGE_SIZE_4K).unwrap();
        assert!(
            prepare_at(oversized, unregistered.id, None)
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .prepare_read_cache_page(
                    unregistered.id,
                    None,
                    start,
                    PAGE_SIZE_4K,
                    MappingFlags::READ,
                )
                .unwrap()
                .is_none()
        );
        drop(pin);
    }

    #[cfg(axtest)]
    #[axtest::axtest]
    fn private_file_fault_initializes_prefix_and_short_read_tail() {
        use ax_fs_ng::{file::CachedFile, vfs::FileBackend};
        use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr};
        use ax_mm::paging::MappingFlags;
        use ax_plat::mem::phys_to_virt;
        use axfs_ng_vfs::{Location, Mountpoint, NodePermission};

        let (filesystem, memory_fs) = axfs_backends::memory::tmpfs_with_handle();
        let entry = memory_fs
            .create_anonymous_file(
                "private-file-initialization",
                NodePermission::from_bits_truncate(0o600),
                0,
                0,
            )
            .unwrap();
        let cache =
            CachedFile::get_or_create(Location::new(Mountpoint::new_root(&filesystem), entry))
                .unwrap();
        let contents: alloc::vec::Vec<u8> = (0..256).map(|byte| (byte % 251 + 1) as u8).collect();
        assert_eq!(
            cache.write_at(contents.as_slice(), 0).unwrap(),
            contents.len()
        );
        let base = VirtAddr::from_usize(0x4800_0000);

        for (prefix, offset, end) in [
            (0, 0, None),
            (37, 11, None),
            (37, 11, Some(30)),
            (37, 11, Some(8192)),
            (0, 256, Some(256)),
            (0, 256, None),
        ] {
            let operation = super::MappingOperation::new_cow(
                base + prefix,
                PAGE_SIZE_4K,
                FileBackend::Cached(cache.clone()),
                offset,
                end,
                false,
            )
            .unwrap();
            let super::super::MappingOperationKind::Cow(backend) = &operation.kind else {
                unreachable!();
            };
            let prepared = backend.prepare_new_at_sized(base, PAGE_SIZE_4K, MappingFlags::READ);
            if end.is_none() && offset >= contents.len() as u64 {
                assert!(matches!(prepared, Err(crate::StarryError::BadAddress)));
                assert!(backend.pages.lock_irqsave().is_empty());
                continue;
            }
            let page = prepared.unwrap();
            let count = end
                .unwrap_or(contents.len() as u64)
                .min(contents.len() as u64)
                .saturating_sub(offset)
                .min((PAGE_SIZE_4K - prefix) as u64) as usize;
            let mut expected = alloc::vec![0; PAGE_SIZE_4K];
            expected[prefix..prefix + count]
                .copy_from_slice(&contents[offset as usize..offset as usize + count]);
            // SAFETY: successful preparation owns an initialized, unpublished
            // frame. No PTE, other task, or device can mutate these bytes.
            let actual = unsafe {
                core::slice::from_raw_parts(
                    phys_to_virt(page.frame().paddr()).as_ptr(),
                    PAGE_SIZE_4K,
                )
            };
            assert_eq!(actual, expected.as_slice());
            backend.discard_pending_page(&page);
            assert!(backend.pages.lock_irqsave().is_empty());
        }
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn private_mmap_rejects_fault_at_file_eof() {
        assert!(super::private_mmap_eof_check_for_test());
    }

    #[cfg(all(test, not(axtest)))]
    #[test]
    fn cow_file_max_read_len_boundary_rules_hold() {
        assert!(super::cow_file_max_read_len_boundary_rules_hold_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn cow_clone_failure_rollback_rules_hold() {
        assert!(super::cow_clone_failure_rollback_rules_hold_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn cow_try_clone_publishes_parent_and_child() {
        assert!(super::cow_try_clone_publishes_parent_and_child_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn cow_fault_unpublished_commit_failure_rolls_back() {
        assert!(super::cow_fault_unpublished_commit_failure_rolls_back_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn fault_receipt_records_resident_delta() {
        assert!(super::fault_receipt_records_resident_delta_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn stale_prepared_fault_cannot_reinstall_unmapped_page() {
        assert!(super::stale_prepared_fault_cannot_reinstall_unmapped_page_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn sparse_mapping_mutations_walk_only_occupied_leaves() {
        assert!(super::sparse_mapping_mutations_walk_only_occupied_leaves_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn madv_free_uses_page_state_and_write_fault_cancels() {
        assert!(super::madv_free_uses_page_state_and_write_fault_cancels_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn mprotect_unpublished_commit_restores_pte_and_vma() {
        assert!(super::mprotect_unpublished_commit_restores_pte_and_vma_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn mmap_unpublished_commit_restores_empty_preimage() {
        assert!(super::mmap_unpublished_commit_restores_empty_preimage_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn populate_unpublished_commit_restores_nonresident_preimage() {
        assert!(super::populate_unpublished_commit_restores_nonresident_preimage_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn populate_present_range_is_noop() {
        assert!(super::populate_present_range_is_noop_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn munmap_unpublished_commit_restores_mapping_preimage() {
        assert!(super::munmap_unpublished_commit_restores_mapping_preimage_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn fork_parent_unpublished_commit_restores_write() {
        assert!(super::fork_parent_unpublished_commit_restores_write_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn discard_unpublished_commit_restores_resident_page() {
        assert!(super::discard_unpublished_commit_restores_resident_page_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn extend_unpublished_commit_restores_vma_end() {
        assert!(super::extend_unpublished_commit_restores_vma_end_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn mremap_move_uses_one_receipt_and_preserves_max_rights() {
        assert!(super::mremap_move_uses_one_receipt_and_preserves_max_rights_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn mremap_unpublished_commit_restores_both_ranges() {
        assert!(super::mremap_unpublished_commit_restores_both_ranges_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn partial_thp_mremap_moves_one_subpage_without_copy() {
        assert!(super::partial_thp_mremap_moves_one_subpage_without_copy_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn huge_mapping_publishes_a_bound_split_deposit() {
        assert!(super::huge_mapping_publishes_a_bound_split_deposit_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn transparent_huge_allocation_falls_back_to_faulting_base_page() {
        assert!(super::transparent_huge_allocation_falls_back_to_faulting_base_page_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn transparent_huge_advice_faults_one_pmd() {
        assert!(super::transparent_huge_advice_faults_one_pmd_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn unpublished_huge_unmap_restores_its_split_deposit() {
        assert!(super::unpublished_huge_unmap_restores_its_split_deposit_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn partial_huge_mprotect_splits_slots_without_copying_the_page() {
        assert!(super::partial_huge_mprotect_splits_slots_without_copying_the_page_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn partial_huge_mprotect_unpublished_commit_restores_huge_leaf() {
        assert!(super::partial_huge_mprotect_unpublished_commit_restores_huge_leaf_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn partial_huge_munmap_retires_only_selected_slot() {
        assert!(super::partial_huge_munmap_retires_only_selected_slot_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn partial_huge_munmap_unpublished_commit_restores_huge_leaf() {
        assert!(super::partial_huge_munmap_unpublished_commit_restores_huge_leaf_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn split_exclusive_thp_write_reuses_subpage_without_copy() {
        assert!(super::split_exclusive_thp_write_reuses_subpage_without_copy_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn forked_split_thp_write_copies_only_faulting_subpage() {
        assert!(super::forked_split_thp_write_copies_only_faulting_subpage_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn discarded_split_thp_refaults_only_one_base_page() {
        assert!(super::discarded_split_thp_refaults_only_one_base_page_for_test());
    }

    #[cfg(all(test, axtest))]
    #[axtest::axtest]
    fn unpublished_loader_abort_is_not_a_published_mutation() {
        assert!(super::unpublished_loader_abort_is_not_a_published_mutation_for_test());
    }
}
