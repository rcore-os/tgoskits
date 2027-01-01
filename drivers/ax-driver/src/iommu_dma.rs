//! Device-scoped DMA address allocation for a bound IOMMU domain.
//!
//! One [`IommuDma`] owns the IOVA reservations of a translated device together
//! with the physical storage behind every translation it publishes. Storage never
//! comes from a device-address allocator: a [`PageRequest`] states the page
//! count, the layout alignment and the DMA usage, and the page allocator returns
//! the run whose physical start this backend programs and whose CPU mapping it
//! publishes. A cacheable run is owned by [`OwnedPages`], a coherent run by the
//! platform's [`NonCacheableDmaOwner`], so the release protocol of a backing is
//! decided by its type and never by an address.
//!
//! One [`Backing`] lives in the [`Record`] of a RAM translation, and it is
//! released only after the domain confirmed the IOTLB invalidation. A failed
//! invalidation keeps both the IOVA and the pages quarantined, because the device
//! may still reach them, and a backing never releases its pages from a
//! destructor: dropping this backend with retained records quarantines them
//! instead of returning memory that a live translation may still describe. The
//! caller-facing handle therefore carries an IOVA and the proven physical start
//! only; it is not a second owner and does not hide a second pointer into the
//! same run.
//!
//! Cacheable memory only reaches a non-coherent requester when the platform
//! reports real cache maintenance operations. A coherent requester needs none,
//! and no barrier is ever used in place of one.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    alloc::Layout,
    mem::ManuallyDrop,
    num::{NonZeroU64, NonZeroUsize},
    ptr::NonNull,
    sync::atomic::{Ordering, fence},
};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_memory_addr::VirtAddr;
use ax_sync::RawSpinLock;
use axklib::{KlibError, dma::NonCacheableDmaOwner};
use dma_api::{
    CacheOps, CpuMemoryType, DeviceDma, DmaAccessError, DmaAddr, DmaAllocHandle, DmaAllocation,
    DmaBinding, DmaCache, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId,
    DmaError, DmaMapHandle, DmaPhysAddr, DmaPhysRun, DmaSegment, DmaStreaming, SharedBinding,
    SharedPages,
};
use rdif_iommu::{IommuDomain, IommuError, MapPermissions};

const PAGE_SIZE: usize = 4096;

/// Permissions of one coherent backing.
///
/// The CPU mapping of this run is non-cacheable, so the translation has to publish
/// the same memory type; installing write-back attributes instead would put the
/// two agents at different points of coherency. A domain that cannot prove that
/// encoding refuses the request at this boundary.
const COHERENT_PERMISSIONS: MapPermissions = MapPermissions::READ
    .with(MapPermissions::WRITE)
    .with(MapPermissions::NORMAL_NC);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecordKind {
    Pending,
    Releasing,
    Contiguous,
    Coherent,
    Streaming,
    Shared,
    #[cfg(feature = "arm-smmu-v3")]
    Mmio,
    Quarantined,
}

/// Physical storage behind one published translation.
///
/// The variant decides the release protocol, so a run can never be freed through
/// the protocol of another path. Both owners are held in a [`ManuallyDrop`], so
/// dropping a backing never returns its pages: a destructor cannot prove that the
/// device stopped reaching the run, and returning the pages to the allocator while
/// a translation of them may still be live would let another owner receive memory
/// the device reaches. The pages only come back through [`Backing::release`],
/// after exactly one of two proofs exists: the translation was retired and its
/// IOTLB invalidation completed, or the run was never published to a device. A
/// backend destroyed with a retained record therefore quarantines its pages
/// instead of recycling them under a live translation.
enum Backing {
    /// Keeps shared exporter pages and CPU attributes live until invalidation.
    Shared(ManuallyDrop<SharedPages>),
    /// Cacheable pages owned by the page allocator.
    WriteBack(ManuallyDrop<OwnedPages>),
    /// Non-cacheable pages owned by the platform mapping.
    NonCacheable(ManuallyDrop<Box<dyn NonCacheableDmaOwner>>),
}

impl Backing {
    fn write_back(pages: OwnedPages) -> Self {
        Self::WriteBack(ManuallyDrop::new(pages))
    }

    fn non_cacheable(owner: Box<dyn NonCacheableDmaOwner>) -> Self {
        Self::NonCacheable(ManuallyDrop::new(owner))
    }

    /// Returns the run to the owner that created it.
    ///
    /// # Safety
    ///
    /// Every device must have stopped reaching this run, and this must be its only
    /// remaining handle: either the translation it backs is unmapped and its IOTLB
    /// invalidation completed, or the run was never published. This is the only
    /// release path; dropping a backing keeps the pages quarantined.
    unsafe fn release(self) -> Result<(), DmaError> {
        match self {
            Self::Shared(mut pages) => {
                // SAFETY: invalidation retired this binding; the pages' owner
                // remains responsible for any independent users.
                unsafe { ManuallyDrop::drop(&mut pages) };
                Ok(())
            }
            Self::WriteBack(mut pages) => {
                // SAFETY: the caller proved the run is unreachable and this is its
                // single owner, so the pages are returned exactly once.
                unsafe { ManuallyDrop::drop(&mut pages) };
                Ok(())
            }
            Self::NonCacheable(mut owner) => {
                // SAFETY: as above; the platform mapping owner is the only path that
                // may return a non-cacheable extent.
                let owner = unsafe { ManuallyDrop::take(&mut owner) };
                unsafe { owner.release() }.map_err(|error| {
                    log::error!(
                        "non-cacheable IOMMU backing release failed; pages retained: {error}"
                    );
                    DmaError::CoherentReleaseFailed
                })
            }
        }
    }
}

/// The whole-page extent one requested translation maps.
///
/// Both values are derived once from the caller's layout, before any page is
/// allocated, so no fallible layout step runs while this backend already owns a
/// backing. [`Extent::new`] leaves `mapped_len` a nonzero multiple of
/// [`PAGE_SIZE`] and `align` a power of two of at least one page.
#[derive(Clone, Copy)]
struct Extent {
    /// Layout the caller receives: the buffer the device-visible handle describes.
    layout: Layout,
    /// Whole pages the translation maps, which the backing has to cover.
    mapped_len: usize,
    /// Alignment both the physical run and the CPU mapping carry.
    align: usize,
}

impl Extent {
    fn new(layout: Layout) -> Result<Self, DmaError> {
        let mapped = page_layout(layout)?;
        Ok(Self {
            layout,
            mapped_len: mapped.size(),
            align: mapped.align(),
        })
    }
}

/// One allocated backing together with the addresses its owner reported.
///
/// The segment is the physical evidence of the whole run: it comes from the
/// allocator that handed the pages out and is revalidated before any translation
/// is programmed, so a device address is never substituted for it.
///
/// A backing in this state has reached no device, so returning it is always legal
/// and dropping the value does exactly that. Publication moves the backing into a
/// [`Record`], which is the only owner allowed to release it afterwards.
struct Allocated {
    backing: Option<Backing>,
    segment: PageSegment,
    extent: Extent,
}

impl Allocated {
    fn new(backing: Backing, segment: PageSegment, extent: Extent) -> Self {
        Self {
            backing: Some(backing),
            segment,
            extent,
        }
    }

    /// Whether the run is normal write-back memory the CPU caches.
    ///
    /// The backing decides this, not the record kind: a non-cacheable run carries
    /// its own attributes, so a device never needs the CPU's cache operations for
    /// it.
    fn is_cacheable(&self) -> bool {
        matches!(self.backing.as_ref(), Some(Backing::WriteBack(_)))
    }

    /// Moves the backing out so an explicit release can report what happened.
    fn take_backing(&mut self) -> Backing {
        self.backing
            .take()
            .expect("an unpublished backing is moved exactly once")
    }
}

impl Drop for Allocated {
    fn drop(&mut self) {
        let Some(backing) = self.backing.take() else {
            return;
        };
        // No device ever received an address of this run, so returning it cannot
        // expose memory. Every failure of `map_backing` releases explicitly and
        // reports the reason, so reaching this point means a backing was abandoned,
        // which the log records instead of the pages being leaked silently.
        log::error!("IOMMU DMA backing abandoned before publication; returning it to its owner");
        // SAFETY: nothing outside this owner ever received an address of this run.
        if let Err(error) = unsafe { backing.release() } {
            log::error!("abandoned IOMMU DMA backing could not be released: {error}");
        }
    }
}

struct Record {
    len: usize,
    kind: RecordKind,
    backing: Option<Backing>,
    shared_runs: Option<Box<[DmaPhysRun]>>,
}

/// Sorted IOVA reservation table expandable outside `RawSpinLock`.
///
/// Removing an entry never frees backing memory or drops `Record` while locked;
/// callers drop the returned `Record` and any replaced buffer after unlocking.
struct RecordTable {
    entries: Vec<(u64, Record)>,
}

impl RecordTable {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn has_spare_capacity(&self) -> bool {
        self.entries.len() < self.entries.capacity()
    }

    #[cfg(test)]
    fn get(&self, iova: &u64) -> Option<&Record> {
        let index = self.entries.binary_search_by_key(iova, |&(k, _)| k).ok()?;
        Some(&self.entries[index].1)
    }

    fn get_mut(&mut self, iova: &u64) -> Option<&mut Record> {
        let index = self.entries.binary_search_by_key(iova, |&(k, _)| k).ok()?;
        Some(&mut self.entries[index].1)
    }

    fn iter(&self) -> impl Iterator<Item = (&u64, &Record)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    fn values(&self) -> impl Iterator<Item = &Record> {
        self.entries.iter().map(|(_, v)| v)
    }

    fn insert_within_capacity(&mut self, iova: u64, record: Record) {
        assert!(
            self.has_spare_capacity(),
            "record table insertion requires pre-reserved capacity"
        );
        match self.entries.binary_search_by_key(&iova, |&(k, _)| k) {
            Ok(index) => {
                self.entries[index].1 = record;
            }
            Err(index) => {
                self.entries.insert(index, (iova, record));
            }
        }
    }

    fn remove(&mut self, iova: &u64) -> Option<Record> {
        let index = self.entries.binary_search_by_key(iova, |&(k, _)| k).ok()?;
        Some(self.entries.remove(index).1)
    }

    /// Moves all live entries into `grown` and returns the drained old buffer
    /// so the caller frees it after releasing the lock.
    fn swap_backing(&mut self, mut grown: Vec<(u64, Record)>) -> Vec<(u64, Record)> {
        debug_assert!(grown.is_empty());
        debug_assert!(grown.capacity() >= self.entries.len());
        grown.append(&mut self.entries);
        core::mem::replace(&mut self.entries, grown)
    }
}

/// One allocator is shared by every DMA capability (and PCI MSI lease, when
/// enabled) of a translated device. `records` reserves both active and
/// quarantined IOVA ranges, and it holds the only release path of the backing of
/// each of them.
pub(crate) struct IommuDma {
    domain: Arc<dyn IommuDomain>,
    /// Coherency reported for the requester this backend was bound to.
    ///
    /// It decides whether cacheable memory may be handed to the device at all,
    /// so it is captured once instead of being re-derived from an allocation.
    coherency: DmaCoherency,
    /// Optional inclusive physical-address limit for shared translated runs.
    shared_phys_limit: Option<u64>,
    records: RawSpinLock<RecordTable>,
}

impl IommuDma {
    pub(crate) fn new(domain: Arc<dyn IommuDomain>, coherency: DmaCoherency) -> Self {
        assert_ne!(domain.id().0, 0, "IOMMU domain ID must be nonzero");
        Self {
            shared_phys_limit: domain.physical_limit(),
            domain,
            coherency,
            records: RawSpinLock::new_initialized(RecordTable::new()),
        }
    }

    pub(crate) fn device(self: &Arc<Self>, info: DmaDeviceInfo) -> Result<DeviceDma, DmaError> {
        DeviceDma::new_shared(info, self.clone())
    }
}

// SAFETY: successful handles retain their unique backing until retirement;
// failed retirement leaves the backing quarantined instead of reusing it.
unsafe impl DmaAllocation for IommuDma {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        self.allocate(constraints, layout, RecordKind::Contiguous)
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.release_mapping(handle.dma_addr().as_u64(), RecordKind::Contiguous)
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        self.allocate(constraints, layout, RecordKind::Coherent)
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        self.release_mapping(handle.dma_addr().as_u64(), RecordKind::Coherent)
    }
}

// SAFETY: mappings retain their device backing until retirement, and borrowed
// caller buffers remain separate from any translation retained on failure.
unsafe impl DmaStreaming for IommuDma {
    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        constraints.validate_range(DmaAddr::from(0), size.get())?;
        let layout = Layout::from_size_align(size.get(), constraints.align.max(1))?;
        // The extent is derived before any page is allocated, so no fallible layout
        // step runs while this backend already owns a backing.
        let extent = Extent::new(layout)?;
        // A streaming mapping always runs on adapter-owned bounce pages. The
        // borrowed source may be released even when an IOTLB invalidation fails on
        // unmap, so it never becomes the physical backing of a translation.
        self.require_cache_maintenance()?;
        // Reject unsupported access before taking bounce pages or an IOVA.
        // In particular, never widen a write-only request to read-write.
        let permissions = direction_permissions(direction);
        if !self.domain.supports_permissions(permissions) {
            return Err(DmaError::Unsupported("streaming IOMMU direction"));
        }
        let allocated = write_back_pages(extent)?;
        let outer = self.map_backing(allocated, constraints, RecordKind::Streaming, permissions)?;
        // SAFETY: `addr` remains caller-owned for the mapping lifetime by the
        // DmaStreaming contract. `outer` describes the separately owned bounce pages the
        // record retains until IOTLB invalidation; the handle carries the bounce
        // CPU mapping and no owner of its own.
        Ok(unsafe { DmaMapHandle::new(addr, outer.dma_addr(), layout, Some(outer.as_ptr())) })
    }

    unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        self.release_mapping(handle.dma_addr().as_u64(), RecordKind::Streaming)
    }
}

impl DmaBinding for IommuDma {
    fn domain_id(&self) -> DmaDomainId {
        DmaDomainId::Translated(NonZeroU64::new(self.domain.id().0).expect("valid domain ID"))
    }

    fn map_shared(
        self: Arc<Self>,
        pages: SharedPages,
        direction: DmaDirection,
        constraints: DmaConstraints,
    ) -> Result<SharedBinding, DmaAccessError> {
        map_shared_pages(self, pages, direction, constraints)
    }

    fn shared_phys_limit(&self) -> Option<u64> {
        self.shared_phys_limit
    }
}

impl DmaCache for IommuDma {
    fn cache_ops(&self) -> Option<&dyn CacheOps> {
        axklib::klib::dma_has_cache_maintenance().then_some(self)
    }

    unsafe fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if size == 0 {
            return;
        }
        let ops = self
            .cache_ops()
            .expect("admitted DMA backend lost cache maintenance");
        // The range starts inside a page-owned allocation aligned to a whole page,
        // so every cache line it touches belongs to this allocation.
        // SAFETY: the caller supplies an in-bounds range of this live handle.
        let addr = unsafe { handle.as_ptr().add(offset) };
        // SAFETY: the caller grants exclusive ownership of this valid handle range.
        match direction {
            // A device that only reads cannot replace memory, so writing the CPU's
            // dirty lines back is enough and discarding them would only cost the
            // CPU its copy.
            DmaDirection::ToDevice => unsafe { ops.flush(addr, size) },
            // A write-capable device may replace any byte of the range, and the
            // range can start or end inside a line whose remaining bytes are still
            // CPU-owned, so the line reaches memory before it is dropped for the
            // device's writes.
            DmaDirection::FromDevice | DmaDirection::Bidirectional => unsafe {
                ops.flush_invalidate(addr, size)
            },
        }
    }

    unsafe fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
        coherency: DmaCoherency,
    ) {
        if size == 0 {
            return;
        }
        // Every streaming mapping of this backend is served by its own bounce
        // pages. A handle without them breaks that invariant, and maintaining the
        // caller's buffer instead would move data no device ever reads.
        let bounce = handle
            .bounce_ptr()
            .expect("IOMMU DMA streaming handles always own bounce pages");
        // SAFETY: the caller supplies an in-bounds range of the owned bounce extent.
        let device_view = unsafe { bounce.add(offset) };
        if matches!(
            direction,
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        ) {
            // SAFETY: the caller keeps the source range live and exclusively owned.
            let source = unsafe { handle.as_ptr().add(offset) };
            // SAFETY: both pointers cover `size` valid bytes of this mapping, and
            // the bounce run is separate from the caller's buffer.
            unsafe {
                device_view
                    .as_ptr()
                    .copy_from_nonoverlapping(source.as_ptr(), size);
            }
        }
        if coherency != DmaCoherency::NonCoherent {
            return;
        }
        let ops = self
            .cache_ops()
            .expect("admitted DMA backend lost cache maintenance");
        // SAFETY: the caller grants exclusive ownership of this valid handle range.
        match direction {
            DmaDirection::ToDevice => unsafe { ops.flush(device_view, size) },
            DmaDirection::FromDevice | DmaDirection::Bidirectional => unsafe {
                ops.flush_invalidate(device_view, size)
            },
        }
    }
}

impl CacheOps for IommuDma {
    unsafe fn flush(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        // The barrier orders this CPU's earlier stores before the maintenance
        // operation; the write-back itself is the platform's real cache operation.
        barrier();
        axklib::klib::dma_cache_clean(VirtAddr::from_usize(addr.as_ptr() as usize), size);
    }

    unsafe fn invalidate(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        axklib::klib::dma_cache_invalidate(VirtAddr::from_usize(addr.as_ptr() as usize), size);
        barrier();
    }

    unsafe fn flush_invalidate(&self, addr: NonNull<u8>, size: usize) {
        if size == 0 {
            return;
        }
        barrier();
        axklib::klib::dma_cache_clean_invalidate(
            VirtAddr::from_usize(addr.as_ptr() as usize),
            size,
        );
        barrier();
    }
}

impl IommuDma {
    fn allocate(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
        kind: RecordKind,
    ) -> Result<DmaAllocHandle, DmaError> {
        constraints.validate_range(DmaAddr::from(0), layout.size())?;
        Layout::from_size_align(0, constraints.align.max(1))?;
        // The whole-page extent exists before a backing does, so nothing fallible
        // runs while this backend already owns pages.
        let extent = Extent::new(layout)?;
        let allocated = match kind {
            RecordKind::Contiguous => {
                self.require_cache_maintenance()?;
                write_back_pages(extent)?
            }
            // A non-cacheable allocation is ready once the platform mapping
            // exists, so the write-back maintenance requirement does not apply. It
            // also only reaches the device when the domain really installs that
            // memory type: the refusal happens here, before any page is requested,
            // so an unsupported domain leaves neither a backing nor a translation
            // behind and the limitation stays visible to the caller instead of
            // silently falling back to write-back attributes.
            RecordKind::Coherent => {
                if !self.domain.supports_permissions(COHERENT_PERMISSIONS) {
                    log::error!(
                        "IOMMU domain cannot install Normal non-cacheable attributes; refusing a \
                         coherent backing instead of mapping it write-back"
                    );
                    return Err(DmaError::Unsupported("non-cacheable IOMMU attributes"));
                }
                non_cacheable_pages(extent)?
            }
            _ => unreachable!("only contiguous and coherent allocations allocate pages"),
        };
        let permissions = match kind {
            RecordKind::Coherent => COHERENT_PERMISSIONS,
            _ => MapPermissions::READ | MapPermissions::WRITE,
        };
        self.map_backing(allocated, constraints, kind, permissions)
    }
}

impl IommuDma {
    /// Refuses cacheable memory for a requester whose platform cannot maintain it.
    ///
    /// Only the paths that hand cacheable memory to a non-coherent device call
    /// this: a non-cacheable allocation carries its own attributes, and a coherent
    /// device observes the CPU's caches through hardware, so neither needs a
    /// transition. A barrier never stands in for a missing maintenance operation.
    fn require_cache_maintenance(&self) -> Result<(), DmaError> {
        if self.coherency == DmaCoherency::NonCoherent && self.cache_ops().is_none() {
            log::error!(
                "non-coherent IOMMU requester has no cache maintenance; refusing cacheable DMA \
                 memory"
            );
            return Err(DmaError::Unsupported("cache maintenance"));
        }
        Ok(())
    }

    /// Maps one MSI target page. The returned lease keeps the translation and
    /// its IOVA reservation alive until the PCI interrupt lease is dropped.
    #[cfg(feature = "arm-smmu-v3")]
    pub(crate) fn map_mmio_page(
        self: &Arc<Self>,
        physical: u64,
        dma_mask: u64,
    ) -> Result<MsiMapping, DmaError> {
        let page = physical & !(PAGE_SIZE as u64 - 1);
        let iova = self.reserve(
            PAGE_SIZE,
            PAGE_SIZE,
            DmaConstraints::new(dma_mask),
            PAGE_SIZE,
            Some(page),
        )?;
        if let Err(error) = self.domain.map_pages(
            iova,
            page,
            PAGE_SIZE,
            MapPermissions::WRITE | MapPermissions::MMIO,
        ) {
            // A single-page map must be atomic on failure. The SMMUv3 core
            // checks and allocates its leaf table before publishing the PTE.
            let removed = self.records.lock_irqsave().remove(&iova);
            drop(removed);
            return Err(map_install_error(error));
        }
        self.finish_reservation(iova, RecordKind::Mmio, None);
        Ok(MsiMapping {
            backend: self.clone(),
            physical_page: page,
            iova,
        })
    }

    fn reserve_shared(
        &self,
        iova_len: usize,
        visible_len: usize,
        constraints: DmaConstraints,
        align: usize,
        avoid_physical: Option<u64>,
        runs: &[DmaPhysRun],
    ) -> Result<u64, DmaAccessError> {
        let mut shared_runs = alloc::vec::Vec::new();
        shared_runs
            .try_reserve_exact(runs.len())
            .map_err(|_| DmaError::NoMemory)?;
        shared_runs.extend_from_slice(runs);
        self.reserve_inner(
            iova_len,
            visible_len,
            constraints,
            align,
            avoid_physical,
            Some(shared_runs.into_boxed_slice()),
        )
    }

    #[cfg(feature = "arm-smmu-v3")]
    fn finish_reservation(&self, iova: u64, kind: RecordKind, backing: Option<Backing>) {
        let mut records = self.records.lock_irqsave();
        let record = records
            .get_mut(&iova)
            .expect("IOVA reservation must remain live until publication");
        debug_assert_eq!(record.kind, RecordKind::Pending);
        record.kind = kind;
        record.backing = backing;
    }

    fn take_pending_backing(&self, iova: u64) -> Option<Backing> {
        let removed = self.records.lock_irqsave().remove(&iova);
        removed.and_then(|record| record.backing)
    }

    /// Publishes one translation for an already allocated backing.
    ///
    /// The complete run is cleared before any PTE is published, so a device can
    /// never read a previous owner's data through the tail of a partially used
    /// page or through a Stage 1 write mapping. Only the caller's layout is
    /// exposed: the page rounding stays inside the translation.
    ///
    /// Every step runs on values the caller prepared before a backing existed, so
    /// no fallible layout work happens while pages are owned. A failure that keeps
    /// the device from receiving an address of this run releases the backing and
    /// reports it; a failure that leaves a translation in place moves the backing
    /// into the quarantined record, which never releases it on drop.
    fn map_backing(
        &self,
        mut allocated: Allocated,
        constraints: DmaConstraints,
        kind: RecordKind,
        permissions: MapPermissions,
    ) -> Result<DmaAllocHandle, DmaError> {
        let extent = allocated.extent;
        let segment = match proven_segment(allocated.segment, extent.mapped_len, extent.align) {
            Ok(segment) => segment,
            Err(error) => return Err(release_unpublished(allocated.take_backing(), error)),
        };
        let physical = DmaPhysAddr::new(segment.physical_start.as_usize() as u64);
        let cpu_addr = match cpu_pointer(segment) {
            Ok(cpu_addr) => cpu_addr,
            Err(error) => return Err(release_unpublished(allocated.take_backing(), error)),
        };
        // SAFETY: `allocated` is the only owner of this writable run and it has not
        // been published to a device yet, so clearing the complete mapped extent
        // races nothing.
        unsafe { cpu_addr.as_ptr().write_bytes(0, extent.mapped_len) };
        // The device must observe the cleared bytes through the memory type this
        // mapping installs, so publish them before the first PTE exists. A cacheable
        // run handed to a non-coherent requester is really cleaned by the platform
        // operation here -- `require_cache_maintenance` already made that operation
        // mandatory for this requester, and the clean covers the whole mapped extent
        // including the tail beyond the caller's length. A non-cacheable run carries
        // its own attributes and a coherent requester snoops the CPU's caches, so
        // both only need the store ordering.
        if allocated.is_cacheable() && self.coherency == DmaCoherency::NonCoherent {
            let ops = self
                .cache_ops()
                .expect("admitted DMA backend lost cache maintenance");
            // SAFETY: the unpublished backing exclusively owns this complete mapped extent.
            unsafe { ops.flush(cpu_addr, extent.mapped_len) };
        } else {
            barrier();
        }
        let iova = match self.reserve(
            extent.mapped_len,
            extent.layout.size(),
            constraints,
            extent.layout.align(),
            Some(physical.as_u64()),
        ) {
            Ok(iova) => iova,
            Err(error) => return Err(release_unpublished(allocated.take_backing(), error)),
        };

        // Move the backing into the pending record before installing any PTE so
        // an unwinding panic quarantines the pages instead of freeing them.
        self.install_pending_backing(iova, allocated.take_backing());
        let mut guard = RecordQuarantineGuard::arm(self, iova);
        let mut mapped = 0usize;
        while mapped < extent.mapped_len {
            let offset = mapped as u64;
            if let Err(error) = self.domain.map_pages(
                iova + offset,
                physical.as_u64() + offset,
                PAGE_SIZE,
                permissions,
            ) {
                let rollback = if mapped == 0 {
                    Ok(())
                } else {
                    self.domain.unmap_and_sync(iova, mapped)
                };
                guard.disarm();
                if rollback.is_err() {
                    // The device may retain a stale translation, so the IOVA and
                    // its backing stay permanently quarantined.
                    self.quarantine_reservation(iova);
                    return Err(DmaError::UnmapFailed);
                }
                // The rollback invalidated every published PTE, so no device reaches
                // this run any more and returning it is legal.
                let backing = self
                    .take_pending_backing(iova)
                    .expect("pending reservation must hold its backing");
                return Err(release_unpublished(backing, map_install_error(error)));
            }
            mapped += PAGE_SIZE;
        }

        guard.disarm();
        self.promote_pending(iova, kind);
        // SAFETY: the record keeps the single owner of these pages and releases it
        // only after a successful IOTLB invalidation, so the run stays live for the
        // lifetime of the translation. The published handle carries the proven
        // physical start and the CPU mapping of that same run; it holds no release
        // record, because the backend record above is the only release path.
        Ok(unsafe {
            DmaAllocHandle::new_contiguous_physical(
                cpu_addr,
                cpu_addr,
                physical,
                DmaAddr::from(iova),
                extent.layout,
            )
        })
    }

    fn reserve(
        &self,
        len: usize,
        visible_len: usize,
        constraints: DmaConstraints,
        align: usize,
        avoid_physical: Option<u64>,
    ) -> Result<u64, DmaError> {
        self.reserve_inner(len, visible_len, constraints, align, avoid_physical, None)
            .map_err(|error| match error {
                DmaAccessError::Dma(error) => error,
                _ => unreachable!("ordinary IOVA reservation cannot report shared-page conflict"),
            })
    }

    fn reserve_inner(
        &self,
        iova_len: usize,
        visible_len: usize,
        constraints: DmaConstraints,
        align: usize,
        avoid_physical: Option<u64>,
        shared_runs: Option<Box<[DmaPhysRun]>>,
    ) -> Result<u64, DmaAccessError> {
        self.reserve_inner_with(
            ReserveArgs {
                iova_len,
                visible_len,
                constraints,
                align,
                avoid_physical,
                shared_runs,
            },
            |new_cap| {
                let mut grown = Vec::new();
                grown
                    .try_reserve_exact(new_cap)
                    .map_err(|_| DmaError::NoMemory)?;
                Ok(grown)
            },
        )
    }

    fn reserve_inner_with(
        &self,
        args: ReserveArgs,
        mut grow_backing: impl FnMut(usize) -> Result<Vec<(u64, Record)>, DmaError>,
    ) -> Result<u64, DmaAccessError> {
        let ReserveArgs {
            iova_len,
            visible_len,
            constraints,
            align,
            avoid_physical,
            mut shared_runs,
        } = args;
        let window = self.domain.window();
        let floor = (window.start as u128).max(PAGE_SIZE as u128);
        let window_end = window.end as u128;
        let mask_end = constraints.max_dma_addr as u128 + 1;
        let align = Layout::from_size_align(0, align.max(1))
            .map_err(DmaError::from)?
            .align();
        let constraint_align = Layout::from_size_align(0, constraints.align.max(1))
            .map_err(DmaError::from)?
            .align();
        let alignment = align.max(constraint_align).max(PAGE_SIZE) as u128;
        let request = IovaRequest {
            iova_len: iova_len as u128,
            visible_len: visible_len as u128,
            mask_end,
            align: alignment,
            boundary: constraints.boundary,
            avoid_physical,
        };

        loop {
            let current_len = {
                let mut records = self.records.lock_irqsave();
                if shared_runs.as_ref().is_some_and(|requested| {
                    records.values().any(|record| {
                        record.shared_runs.as_ref().is_some_and(|existing| {
                            requested.iter().any(|requested| {
                                existing
                                    .iter()
                                    .any(|existing| phys_runs_overlap(requested, existing))
                            })
                        })
                    })
                }) {
                    return Err(DmaAccessError::Busy);
                }

                let mut cursor = floor;
                let mut available = None;
                for (&occupied_start, occupied) in records.iter() {
                    let gap_end = (occupied_start as u128).min(window_end);
                    available = find_in_gap(cursor, gap_end, request);
                    if available.is_some() {
                        break;
                    }
                    cursor = cursor.max(occupied_start as u128 + occupied.len as u128);
                    if cursor >= window_end {
                        return Err(DmaError::NoIova.into());
                    }
                }

                let iova = available
                    .or_else(|| find_in_gap(cursor, window_end, request))
                    .ok_or(DmaError::NoIova)?;
                constraints.validate_segment(DmaSegment::new(
                    DmaAddr::from(iova),
                    NonZeroUsize::new(visible_len).ok_or(DmaError::ZeroSizedBuffer)?,
                ))?;
                if records.has_spare_capacity() {
                    records.insert_within_capacity(
                        iova,
                        Record {
                            len: iova_len,
                            kind: RecordKind::Pending,
                            backing: None,
                            shared_runs: shared_runs.take(),
                        },
                    );
                    return Ok(iova);
                }
                records.len()
            };

            // Grow outside `lock_irqsave`, then re-lock and re-check overlap and gap.
            let needed = current_len.checked_add(1).ok_or(DmaError::NoMemory)?;
            let new_cap = current_len.saturating_mul(2).max(16).max(needed);
            let grown = grow_backing(new_cap)?;
            let old_backing = {
                let mut records = self.records.lock_irqsave();
                if records.has_spare_capacity() || grown.capacity() <= records.len() {
                    grown
                } else {
                    records.swap_backing(grown)
                }
            };
            drop(old_backing);
        }
    }

    fn install_pending_backing(&self, iova: u64, backing: Backing) {
        let mut records = self.records.lock_irqsave();
        let record = records
            .get_mut(&iova)
            .expect("IOVA reservation must remain live before map_pages");
        debug_assert_eq!(record.kind, RecordKind::Pending);
        debug_assert!(record.backing.is_none());
        record.backing = Some(backing);
    }

    fn promote_pending(&self, iova: u64, kind: RecordKind) {
        let mut records = self.records.lock_irqsave();
        let record = records
            .get_mut(&iova)
            .expect("IOVA reservation must remain live until promotion");
        debug_assert_eq!(record.kind, RecordKind::Pending);
        record.kind = kind;
    }

    fn release_mapping(&self, iova: u64, expected: RecordKind) -> Result<(), DmaError> {
        let len = {
            let mut records = self.records.lock_irqsave();
            let record = records.get_mut(&iova).ok_or(DmaError::UnmapFailed)?;
            if record.kind != expected {
                return Err(DmaError::UnmapFailed);
            }
            record.kind = RecordKind::Releasing;
            record.len
        };

        // Keep a no-alloc, no-domain quarantine guard armed across invalidation
        // so an unwinding panic retains the record and its backing too.
        let mut guard = RecordQuarantineGuard::arm(self, iova);
        // A failed sync leaves this reservation and its physical backing in
        // place. No allocator may reuse either resource afterward.
        if self.domain.unmap_and_sync(iova, len).is_err() {
            guard.disarm();
            self.quarantine_reservation(iova);
            return Err(DmaError::UnmapFailed);
        }

        guard.disarm();
        let record = self
            .records
            .lock_irqsave()
            .remove(&iova)
            .expect("mapped IOVA must remain reserved until release");
        match record.backing {
            // SAFETY: the IOTLB invalidation above succeeded, so no device reaches
            // this run and its owner may take the pages back.
            Some(backing) => unsafe { backing.release() },
            None => Ok(()),
        }
    }

    fn quarantine_reservation(&self, iova: u64) {
        let mut records = self.records.lock_irqsave();
        if let Some(record) = records.get_mut(&iova) {
            quarantine_record(record);
        }
    }
}

/// Installs one persistent IOVA view covering `pages.len()` in logical order.
///
/// Device address mask, boundary, and segment-size constraints apply to the
/// logical visible length (`pages.len()`). IOVA reservation and page mapping
/// round up to whole pages covering `pages.len()`; any trailing padding pages
/// beyond that coverage are not mapped or exposed to the device.
fn map_shared_pages(
    backend: Arc<IommuDma>,
    pages: SharedPages,
    direction: DmaDirection,
    constraints: DmaConstraints,
) -> Result<SharedBinding, DmaAccessError> {
    let logical_len = pages.len();
    constraints.validate_range(DmaAddr::from(0), logical_len)?;
    Layout::from_size_align(0, constraints.align.max(1)).map_err(DmaError::from)?;
    let phys_limit = backend
        .shared_phys_limit
        .ok_or(DmaError::Unsupported("shared physical limit"))?;
    let (iova_len, covered_runs) = shared_mapping_runs(pages.runs(), logical_len)?;
    for run in &covered_runs {
        let tail = run
            .start
            .as_u64()
            .checked_add((run.len.get() - 1) as u64)
            .ok_or(DmaError::MappingFailed)?;
        if tail > phys_limit {
            return Err(DmaError::MappingFailed.into());
        }
    }
    let proof = pages.binding_proof()?;
    let segment_len = NonZeroUsize::new(logical_len).ok_or(DmaError::MappingFailed)?;
    let permissions = shared_permissions(&backend, pages.memory_type(), direction)?;

    let mut segments = alloc::vec::Vec::new();
    segments
        .try_reserve_exact(1)
        .map_err(|_| DmaError::NoMemory)?;
    let iova = backend.reserve_shared(
        iova_len,
        logical_len,
        constraints,
        constraints.align.max(PAGE_SIZE),
        None,
        &covered_runs,
    )?;
    // Allocate the lease owner before programming page-table entries so no
    // fallible allocation remains once the reservation holds `pages`.
    let mut owner = match Box::try_new(SharedMappingLease {
        backend: None,
        iova,
    }) {
        Ok(owner) => owner,
        Err(_) => {
            let removed = backend.records.lock_irqsave().remove(&iova);
            drop(removed);
            return Err(DmaError::NoMemory.into());
        }
    };

    // Move `pages` into the pending record before installing any PTE so an
    // unwinding panic keeps the backing and quarantines its gate and IOVA.
    backend.install_pending_backing(iova, Backing::Shared(ManuallyDrop::new(pages)));
    let mut guard = RecordQuarantineGuard::arm(&backend, iova);
    let mut mapped = 0usize;
    for run in &covered_runs {
        let mut offset = 0usize;
        while offset < run.len.get() {
            let iova_page = iova + mapped as u64;
            let physical_page = run.start.as_u64() + offset as u64;
            if let Err(error) =
                backend
                    .domain
                    .map_pages(iova_page, physical_page, PAGE_SIZE, permissions)
            {
                let rollback_err =
                    mapped != 0 && backend.domain.unmap_and_sync(iova, mapped).is_err();
                guard.disarm();
                if rollback_err {
                    backend.quarantine_reservation(iova);
                    return Err(DmaError::UnmapFailed.into());
                }
                if let Some(backing) = backend.take_pending_backing(iova) {
                    // SAFETY: rollback succeeded or nothing was mapped.
                    let _ = unsafe { backing.release() };
                }
                return Err(map_install_error(error).into());
            }
            mapped += PAGE_SIZE;
            offset += PAGE_SIZE;
        }
    }
    debug_assert_eq!(mapped, iova_len);

    guard.disarm();
    drop(guard);
    segments.push(DmaSegment::new(DmaAddr::from(iova), segment_len));
    backend.promote_pending(iova, RecordKind::Shared);
    owner.backend = Some(backend);
    // SAFETY: the record pins all shared pages and `proof` comes from the exact
    // `SharedPages` moved into that record. The lease synchronously removes the
    // IOVA and retains the record if invalidation cannot be confirmed.
    Ok(unsafe { SharedBinding::new(segments.into_boxed_slice(), owner, proof) })
}

/// Validates page alignment and trims trailing padding pages beyond the
/// minimum whole-page prefix required to cover `logical_len`.
fn shared_mapping_runs(
    runs: &[DmaPhysRun],
    logical_len: usize,
) -> Result<(usize, alloc::vec::Vec<DmaPhysRun>), DmaError> {
    let iova_len = logical_len
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(DmaError::MappingFailed)?;
    let mut covered = alloc::vec::Vec::new();
    let mut remaining = iova_len;
    for run in runs {
        if !run.start.as_u64().is_multiple_of(PAGE_SIZE as u64)
            || !run.len.get().is_multiple_of(PAGE_SIZE)
        {
            return Err(DmaError::MappingFailed);
        }
        if remaining == 0 {
            continue;
        }
        let take = run.len.get().min(remaining);
        let len = NonZeroUsize::new(take).ok_or(DmaError::MappingFailed)?;
        covered.try_reserve(1).map_err(|_| DmaError::NoMemory)?;
        covered.push(DmaPhysRun {
            start: run.start,
            len,
        });
        remaining -= take;
    }
    if remaining != 0 {
        return Err(DmaError::MappingFailed);
    }
    Ok((iova_len, covered))
}

/// Quarantines a reservation record if an unwinding panic exits an install,
/// rollback, or invalidation step before completion.
///
/// `Drop` performs no allocation, no domain calls, and no secondary panic.
struct RecordQuarantineGuard<'a> {
    backend: &'a IommuDma,
    iova: u64,
    armed: bool,
}

impl<'a> RecordQuarantineGuard<'a> {
    fn arm(backend: &'a IommuDma, iova: u64) -> Self {
        Self {
            backend,
            iova,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RecordQuarantineGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.backend.quarantine_reservation(self.iova);
        }
    }
}

fn quarantine_record(record: &mut Record) {
    record.kind = RecordKind::Quarantined;
    if let Some(Backing::Shared(pages)) = &record.backing {
        pages.quarantine();
    }
}

/// Chooses the minimum page-table permissions for one shared access direction.
fn shared_permissions(
    backend: &IommuDma,
    memory_type: CpuMemoryType,
    direction: DmaDirection,
) -> Result<MapPermissions, DmaAccessError> {
    if memory_type == CpuMemoryType::WriteBack && backend.coherency == DmaCoherency::NonCoherent {
        backend.require_cache_maintenance()?;
    }
    let mut permissions = direction_permissions(direction);
    if memory_type == CpuMemoryType::NonCacheable && !backend.domain.preserves_ram_attributes() {
        permissions = permissions.with(MapPermissions::NORMAL_NC);
    }
    if !backend.domain.supports_permissions(permissions) {
        return Err(DmaError::Unsupported("shared IOMMU permissions").into());
    }
    Ok(permissions)
}

/// Minimum device access bits, independent of the backing's memory type.
fn direction_permissions(direction: DmaDirection) -> MapPermissions {
    match direction {
        DmaDirection::ToDevice => MapPermissions::READ,
        DmaDirection::FromDevice => MapPermissions::WRITE,
        DmaDirection::Bidirectional => MapPermissions::READ | MapPermissions::WRITE,
    }
}

/// Owns the release of a persistent shared IOVA mapping.
struct SharedMappingLease {
    backend: Option<Arc<IommuDma>>,
    iova: u64,
}

impl Drop for SharedMappingLease {
    fn drop(&mut self) {
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        if let Err(error) = backend.release_mapping(self.iova, RecordKind::Shared) {
            log::error!(
                "shared IOMMU mapping invalidation failed; pages and IOVA retained: {error}"
            );
        }
    }
}

impl Drop for IommuDma {
    fn drop(&mut self) {
        // A record that was never retired keeps its pages. This destructor cannot
        // prove that the device stopped reaching them, so it neither releases nor
        // synchronizes anything and never touches the domain: the retained
        // reservations are only reported, because their pages stay quarantined. The
        // last reference to the domain is dropped with this backend, and the PCI
        // binding record that owns both keeps them alive for the process lifetime.
        let retained = self.records.get_mut().len();
        if retained != 0 {
            log::error!(
                "IOMMU DMA backend released with {retained} retained translation record(s); their \
                 pages stay quarantined"
            );
        }
    }
}

/// The MSI message address is only valid while this lease exists.
#[cfg(feature = "arm-smmu-v3")]
pub(crate) struct MsiMapping {
    backend: Arc<IommuDma>,
    physical_page: u64,
    iova: u64,
}

#[cfg(feature = "arm-smmu-v3")]
impl MsiMapping {
    pub(crate) fn dma_address(&self, physical_address: u64) -> u64 {
        assert_eq!(
            physical_address & !(PAGE_SIZE as u64 - 1),
            self.physical_page,
            "MSI target changed after mapping"
        );
        self.iova + (physical_address & (PAGE_SIZE as u64 - 1))
    }
}

#[cfg(feature = "arm-smmu-v3")]
impl Drop for MsiMapping {
    fn drop(&mut self) {
        if let Err(error) = self.backend.release_mapping(self.iova, RecordKind::Mmio) {
            log::error!("MSI IOMMU unmap failed; IOVA retained: {error}");
        }
    }
}

/// Builds the physical placement request of one published translation.
///
/// The page count comes from the mapped extent and both alignments from its
/// layout; [`Extent::new`] already proved that the count is a nonzero whole page
/// count, so this cannot ask for an unrepresentable run. Placement stays
/// `Placement::Anywhere`: an IOVA mask describes the device address space, so
/// restricting physical placement by it would put the pages where the requester
/// cannot reach them.
fn page_request(extent: Extent) -> PageRequest {
    let count = NonZeroUsize::new(extent.mapped_len / PAGE_SIZE)
        .expect("a mapped extent covers at least one whole page");
    PageRequest::contiguous(count, UsageKind::Dma)
        .with_physical_alignment(extent.align)
        .with_virtual_alignment(extent.align)
}

/// Requests one contiguous cacheable run owned by the page allocator.
///
/// Nothing is zeroed here: initialization belongs to [`IommuDma::map_backing`],
/// which knows the exact extent it is about to publish and clears it while this
/// owner is still the only writer.
fn write_back_pages(extent: Extent) -> Result<Allocated, DmaError> {
    let pages = global_allocator()
        .allocate_pages(page_request(extent))
        .map_err(|error| {
            log::error!(
                "IOMMU DMA backing request for {:#X} bytes failed: {error}",
                extent.mapped_len
            );
            DmaError::NoMemory
        })?;
    let Some(segment) = pages.contiguous_segment() else {
        // A contiguous request is served by one block, so an owner that cannot
        // describe it is dropped and the request reported as unserviceable.
        return Err(DmaError::NoMemory);
    };
    Ok(Allocated::new(Backing::write_back(pages), segment, extent))
}

/// Requests one contiguous non-cacheable run from the platform.
///
/// The platform returns the pages together with their CPU attributes, so this
/// backend never installs an uncached alias of memory whose cacheable mapping it
/// keeps, and it never derives the physical start from the CPU mapping.
fn non_cacheable_pages(extent: Extent) -> Result<Allocated, DmaError> {
    let owner =
        axklib::klib::dma_alloc_non_cacheable(page_request(extent)).map_err(non_cacheable_error)?;
    let segment = owner.segment();
    // The pages exist before the translation does, so every later failure releases
    // this owner explicitly: `map_backing` moves it out of `Allocated` and calls the
    // one release path, and never drops it as a plain value.
    Ok(Allocated::new(
        Backing::non_cacheable(owner),
        segment,
        extent,
    ))
}

/// Validates the physical evidence of one backing run.
///
/// A published translation may only describe real, whole physical pages, and the
/// CPU mapping of the same run must carry the alignment the allocation asked for,
/// because the caller receives it as the buffer of the handle. A run that is
/// shorter than the mapped extent, misaligned or overflowing is refused instead
/// of being rounded into a plausible address.
fn proven_segment(
    segment: PageSegment,
    mapped_len: usize,
    align: usize,
) -> Result<PageSegment, DmaError> {
    let covered = segment
        .page_count
        .get()
        .checked_mul(PAGE_SIZE)
        .ok_or(DmaError::MappingFailed)?;
    let physical = segment.physical_start.as_usize();
    if covered < mapped_len
        || physical.checked_add(covered).is_none()
        || !physical.is_multiple_of(align)
        || !segment.virtual_start.as_usize().is_multiple_of(align)
    {
        log::error!(
            "IOMMU DMA backing {physical:#X} covering {covered:#X} bytes with alignment \
             {align:#X} cannot describe {mapped_len:#X} mapped bytes; refusing to map it"
        );
        return Err(DmaError::MappingFailed);
    }
    Ok(segment)
}

/// Gives a rejected backing back and reports what happened.
///
/// A failed release stays quarantined: the platform keeps the extent and the
/// caller learns that the pages cannot be reused, instead of the pages being
/// retried or recycled through another protocol.
fn release_unpublished(backing: Backing, error: DmaError) -> DmaError {
    // SAFETY: the caller proved no device can reach this run: the run was never
    // published, or every PTE of it was invalidated before this point.
    match unsafe { backing.release() } {
        Ok(()) => error,
        Err(release) => release,
    }
}

/// Converts the CPU address of one backing run into a non-null pointer.
///
/// An owner that reports no usable CPU mapping has not provided a buffer this
/// backend can publish, so the request fails before anything is programmed.
fn cpu_pointer(segment: PageSegment) -> Result<NonNull<u8>, DmaError> {
    NonNull::new(segment.virtual_start.as_usize() as *mut u8).ok_or(DmaError::NoMemory)
}

/// Maps a platform refusal onto the error the caller can act on.
///
/// Missing capabilities and memory exhaustion stay distinct; other refusals mean the non-cacheable
/// mapping could not be established, which is a mapping failure rather than a
/// memory shortage. The platform keeps its own quarantine record for the extent.
fn non_cacheable_error(error: KlibError) -> DmaError {
    match error {
        KlibError::NoMemory => DmaError::NoMemory,
        KlibError::Unsupported => DmaError::Unsupported("non-cacheable platform memory"),
        _ => DmaError::MappingFailed,
    }
}

/// Maps an IOMMU page-table install failure onto the DMA error reported to callers.
///
/// Allocation exhaustion stays [`DmaError::NoMemory`]; other install failures
/// remain [`DmaError::MappingFailed`]. Rollback failures are reported separately
/// as [`DmaError::UnmapFailed`].
fn map_install_error(error: IommuError) -> DmaError {
    match error {
        IommuError::OutOfMemory => DmaError::NoMemory,
        IommuError::UnsupportedHardware => DmaError::Unsupported("IOMMU page-table mapping"),
        _ => DmaError::MappingFailed,
    }
}

/// Orders this CPU's accesses around one cache maintenance operation.
fn barrier() {
    // A fence orders the surrounding memory accesses, but it never replaces the
    // maintenance operation itself.
    fence(Ordering::SeqCst);
}

/// Rounds one request up to the whole pages a translation can cover.
fn page_layout(layout: Layout) -> Result<Layout, DmaError> {
    let rounded = layout
        .size()
        .checked_add(PAGE_SIZE - 1)
        .map(|size| size & !(PAGE_SIZE - 1))
        .ok_or(DmaError::NoMemory)?;
    if rounded == 0 {
        return Err(DmaError::ZeroSizedBuffer);
    }
    Ok(Layout::from_size_align(
        rounded,
        layout.align().max(PAGE_SIZE),
    )?)
}

fn align_up(value: u128, align: u128) -> u128 {
    value.div_ceil(align) * align
}

/// Whether two validated physical runs overlap in the address space.
fn phys_runs_overlap(first: &DmaPhysRun, second: &DmaPhysRun) -> bool {
    let first_start = first.start.as_u64() as u128;
    let first_end = first_start + first.len.get() as u128;
    let second_start = second.start.as_u64() as u128;
    let second_end = second_start + second.len.get() as u128;
    first_start < second_end && second_start < first_end
}

struct ReserveArgs {
    iova_len: usize,
    visible_len: usize,
    constraints: DmaConstraints,
    align: usize,
    avoid_physical: Option<u64>,
    shared_runs: Option<Box<[DmaPhysRun]>>,
}

#[derive(Clone, Copy)]
struct IovaRequest {
    iova_len: u128,
    visible_len: u128,
    mask_end: u128,
    align: u128,
    boundary: Option<usize>,
    avoid_physical: Option<u64>,
}

fn find_in_gap(start: u128, window_end: u128, request: IovaRequest) -> Option<u64> {
    if request
        .boundary
        .is_some_and(|boundary| request.visible_len > boundary as u128)
    {
        return None;
    }
    let mut candidate = align_up(start, request.align);
    loop {
        if candidate + request.iova_len > window_end
            || candidate + request.visible_len > request.mask_end
            || candidate > u64::MAX as u128
        {
            return None;
        }
        if Some(candidate as u64) == request.avoid_physical {
            candidate += request.align;
            continue;
        }
        if let Some(boundary) = request.boundary {
            let boundary = boundary as u128;
            if boundary == 0
                || candidate / boundary != (candidate + request.visible_len - 1) / boundary
            {
                if boundary == 0 {
                    return None;
                }
                candidate = align_up((candidate / boundary + 1) * boundary, request.align);
                continue;
            }
        }
        return Some(candidate as u64);
    }
}

#[cfg(test)]
mod panic_tests {
    extern crate std;

    use alloc::sync::Arc;
    use core::{
        num::NonZeroUsize,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use dma_api::{
        CpuMemoryType, DmaConstraints, DmaDirection, DmaMemoryAccess, DmaPhysAddr, DmaPhysRun,
        SharedPages,
    };
    use rdif_iommu::{DmaDomainId, IommuDomain, IommuError, IovaWindow, MapPermissions};

    use super::*;

    struct PanicDomain {
        id: u64,
        map_calls: AtomicUsize,
        unmap_calls: AtomicUsize,
        panic_on_second_map: bool,
        fail_second_map: bool,
        panic_on_unmap: AtomicBool,
    }

    impl PanicDomain {
        fn new(
            id: u64,
            panic_on_second_map: bool,
            fail_second_map: bool,
            panic_on_unmap: bool,
        ) -> Self {
            Self {
                id,
                map_calls: AtomicUsize::new(0),
                unmap_calls: AtomicUsize::new(0),
                panic_on_second_map,
                fail_second_map,
                panic_on_unmap: AtomicBool::new(panic_on_unmap),
            }
        }
    }

    impl IommuDomain for PanicDomain {
        fn physical_limit(&self) -> Option<u64> {
            Some(u64::MAX)
        }

        fn id(&self) -> DmaDomainId {
            DmaDomainId(self.id)
        }

        fn window(&self) -> IovaWindow {
            IovaWindow {
                start: 0x1000,
                end: 0x4000,
            }
        }

        fn map_pages(
            &self,
            _iova: u64,
            _physical: u64,
            _len: usize,
            _permissions: MapPermissions,
        ) -> Result<(), IommuError> {
            let call = self.map_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 2 && self.panic_on_second_map {
                panic!("injected map_pages panic");
            }
            if call == 2 && self.fail_second_map {
                return Err(IommuError::OutOfMemory);
            }
            Ok(())
        }

        fn supports_permissions(&self, permissions: MapPermissions) -> bool {
            permissions.is_valid()
        }

        fn unmap_and_sync(&self, _iova: u64, _len: usize) -> Result<(), IommuError> {
            self.unmap_calls.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_unmap.load(Ordering::SeqCst) {
                panic!("injected unmap_and_sync panic");
            }
            Ok(())
        }
    }

    fn modeled_pages() -> (SharedPages, alloc::sync::Weak<()>, Arc<DmaMemoryAccess>) {
        let owner = Arc::new(());
        let weak = Arc::downgrade(&owner);
        let access = Arc::new(DmaMemoryAccess::default());
        let runs = alloc::vec![DmaPhysRun {
            start: DmaPhysAddr::new(0x1000_0000),
            len: NonZeroUsize::new(2 * PAGE_SIZE).unwrap(),
        }]
        .into_boxed_slice();
        // SAFETY: host test domain never programs hardware DMA.
        let pages = unsafe {
            SharedPages::new(
                runs,
                NonZeroUsize::new(2 * PAGE_SIZE).unwrap(),
                CpuMemoryType::WriteBack,
                owner,
                Arc::clone(&access),
            )
        }
        .unwrap();
        (pages, weak, access)
    }

    fn device_for_backend(backend: &Arc<IommuDma>) -> DeviceDma {
        let info = DmaDeviceInfo::new(
            backend.domain_id(),
            DmaCoherency::Coherent,
            DmaConstraints::new(u64::MAX),
        );
        DeviceDma::new_shared(info, backend.clone()).unwrap()
    }

    #[test]
    fn unwind_during_map_rollback_and_release_quarantines_shared_backing() {
        // 1) Panic on the second page map must retain owner and quarantine gate + IOVA.
        let domain = Arc::new(PanicDomain::new(9201, true, false, false));
        let backend = Arc::new(IommuDma::new(domain, DmaCoherency::Coherent));
        let dev = device_for_backend(&backend);
        let (pages, weak, access) = modeled_pages();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let _ = dev.bind_shared(pages, DmaDirection::ToDevice);
        }));
        assert!(outcome.is_err());
        assert!(weak.upgrade().is_some(), "map panic dropped shared owner");
        assert!(matches!(
            access.try_cpu_access(),
            Err(DmaAccessError::Quarantined)
        ));
        let (dup, ..) = modeled_pages();
        assert!(matches!(
            dev.bind_shared(dup, DmaDirection::ToDevice),
            Err(DmaAccessError::Busy)
        ));
        assert!(matches!(
            backend.reserve(
                2 * PAGE_SIZE,
                2 * PAGE_SIZE,
                DmaConstraints::new(u64::MAX),
                PAGE_SIZE,
                None
            ),
            Err(DmaError::NoIova)
        ));
        assert_eq!(
            backend.records.lock_irqsave().get(&0x1000).unwrap().kind,
            RecordKind::Quarantined
        );

        // 2) Panic during prefix rollback after second-page Err must quarantine too.
        let domain = Arc::new(PanicDomain::new(9202, false, true, true));
        let backend = Arc::new(IommuDma::new(domain, DmaCoherency::Coherent));
        let dev = device_for_backend(&backend);
        let (pages, weak, access) = modeled_pages();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let _ = dev.bind_shared(pages, DmaDirection::ToDevice);
        }));
        assert!(outcome.is_err());
        assert!(
            weak.upgrade().is_some(),
            "rollback panic dropped shared owner"
        );
        assert!(matches!(
            access.try_cpu_access(),
            Err(DmaAccessError::Quarantined)
        ));

        // 3) Panic during release_mapping invalidation must keep record quarantined.
        let domain = Arc::new(PanicDomain::new(9203, false, false, false));
        let backend = Arc::new(IommuDma::new(domain.clone(), DmaCoherency::Coherent));
        let dev = device_for_backend(&backend);
        let (pages, weak, access) = modeled_pages();
        let binding = dev.bind_shared(pages, DmaDirection::ToDevice).unwrap();
        domain.panic_on_unmap.store(true, Ordering::SeqCst);
        let outcome = catch_unwind(AssertUnwindSafe(|| drop(binding)));
        assert!(outcome.is_err());
        assert!(
            weak.upgrade().is_some(),
            "release panic dropped shared owner"
        );
        assert!(matches!(
            access.try_cpu_access(),
            Err(DmaAccessError::Quarantined)
        ));
    }

    #[test]
    fn record_table_grows_and_rechecks_gap_outside_irqsave_lock() {
        let domain = Arc::new(PanicDomain::new(9210, false, false, false));
        let backend = Arc::new(IommuDma::new(domain, DmaCoherency::Coherent));
        let mut grow_calls = 0usize;
        let first = backend
            .reserve_inner_with(
                ReserveArgs {
                    iova_len: PAGE_SIZE,
                    visible_len: PAGE_SIZE,
                    constraints: DmaConstraints::new(u64::MAX),
                    align: PAGE_SIZE,
                    avoid_physical: None,
                    shared_runs: None,
                },
                |new_cap| {
                    grow_calls += 1;
                    assert!(
                        backend.records.try_lock().is_some(),
                        "record table growth ran while records lock was held"
                    );
                    let mut grown = Vec::new();
                    grown
                        .try_reserve_exact(new_cap)
                        .map_err(|_| DmaError::NoMemory)?;
                    // Simulate a competing reservation taking the initially scanned
                    // gap (0x1000) while the lock was released for expansion.
                    let mut records = backend.records.lock_irqsave();
                    let mut seeded = Vec::new();
                    seeded.try_reserve_exact(2).unwrap();
                    let old = records.swap_backing(seeded);
                    records.insert_within_capacity(
                        0x1000,
                        Record {
                            len: PAGE_SIZE,
                            kind: RecordKind::Pending,
                            backing: None,
                            shared_runs: None,
                        },
                    );
                    drop(records);
                    drop(old);
                    Ok(grown)
                },
            )
            .unwrap();
        assert_eq!(grow_calls, 1);
        assert_eq!(first, 0x2000, "must re-scan gap after relocking");
        let removed = backend.records.lock_irqsave().remove(&first);
        assert!(removed.is_some());
        drop(removed);
        assert_eq!(backend.records.lock_irqsave().len(), 1);
    }
}

#[cfg(feature = "iommu-dma-test")]
mod fault_test;
#[cfg(feature = "iommu-dma-test")]
pub use fault_test::verify_failure_paths;
