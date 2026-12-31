use core::{
    marker::PhantomData,
    ops::{Deref, DerefMut, Range},
    sync::atomic::{Ordering, fence},
};

use ax_memory_addr::MemoryAddr;

use crate::{
    FrameAllocator, LeafReplacementError, LeafReplacementScratch, PageTableEntry, PagingError,
    PagingResult, PhysAddr, PteConfigOf, TableMeta, VirtAddr,
    frame::{DetachedPageTableFrame, Frame, HugeSplitFill},
    map::{MapConfig, MapRecursiveConfig, UnmapConfig, UnmapRecursiveConfig},
    walk::{PageTableWalker, WalkConfig},
};

const TARGETED_FLUSH_LIMIT: usize = 32;
pub(crate) const MAX_DEFERRED_PAGE_TABLE_LEVELS: usize = 8;

/// An occupied mapping snapshot, including a non-present leaf.
#[derive(Debug)]
struct MappedLeaf<C> {
    /// Base virtual address of the complete leaf mapping.
    vaddr: VirtAddr,
    /// Base physical address retained by the mapping.
    paddr: PhysAddr,
    /// Size represented by this leaf's page-table level.
    size: usize,
    /// Opaque architecture-owned configuration.
    config: C,
}

/// A bounded batch of detached intermediate page-table frames.
///
/// The frames remain allocated until the stage-1 owner confirms that every
/// CPU which could walk the old hierarchy has completed a TLB invalidation.
/// Dropping this token without confirmation intentionally leaks the frames;
/// reclaiming them early would turn a recoverable shootdown failure into a
/// use-after-free in a remote hardware page-table walk.
#[must_use = "detached page-table frames must be reclaimed only after TLB confirmation"]
pub struct DeferredPageTableFrames<A: FrameAllocator> {
    allocator: A,
    frames: heapless::Vec<PhysAddr, MAX_DEFERRED_PAGE_TABLE_LEVELS>,
}

impl<A: FrameAllocator> core::fmt::Debug for DeferredPageTableFrames<A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeferredPageTableFrames")
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl<A: FrameAllocator> DeferredPageTableFrames<A> {
    pub(crate) fn new(allocator: A) -> Self {
        Self {
            allocator,
            frames: heapless::Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, frame: PhysAddr) {
        self.frames
            .push(frame)
            .expect("deferred page-table batch capacity must be reserved before detach");
    }

    pub(crate) fn is_full(&self) -> bool {
        self.frames.is_full()
    }

    pub(crate) fn allocator_clone(&self) -> A {
        self.allocator.clone()
    }

    /// Returns whether this removal detached no intermediate table frames.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Returns the number of detached intermediate table frames.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Reclaims the detached frames after all relevant CPUs confirm TLB
    /// invalidation.
    ///
    /// # Safety
    ///
    /// The caller must prove that no CPU can retain a translation or hardware
    /// page-walk reference through the detached page-table hierarchy.
    pub unsafe fn reclaim(mut self) {
        while let Some(frame) = self.frames.pop() {
            self.allocator.dealloc_frame(frame);
        }
    }
}

impl<A: FrameAllocator> Drop for DeferredPageTableFrames<A> {
    fn drop(&mut self) {
        if !self.frames.is_empty() {
            log::error!(
                "leaking {} unconfirmed detached page-table frame(s)",
                self.frames.len()
            );
        }
    }
}

#[derive(Clone, Copy)]
enum RegionPageSelection {
    BasePages,
    /// Contiguous mapping that may install block descriptors up to a limit.
    ///
    /// `None` keeps the architecture's block level as the only bound and
    /// `Some(T::PAGE_SIZE)` restricts the range to base-page leaves.
    Linear {
        max_leaf_size: Option<usize>,
    },
}

/// A move-only, pre-zeroed child-table reservation.
///
/// This raw allocation token never crosses the public API.  Callers receive a
/// [`HugeSplitDeposit`] that also binds the frame to the huge leaf observed
/// during prepare.
struct ReservedTable<T: TableMeta, A: FrameAllocator> {
    frame: Option<Frame<T, A>>,
    retired: bool,
}

/// A detached, fully initialized page-table suffix.
///
/// The root frame owns every child reachable through the suffix.  Publishing
/// the suffix therefore requires one parent-entry store, while dropping an
/// unpublished suffix recursively returns every reserved table frame.
struct ReservedMapPath<T: TableMeta, A: FrameAllocator> {
    root: Option<Frame<T, A>>,
    root_level: usize,
}

/// Allocation-free description of where one absent leaf may be installed.
///
/// This is captured while the caller has a stable page-table view.  It owns no
/// frames and may cross a lock boundary so allocation can happen before the
/// page-table mutation critical section, like Linux's `vmf->prealloc_pte`.
pub struct PageTableMapPlan<T: TableMeta, A: FrameAllocator> {
    root_paddr: PhysAddr,
    parent_paddr: PhysAddr,
    vaddr: VirtAddr,
    page_size: usize,
    attach_level: usize,
    target_level: usize,
    allocator: A,
    _marker: PhantomData<T>,
}

/// Move-only ownership of a detached page-table suffix for one exact leaf.
///
/// Dropping an unconsumed deposit releases only unpublished table frames.  A
/// successful apply transfers those frames into the live page-table tree and
/// disarms the deposit.  The target address, physical address, leaf size and
/// PTE configuration are bound during prepare and cannot be redirected by the
/// apply caller.
pub struct PageTableMapDeposit<T: TableMeta, A: FrameAllocator> {
    plan: PageTableMapPlan<T, A>,
    paddr: PhysAddr,
    config: PteConfigOf<T>,
    path: Option<ReservedMapPath<T, A>>,
}

/// Failed structural apply that returns the still-unpublished map deposit.
///
/// Returning ownership is essential for non-sleeping page-table critical
/// sections: a stale deposit is released only after the caller drops its lock.
pub struct PageTableMapApplyError<T: TableMeta, A: FrameAllocator> {
    error: PagingError,
    deposit: PageTableMapDeposit<T, A>,
}

/// Move-only ownership of page-table directories prepared for one vacant leaf.
///
/// Unlike [`PageTableMapDeposit`], the final leaf remains empty.  This mirrors
/// Linux's `pmd_install()` preparation for `move_ptes()`: destination page-table
/// structure can be allocated and published before the PTE lock is acquired,
/// while the later leaf move is allocation-free.
pub struct PageTablePathDeposit<T: TableMeta, A: FrameAllocator> {
    plan: PageTableMapPlan<T, A>,
    path: ReservedMapPath<T, A>,
}

/// Failed path publication that returns every still-detached table frame.
pub struct PageTablePathApplyError<T: TableMeta, A: FrameAllocator> {
    error: PagingError,
    deposit: PageTablePathDeposit<T, A>,
}

/// Immutable identity of one occupied leaf.
///
/// It is deliberately allocation-free and owns neither the mapped data frame
/// nor any page-table frame.  An apply API must revalidate this identity before
/// clearing the descriptor.
#[derive(Clone, Copy)]
pub struct PageTableLeafPlan<T: TableMeta> {
    root_paddr: PhysAddr,
    parent_paddr: PhysAddr,
    vaddr: VirtAddr,
    paddr: PhysAddr,
    config: PteConfigOf<T>,
    page_size: usize,
    level: usize,
    _marker: PhantomData<T>,
}

enum PageTableMoveDestination<T: TableMeta, A: FrameAllocator> {
    Vacant(PageTableMapPlan<T, A>),
    Occupied(PageTableLeafPlan<T>),
}

/// Allocation-free preimage for one page-table leaf relocation.
///
/// A vacant destination must already have all intermediate directories.  Use
/// [`PageTableMapPlan::prepare_path`] before constructing the final move plan
/// when the destination hierarchy is absent.
pub struct PageTableMovePlan<T: TableMeta, A: FrameAllocator> {
    source: PageTableLeafPlan<T>,
    destination_vaddr: VirtAddr,
    destination: PageTableMoveDestination<T, A>,
}

/// A child-table deposit bound to one observed huge leaf.
///
/// This is the page-table-generic equivalent of Linux's deposited PTE page:
/// allocation happens before the mutation critical section, dropping an
/// unpublished deposit releases the frame, and apply consumes it only if the
/// root and huge-leaf identity still match.  The target address is deliberately
/// not accepted by apply, so a deposit cannot be redirected to another leaf.
pub struct HugeSplitDeposit<T: TableMeta, A: FrameAllocator> {
    table: ReservedTable<T, A>,
    root_paddr: PhysAddr,
    block_vaddr: VirtAddr,
    block_paddr: PhysAddr,
    block_config: PteConfigOf<T>,
    block_size: usize,
}

/// Failed structural apply that returns the still-unpublished deposit to its
/// caller.  Transactional users must not lose the only child-table owner merely
/// because the observed huge leaf became stale before apply.
pub struct HugeSplitApplyError<T: TableMeta, A: FrameAllocator> {
    error: PagingError,
    deposit: HugeSplitDeposit<T, A>,
}

impl<T: TableMeta, A: FrameAllocator> HugeSplitApplyError<T, A> {
    /// Returns the validation or apply error that left the deposit unpublished.
    pub const fn error(&self) -> &PagingError {
        &self.error
    }

    /// Returns the error together with the still-owned huge-split deposit.
    pub fn into_parts(self) -> (PagingError, HugeSplitDeposit<T, A>) {
        (self.error, self.deposit)
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for HugeSplitApplyError<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HugeSplitApplyError")
            .field("error", &self.error)
            .field("deposit", &self.deposit)
            .finish()
    }
}

impl<T: TableMeta, A: FrameAllocator> HugeSplitDeposit<T, A> {
    /// Whether this child table was withdrawn from a live page-table tree.
    pub const fn requires_tlb_confirmation(&self) -> bool {
        self.table.retired
    }

    /// Permits reuse or release of a withdrawn table after remote completion.
    ///
    /// # Safety
    ///
    /// Every CPU that could walk the old child descriptor must have completed
    /// a TLB invalidation covering `block_vaddr..block_vaddr + block_size`, or
    /// have switched away from the root with an equivalent quiescence proof.
    pub unsafe fn confirm_tlb_retirement(&mut self) {
        self.table.retired = false;
    }

    /// Returns the virtual base address of the observed huge block.
    pub const fn block_vaddr(&self) -> VirtAddr {
        self.block_vaddr
    }

    /// Returns the physical base address of the observed huge block.
    pub const fn block_paddr(&self) -> PhysAddr {
        self.block_paddr
    }

    /// Returns the size of the observed huge block in bytes.
    pub const fn block_size(&self) -> usize {
        self.block_size
    }

    /// Returns the PTE configuration of the observed huge block.
    pub const fn block_config(&self) -> PteConfigOf<T> {
        self.block_config
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for HugeSplitDeposit<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HugeSplitDeposit")
            .field("root_paddr", &self.root_paddr)
            .field("block_vaddr", &self.block_vaddr)
            .field("block_paddr", &self.block_paddr)
            .field("block_size", &self.block_size)
            .finish_non_exhaustive()
    }
}

/// Receipt proving that one deposited child table is now reachable from the
/// page-table tree.
///
/// The receipt does not own mapped data frames.  Its metadata is retained by a
/// higher-level mutation receipt when rollback, reverse mappings, or delayed
/// page-table-frame reclamation must be coordinated with a TLB obligation.
pub struct InstalledHugeSplit<T: TableMeta> {
    root_paddr: PhysAddr,
    block_vaddr: VirtAddr,
    block_paddr: PhysAddr,
    block_config: PteConfigOf<T>,
    block_size: usize,
    child_table_paddr: PhysAddr,
}

impl<T: TableMeta> InstalledHugeSplit<T> {
    /// Returns the physical address of the page-table root used for the split.
    pub const fn root_paddr(&self) -> PhysAddr {
        self.root_paddr
    }

    /// Returns the virtual base address of the original huge block.
    pub const fn block_vaddr(&self) -> VirtAddr {
        self.block_vaddr
    }

    /// Returns the physical base address of the original huge block.
    pub const fn block_paddr(&self) -> PhysAddr {
        self.block_paddr
    }

    /// Returns the PTE configuration of the original huge block.
    pub const fn block_config(&self) -> PteConfigOf<T> {
        self.block_config
    }

    /// Returns the size of the original huge block in bytes.
    pub const fn block_size(&self) -> usize {
        self.block_size
    }

    /// Returns the physical address of the installed child table.
    pub const fn child_table_paddr(&self) -> PhysAddr {
        self.child_table_paddr
    }
}

impl<T: TableMeta> core::fmt::Debug for InstalledHugeSplit<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InstalledHugeSplit")
            .field("root_paddr", &self.root_paddr)
            .field("block_vaddr", &self.block_vaddr)
            .field("block_paddr", &self.block_paddr)
            .field("block_size", &self.block_size)
            .field("child_table_paddr", &self.child_table_paddr)
            .finish_non_exhaustive()
    }
}

impl<T: TableMeta, A: FrameAllocator> ReservedTable<T, A> {
    fn frame(&self) -> Frame<T, A> {
        match self.frame.as_ref() {
            Some(frame) => frame.clone(),
            None => unreachable!("a reserved table is consumed at most once"),
        }
    }

    fn disarm(&mut self) {
        self.frame = None;
        self.retired = false;
    }
}

impl<T: TableMeta, A: FrameAllocator> Drop for ReservedTable<T, A> {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            if self.retired {
                log::error!("leaking unconfirmed restored huge-split table");
            } else {
                frame.allocator.dealloc_frame(frame.paddr);
            }
        }
    }
}

impl<T: TableMeta, A: FrameAllocator> ReservedMapPath<T, A> {
    fn root(&self) -> Frame<T, A> {
        self.root
            .as_ref()
            .cloned()
            .expect("a reserved map path is consumed at most once")
    }

    fn disarm(&mut self) {
        self.root = None;
    }
}

impl<T: TableMeta, A: FrameAllocator> Drop for ReservedMapPath<T, A> {
    fn drop(&mut self) {
        if let Some(mut root) = self.root.take() {
            root.deallocate_recursive(self.root_level);
        }
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTableMapPlan<T, A> {
    /// Returns the virtual address bound to this map plan.
    pub const fn vaddr(&self) -> VirtAddr {
        self.vaddr
    }

    /// Returns the leaf mapping size in bytes bound to this map plan.
    pub const fn page_size(&self) -> usize {
        self.page_size
    }

    /// Prepares only the missing intermediate directories for this leaf.
    ///
    /// `Ok(None)` means the complete directory path already exists.  A
    /// returned deposit owns an unreachable, zeroed suffix; publishing it is
    /// one bounded parent-entry store and never installs the leaf itself.
    pub fn prepare_path(self) -> PagingResult<Option<PageTablePathDeposit<T, A>>> {
        if self.attach_level == self.target_level {
            return Ok(None);
        }

        let root_level = self.attach_level - 1;
        let root = Frame::<T, A>::new(self.allocator.clone())?;
        let path = ReservedMapPath {
            root: Some(root),
            root_level,
        };
        let mut current = path.root();
        let mut current_level = root_level;
        while current_level > self.target_level {
            let child = Frame::<T, A>::new(self.allocator.clone())?;
            let index = Frame::<T, A>::virt_to_index(self.vaddr, current_level);
            current.as_slice_mut()[index] = T::P::new_table(child.paddr);
            current = child;
            current_level -= 1;
        }
        Ok(Some(PageTablePathDeposit { plan: self, path }))
    }

    /// Allocates and initializes every missing table below the captured parent.
    ///
    /// No live page-table entry is changed.  Failure drops the unpublished
    /// partial suffix, so callers either receive a complete move-only deposit
    /// or retain the exact pre-prepare page table.
    pub fn prepare(
        self,
        paddr: PhysAddr,
        config: PteConfigOf<T>,
    ) -> PagingResult<PageTableMapDeposit<T, A>> {
        if !paddr.as_usize().is_multiple_of(self.page_size) {
            return Err(PagingError::alignment_error(
                "Physical address not aligned to map-deposit leaf size",
            ));
        }

        let path = if self.attach_level == self.target_level {
            None
        } else {
            let root_level = self.attach_level - 1;
            let root = Frame::<T, A>::new(self.allocator.clone())?;
            let path = ReservedMapPath {
                root: Some(root),
                root_level,
            };
            let mut current = path.root();
            let mut current_level = root_level;
            while current_level > self.target_level {
                let child = Frame::<T, A>::new(self.allocator.clone())?;
                let index = Frame::<T, A>::virt_to_index(self.vaddr, current_level);
                current.as_slice_mut()[index] = T::P::new_table(child.paddr);
                current = child;
                current_level -= 1;
            }
            let index = Frame::<T, A>::virt_to_index(self.vaddr, self.target_level);
            current.as_slice_mut()[index] = T::P::new_page(paddr, config, self.target_level > 1);
            Some(path)
        };

        Ok(PageTableMapDeposit {
            plan: self,
            paddr,
            config,
            path,
        })
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTableMapDeposit<T, A> {
    /// Returns the virtual address where this deposit will install its leaf.
    pub const fn vaddr(&self) -> VirtAddr {
        self.plan.vaddr
    }

    /// Returns the physical address that the deposited leaf will map.
    pub const fn paddr(&self) -> PhysAddr {
        self.paddr
    }

    /// Returns the mapping size in bytes of the deposited leaf.
    pub const fn page_size(&self) -> usize {
        self.plan.page_size
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTableMapApplyError<T, A> {
    /// Returns the validation error that left the deposit unpublished.
    pub const fn error(&self) -> &PagingError {
        &self.error
    }

    /// Returns the error together with the still-owned map deposit.
    pub fn into_parts(self) -> (PagingError, PageTableMapDeposit<T, A>) {
        (self.error, self.deposit)
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTablePathApplyError<T, A> {
    /// Returns the validation error that left the path unpublished.
    pub const fn error(&self) -> &PagingError {
        &self.error
    }

    /// Returns the error together with the still-owned path deposit.
    pub fn into_parts(self) -> (PagingError, PageTablePathDeposit<T, A>) {
        (self.error, self.deposit)
    }
}

impl<T: TableMeta> PageTableLeafPlan<T> {
    /// Returns the virtual address of the planned occupied leaf.
    pub const fn vaddr(&self) -> VirtAddr {
        self.vaddr
    }

    /// Returns the physical address retained by the planned leaf.
    pub const fn paddr(&self) -> PhysAddr {
        self.paddr
    }

    /// Returns the PTE configuration of the planned leaf.
    pub const fn config(&self) -> PteConfigOf<T> {
        self.config
    }

    /// Returns the mapping size of the planned leaf in bytes.
    pub const fn page_size(&self) -> usize {
        self.page_size
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTableMovePlan<T, A> {
    /// Returns the source virtual address of the leaf being moved.
    pub const fn source_vaddr(&self) -> VirtAddr {
        self.source.vaddr
    }

    /// Returns the destination virtual address for the leaf move.
    pub const fn destination_vaddr(&self) -> VirtAddr {
        self.destination_vaddr
    }

    /// Returns the physical address retained by the source leaf.
    pub const fn paddr(&self) -> PhysAddr {
        self.source.paddr
    }

    /// Returns the PTE configuration moved with the leaf.
    pub const fn config(&self) -> PteConfigOf<T> {
        self.source.config
    }

    /// Returns the source leaf mapping size in bytes.
    pub const fn page_size(&self) -> usize {
        self.source.page_size
    }

    /// Returns whether the destination already contains an occupied leaf that
    /// will be replaced by this move.
    pub const fn destination_is_occupied(&self) -> bool {
        matches!(&self.destination, PageTableMoveDestination::Occupied(_))
    }

    /// Returns the destination mapping size in bytes.
    ///
    /// A vacant destination receives the source leaf and reports the source
    /// page size; an occupied destination reports its existing leaf size.
    pub const fn destination_page_size(&self) -> usize {
        match &self.destination {
            PageTableMoveDestination::Vacant(_) => self.source.page_size,
            PageTableMoveDestination::Occupied(target) => target.page_size,
        }
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTableMapPlan<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTableMapPlan")
            .field("root_paddr", &self.root_paddr)
            .field("parent_paddr", &self.parent_paddr)
            .field("vaddr", &self.vaddr)
            .field("page_size", &self.page_size)
            .field("attach_level", &self.attach_level)
            .field("target_level", &self.target_level)
            .finish_non_exhaustive()
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTableMapDeposit<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTableMapDeposit")
            .field("plan", &self.plan)
            .field("paddr", &self.paddr)
            .field("has_reserved_path", &self.path.is_some())
            .finish_non_exhaustive()
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTableMapApplyError<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTableMapApplyError")
            .field("error", &self.error)
            .field("deposit", &self.deposit)
            .finish()
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTablePathDeposit<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTablePathDeposit")
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTablePathApplyError<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTablePathApplyError")
            .field("error", &self.error)
            .field("deposit", &self.deposit)
            .finish()
    }
}

impl<T: TableMeta> core::fmt::Debug for PageTableLeafPlan<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTableLeafPlan")
            .field("root_paddr", &self.root_paddr)
            .field("parent_paddr", &self.parent_paddr)
            .field("vaddr", &self.vaddr)
            .field("paddr", &self.paddr)
            .field("page_size", &self.page_size)
            .finish_non_exhaustive()
    }
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTableMovePlan<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTableMovePlan")
            .field("source", &self.source)
            .field("destination_vaddr", &self.destination_vaddr)
            .field("destination_occupied", &self.destination_is_occupied())
            .finish()
    }
}

/// Owning page table that allocates and ultimately reclaims its table frames.
///
/// Mapping operations are available through [`Deref`] to [`PageTableRef`].
/// Mapped data frames are owned by the caller and are never freed by this
/// type's destructor.
pub struct PageTable<T: TableMeta, A: FrameAllocator> {
    inner: PageTableRef<T, A>,
    /// Set once ownership of all page-table frames has been transferred to
    /// detached tokens.  `Drop` must not release them a second time.
    detached: bool,
    #[cfg(feature = "copy-from")]
    borrowed_root_entries: Option<Range<usize>>,
}

impl<T: TableMeta, A: FrameAllocator> PageTable<T, A> {
    /// Number of significant low virtual-address bits represented by a PTE,
    /// including the page offset and all page-table index fields.
    pub const VALID_BITS: usize = Frame::<T, A>::STATIC_VALID_BITS;

    /// 创建一个新的页表
    pub fn new(allocator: A) -> PagingResult<Self> {
        let inner = unsafe { PageTableRef::new(allocator) }?;
        Ok(Self {
            inner,
            detached: false,
            #[cfg(feature = "copy-from")]
            borrowed_root_entries: None,
        })
    }

    /// Returns the physical address of the root page-table frame.
    pub const fn root_paddr(&self) -> PhysAddr {
        self.inner.root.paddr
    }

    /// Counts child frames needed to map this range into an empty page table.
    ///
    /// The count excludes the root and requires neither an allocator nor a
    /// live table. For successive nonconflicting requests, the sum of their
    /// counts is an upper bound because mappings can reuse child frames.
    ///
    /// Address and size validation matches [`PageTableRef::map`]. The count
    /// assumes that the request can be mapped successfully.
    pub fn mapping_table_frames(config: &MapConfig<PteConfigOf<T>>) -> PagingResult<usize> {
        PageTableRef::<T, A>::mapping_config(config)?.table_frames::<T, A>()
    }

    /// Preallocates and retains the root directories covering `range`.
    ///
    /// This is the page-table analogue of Linux preallocating the vmalloc
    /// directory levels before process roots copy the kernel half. A process
    /// root may subsequently borrow these entries once; all later mappings
    /// are published below the stable shared directories.
    ///
    /// Callers must finish this operation before sharing the affected root
    /// entries or otherwise publishing this page table. Allocation failure may
    /// leave a prefix installed, but that private prefix remains owned by this
    /// page table and is reclaimed by its normal destructor.
    pub fn preallocate_shared_root_entries(
        &mut self,
        start_vaddr: VirtAddr,
        size: usize,
    ) -> PagingResult
    where
        PteConfigOf<T>: PartialEq,
    {
        let Some(entries) = Self::root_entry_range(start_vaddr, size)? else {
            return Ok(());
        };
        let span = RootEntrySpan {
            start: entries.start,
            end: entries.end,
        };
        if self
            .inner
            .retained_root_entries
            .is_some_and(|retained| retained != span)
        {
            return Err(PagingError::hierarchy_error(
                "Page table already retains a different root-entry range",
            ));
        }
        self.inner.retained_root_entries = Some(span);

        let root_entry_size = Frame::<T, A>::level_size(Frame::<T, A>::table_levels());
        let first_entry_vaddr = start_vaddr.align_down(root_entry_size);
        for (entry_offset, index) in entries.enumerate() {
            let current = self.inner.root.as_slice()[index];
            if current.unused() {
                let child = Frame::<T, A>::new(self.inner.root.allocator.clone())?;
                self.inner.root.as_slice_mut()[index] = T::P::new_table(child.paddr);
                continue;
            }
            if !current.present() {
                return Err(PagingError::hierarchy_error(
                    "Shared root entry is not a child page table",
                ));
            }
            if current.huge(true) {
                let offset = entry_offset.checked_mul(root_entry_size).ok_or_else(|| {
                    PagingError::address_overflow("shared root entry virtual address")
                })?;
                let entry_vaddr = first_entry_vaddr
                    .as_usize()
                    .checked_add(offset)
                    .map(VirtAddr::from_usize)
                    .ok_or_else(|| {
                        PagingError::address_overflow("shared root entry virtual address")
                    })?;
                self.split_huge_page(entry_vaddr)?;
            }
        }
        Ok(())
    }

    /// Detaches every page-table frame owned by this table and transfers the
    /// release capability to `release`.  Mapped data frames are never touched.
    ///
    /// # Safety
    ///
    /// The caller must have stopped all page-table users and completed the
    /// required local/remote TLB invalidations before reclaiming the returned
    /// tokens.  The table is unusable after this call; its `Drop` implementation
    /// intentionally skips frame release to prevent a double free.
    pub unsafe fn detach(&mut self, mut release: impl FnMut(DetachedPageTableFrame<A>)) {
        if self.detached {
            return;
        }
        #[cfg(feature = "copy-from")]
        self.detach_borrowed_root_entries();
        // Publish the inert state before invoking caller code. If a callback
        // unwinds after consuming a prefix of tokens, Drop must leak the
        // undispatched suffix rather than recursively double-free that prefix.
        self.detached = true;
        self.inner
            .root
            .detach_recursive(Frame::<T, A>::table_levels(), &mut release);
    }

    /// Releases the owning table exactly once.  `PageTableRef` remains a
    /// copyable view for the legacy walker API, so the detached guard belongs
    /// to this owning wrapper rather than to the view itself.
    unsafe fn deallocate_inner(&mut self) {
        if self.detached {
            return;
        }
        // SAFETY: callers of this helper are the owning `Drop` path; the
        // caller has exclusive access to the page-table tree.
        self.inner
            .root
            .deallocate_recursive(Frame::<T, A>::table_levels());
        self.detached = true;
    }

    /// Releases all page-table frames and permanently invalidates this
    /// owning table.  Calling it more than once is harmless; the detached bit
    /// makes the operation idempotent for teardown/recovery code.
    ///
    /// # Safety
    ///
    /// No CPU or walker may still use the table when this method is called.
    pub unsafe fn deallocate(&mut self) {
        // SAFETY: the precondition is carried by this public unsafe API.
        unsafe {
            self.deallocate_inner();
        }
    }

    /// Consumes the owning table after releasing its page-table frames.
    /// Mapped data frames are intentionally left to the mapping owner.
    ///
    /// # Safety
    ///
    /// The caller must establish the same quiescence requirements as
    /// [`Self::deallocate`].
    pub unsafe fn destroy(mut self) {
        // SAFETY: forwarded from the method's quiescence contract.
        unsafe {
            self.deallocate_inner();
        }
    }

    /// Abandons the allocator capability for this table without attempting a
    /// fallible teardown.
    ///
    /// This is intentionally an explicit leak used only when an owning
    /// address-space destructor discovers that mappings or a TLB quarantine
    /// are still live.  `Drop` must not reclaim page-table frames in that
    /// state: doing so could let a stale CPU walk a frame that has already
    /// been reused.  The caller must retain an out-of-band repair record if
    /// those frames are to be reclaimed after the missing quiescence is fixed.
    pub fn leak(&mut self) {
        #[cfg(feature = "copy-from")]
        self.detach_borrowed_root_entries();
        self.detached = true;
    }

    /// Convenience wrapper for a VA→PA mapping.  The endpoint arithmetic is
    /// checked before any PTE is written.  Contiguous ranges may use block
    /// descriptors; sparse/device ranges are represented by base-page leaves.
    pub fn map_linear_pages(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        config: PteConfigOf<T>,
        allow_huge: bool,
    ) -> PagingResult {
        let max_leaf_size = if allow_huge { None } else { Some(T::PAGE_SIZE) };
        self.map_linear_contiguous(start_vaddr, start_paddr, size, config, max_leaf_size)
    }

    /// Maps a contiguous VA→PA range with block descriptors bounded by size.
    ///
    /// This is [`Self::map_linear_pages`] with an explicit leaf bound: every
    /// installed block descriptor is at most `max_leaf_size` bytes, so a single
    /// translation can later be replaced or removed without first splitting a
    /// larger architected block. The bound must be a power of two and at least
    /// `T::PAGE_SIZE`; alignments the bound cannot honour still fall back to
    /// base pages, exactly as the unbounded path does.
    ///
    /// # Errors
    ///
    /// Returns [`PagingError::InvalidSize`] when the bound is not a power of two
    /// or is below one base page, and otherwise the same errors as
    /// [`Self::map_linear_pages`].
    pub fn map_linear_pages_with_leaf_limit(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        config: PteConfigOf<T>,
        max_leaf_size: usize,
    ) -> PagingResult {
        validate_leaf_limit::<T>(max_leaf_size)?;
        self.map_linear_contiguous(start_vaddr, start_paddr, size, config, Some(max_leaf_size))
    }

    fn map_linear_contiguous(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        config: PteConfigOf<T>,
        max_leaf_size: Option<usize>,
    ) -> PagingResult {
        if size == 0 || !size.is_multiple_of(T::PAGE_SIZE) {
            return Err(PagingError::invalid_size(
                "Linear mapping size must be base-page aligned",
            ));
        }
        start_vaddr.as_usize().checked_add(size).ok_or_else(|| {
            PagingError::address_overflow("Virtual address overflow in map_linear_pages")
        })?;
        start_paddr.as_usize().checked_add(size).ok_or_else(|| {
            PagingError::address_overflow("Physical address overflow in map_linear_pages")
        })?;
        self.map_region_with_selection(
            start_vaddr,
            |vaddr| {
                let offset = vaddr
                    .as_usize()
                    .checked_sub(start_vaddr.as_usize())
                    .ok_or_else(|| {
                        PagingError::address_overflow(
                            "Virtual address precedes linear mapping start",
                        )
                    })?;
                let paddr = start_paddr.as_usize().checked_add(offset).ok_or_else(|| {
                    PagingError::address_overflow("Physical address overflow in linear mapping")
                })?;
                Ok(PhysAddr::from_usize(paddr))
            },
            size,
            config,
            RegionPageSelection::Linear { max_leaf_size },
        )
    }

    /// Deep-copies source root entries that are absent from this page table.
    ///
    /// Leaf mappings keep referring to the same physical memory, while every
    /// copied intermediate page-table frame is independently owned by this
    /// page table. Existing destination root entries are left unchanged.
    ///
    /// If allocation fails, entries copied before the failure remain installed
    /// and are reclaimed normally when this page table is dropped. Visible
    /// changes are flushed before returning either success or failure.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid range, a borrowed destination, a
    /// malformed subtree or failure to allocate an intermediate frame.
    pub fn clone_missing_root_entries_from(
        &mut self,
        other: &PageTableRef<T, A>,
        start_vaddr: VirtAddr,
        size: usize,
    ) -> PagingResult {
        self.copy_root_range(start_vaddr, size, |root, index, changed| {
            // Each clone becomes visible only when its whole subtree is attached.
            *changed |= root.clone_entry_from(&other.root, index, Frame::<T, A>::table_levels())?;
            Ok(())
        })
    }

    /// Fills missing leaves on base pages intersecting the requested byte range.
    ///
    /// Existing destination leaves (including non-present mappings) and the
    /// source table are unchanged. Partial blocks are subdivided in the
    /// destination only, retaining their physical offsets and configuration.
    /// The destination owns the new table frames, never the mapped data.
    ///
    /// # Errors
    ///
    /// An invalid range, borrowed destination, malformed hierarchy or allocation
    /// failure can stop the copy. Already installed entries remain in place and
    /// cause a flush before return, including on error. Unlinked frames are freed.
    pub fn copy_missing_leaves_from(
        &mut self,
        other: &PageTableRef<T, A>,
        start_vaddr: VirtAddr,
        size: usize,
    ) -> PagingResult {
        let level = Frame::<T, A>::table_levels();
        let stride = Frame::<T, A>::level_size(level);
        let mut offset = start_vaddr.as_usize() % stride;
        let mut remaining = size;
        self.copy_root_range(start_vaddr, size, |root, index, changed| {
            let len = remaining.min(stride - offset);
            let range = offset..offset + len;
            remaining -= len;
            offset = 0;
            root.copy_missing_leaves_from(
                &other.root,
                other.root.as_slice()[index],
                index,
                level,
                range,
                changed,
            )
        })
    }

    fn copy_root_range(
        &mut self,
        start: VirtAddr,
        size: usize,
        mut copy: impl FnMut(&mut Frame<T, A>, usize, &mut bool) -> PagingResult,
    ) -> PagingResult {
        let Some(mut entries) = Self::root_entry_range(start, size)? else {
            return Ok(());
        };
        // A copy must account for every requested byte. Masked endpoints
        // alone can alias after crossing an entire root window. Other users
        // (e.g. preallocation for a flat kernel) intentionally span all slots.
        let width = PageTableRef::<T, A>::valid_bits();
        let first = start.as_usize();
        let last = first
            .checked_add(size - 1)
            .ok_or_else(|| PagingError::address_overflow("copy_root_range"))?;
        if width < usize::BITS as usize && (first >> width) != (last >> width) {
            return Err(PagingError::invalid_range(
                "copy crosses a root address window",
            ));
        }
        #[cfg(feature = "copy-from")]
        if self
            .borrowed_root_entries
            .as_ref()
            .is_some_and(|borrowed| entries.start < borrowed.end && borrowed.start < entries.end)
        {
            return Err(PagingError::invalid_range(
                "Cannot copy into borrowed root entries",
            ));
        }

        let mut changed = false;
        let result = entries.try_for_each(|index| copy(&mut self.inner.root, index, &mut changed));
        if changed {
            T::flush(None);
        }
        result
    }

    /// Shares root page-table entries from another page table.
    ///
    /// Mappings below the shared root entries remain owned by the source and
    /// changes made there are visible through both page tables.
    ///
    /// # Safety
    ///
    /// The source page table must outlive this page table. The caller must
    /// also prevent this page table from modifying or unmapping the shared
    /// virtual-address range.
    #[cfg(feature = "copy-from")]
    pub unsafe fn share_root_entries_from(
        &mut self,
        other: &Self,
        start_vaddr: VirtAddr,
        size: usize,
    ) -> PagingResult {
        if size == 0 {
            return Ok(());
        }
        if self.borrowed_root_entries.is_some() {
            return Err(PagingError::hierarchy_error(
                "Page table already contains shared root entries",
            ));
        }

        let Some(entries) = Self::root_entry_range(start_vaddr, size)? else {
            return Ok(());
        };
        let root_level = Frame::<T, A>::table_levels();

        for index in entries.clone() {
            self.inner.root.dealloc_entry_recursive(index, root_level);
            self.inner.root.as_slice_mut()[index] = other.inner.root.as_slice()[index];
        }
        self.borrowed_root_entries = Some(entries);
        T::flush(None);
        Ok(())
    }

    /// Whether every root slot covering this range points to the same
    /// child table in both roots. Equal leaf mappings are insufficient:
    /// replacing a copied root leaf would leave the other root unchanged.
    pub fn shares_root_tables(
        &self,
        other: &PageTableRef<T, A>,
        start: VirtAddr,
        size: usize,
    ) -> PagingResult<bool> {
        let Some(mut entries) = Self::root_entry_range(start, size)? else {
            return Ok(false);
        };
        let local = self.inner.root.as_slice();
        let remote = other.root.as_slice();
        Ok(entries.all(|index| {
            let a = local[index];
            let b = remote[index];
            a.present()
                && b.present()
                && !a.huge(true)
                && !b.huge(true)
                && a.paddr(true) == b.paddr(true)
        }))
    }

    fn root_entry_range(start_vaddr: VirtAddr, size: usize) -> PagingResult<Option<Range<usize>>> {
        if size == 0 {
            return Ok(None);
        }
        PageTableRef::<T, A>::validate_address_width(start_vaddr, size, "root_entry_range")?;
        let end_vaddr = start_vaddr
            .as_usize()
            .checked_add(size)
            .ok_or_else(|| PagingError::address_overflow("root_entry_range"))?;
        let root_level = Frame::<T, A>::table_levels();
        let start_index = Frame::<T, A>::virt_to_index(start_vaddr, root_level);
        let end_index =
            Frame::<T, A>::virt_to_index(VirtAddr::from_usize(end_vaddr - 1), root_level) + 1;
        if start_index >= end_index {
            return Err(PagingError::invalid_range(
                "Range must be contiguous in the root page table",
            ));
        }
        Ok(Some(start_index..end_index))
    }

    #[cfg(feature = "copy-from")]
    fn detach_borrowed_root_entries(&mut self) {
        let Some(entries) = self.borrowed_root_entries.take() else {
            return;
        };
        for index in entries {
            self.inner.root.as_slice_mut()[index].clear();
        }
    }
}

impl<T: TableMeta, A: FrameAllocator> Drop for PageTable<T, A> {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        #[cfg(feature = "copy-from")]
        self.detach_borrowed_root_entries();
        unsafe {
            // 释放所有页表帧，但不释放映射的物理页
            self.deallocate_inner();
        }
    }
}

impl<T: TableMeta, A: FrameAllocator> Deref for PageTable<T, A> {
    type Target = PageTableRef<T, A>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T: TableMeta, A: FrameAllocator> DerefMut for PageTable<T, A> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Non-owning view of an existing page-table hierarchy.
///
/// The view supports translation, mapping, unmapping, and page-table mutation,
/// but it never reclaims the root or intermediate table frames. Use
/// [`PageTable`] when the caller also owns frame reclamation.
pub struct PageTableRef<T: TableMeta, A: FrameAllocator> {
    pub(crate) root: Frame<T, A>,
    /// Root directories that must remain installed after their last leaf is
    /// removed. Kernel page tables use this for ranges shared into process
    /// roots: later mappings remain visible through the already-shared child
    /// directory instead of requiring root-entry propagation.
    retained_root_entries: Option<RootEntrySpan>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RootEntrySpan {
    start: usize,
    end: usize,
}

impl<T: TableMeta, A: FrameAllocator> core::fmt::Debug for PageTableRef<T, A>
where
    T::P: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageTable")
            .field(
                "root_paddr",
                &format_args!("{:#x}", self.root.paddr.as_usize()),
            )
            .field("table_levels", &T::level_bits().len())
            .field("max_block_level", &T::max_block_level())
            .field("page_size", &format_args!("{:#x}", T::PAGE_SIZE))
            .finish()
    }
}

/// Enforces the empty-scratch invariant by scope instead of by return path.
///
/// While a transaction runs, the caller's buffer holds raw writer handles to live
/// descriptors. Clearing them on every explicit return is not enough: the
/// caller's capture or maintenance closure, or a metadata hook, may unwind
/// between two captures, and the buffer is owned by the caller and outlives the
/// call. This guard clears the buffer when the transaction scope is entered and
/// again whenever that scope ends, including an unwind, so a buffer that escapes
/// a transaction never carries a handle — the reason a caller may move one
/// between lock phases.
///
/// The drop only clears a `Vec` of `Copy` slots: it allocates nothing,
/// dereferences no captured handle and cannot panic, so it is also correct while
/// unwinding. It suppresses no panic; the transaction's own results and the
/// caller's unwinding behavior stay unchanged.
struct LeafScratchGuard<'a, T: TableMeta>(&'a mut LeafReplacementScratch<T>);

impl<'a, T: TableMeta> LeafScratchGuard<'a, T> {
    /// Takes the caller's buffer and empties it before the transaction starts.
    fn new(scratch: &'a mut LeafReplacementScratch<T>) -> Self {
        scratch.reset();
        Self(scratch)
    }
}

impl<T: TableMeta> core::ops::Deref for LeafScratchGuard<'_, T> {
    type Target = LeafReplacementScratch<T>;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl<T: TableMeta> core::ops::DerefMut for LeafScratchGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
    }
}

impl<T: TableMeta> Drop for LeafScratchGuard<'_, T> {
    fn drop(&mut self) {
        self.0.reset();
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTableRef<T, A> {
    /// 创建一个新的页表
    ///
    /// # Safety
    ///
    /// 调用者必须确保提供的FrameAllocator是有效的，并且在页表生命周期内保持有效
    pub(crate) unsafe fn new(allocator: A) -> PagingResult<Self> {
        let root = Frame::new_root(allocator)?;
        Ok(Self {
            root,
            retained_root_entries: None,
        })
    }

    /// Creates a non-owning view of an existing page-table root.
    ///
    /// The returned view may inspect and mutate page-table entries, but it
    /// never owns or releases any page-table frame. Only [`PageTable`] carries
    /// the corresponding frame-reclamation capability.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `paddr` names an aligned, initialized root
    /// table for `T`, that every table frame reachable from it remains mapped
    /// by `allocator` for the entire use of this value, and that all mutable
    /// access is serialized with hardware walkers and other page-table users.
    /// The caller must also ensure that the owning page table outlives this
    /// view.
    pub unsafe fn from_paddr(paddr: PhysAddr, allocator: A) -> Self {
        let root = Frame::from_root_paddr(paddr, allocator);
        Self {
            root,
            retained_root_entries: None,
        }
    }

    /// Maps one page with the requested page size.
    pub fn map_page(
        &mut self,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        page_size: usize,
        config: PteConfigOf<T>,
    ) -> PagingResult {
        let Some(level) = Frame::<T, A>::level_for_page_size(page_size) else {
            return Err(PagingError::invalid_size(
                "Page size is not represented by the page-table levels",
            ));
        };
        if level > 1 && level > T::max_block_level() {
            return Err(PagingError::invalid_size(
                "Page size exceeds the architecture's block-mapping level",
            ));
        }
        self.map(&MapConfig {
            vaddr: vaddr.align_down(page_size),
            paddr: paddr.align_down(page_size),
            size: page_size,
            pte: config,
            allow_huge: level > 1,
            flush: true,
        })
    }

    /// Maps a virtual region from a per-base-page physical resolver.
    ///
    /// The resolver may return a non-contiguous physical page sequence, so this
    /// API deliberately installs only base-page leaves. Use
    /// [`Self::map_linear_pages`] when the physical range is known to be
    /// contiguous and block mappings are allowed.
    ///
    /// Mappings installed by this call are rolled back if a later page fails.
    /// TLB invalidation is deferred and batched until the region has been
    /// updated.
    pub fn map_region(
        &mut self,
        start_vaddr: VirtAddr,
        get_paddr: impl Fn(VirtAddr) -> PhysAddr,
        size: usize,
        config: PteConfigOf<T>,
    ) -> PagingResult {
        self.map_region_checked(start_vaddr, |vaddr| Ok(get_paddr(vaddr)), size, config)
    }

    /// Maps a virtual region using a fallible physical-address resolver.
    ///
    /// The resolver is evaluated before each PTE write.  If it rejects a
    /// later page, mappings already installed by this invocation are rolled
    /// back and the resolver error is returned. This is the capability used
    /// by allocation-backed or sparse device mappings: address resolution
    /// must remain checked all the way through the page-table walker. Because
    /// the resolver does not prove contiguity, this API uses base-page leaves.
    pub fn map_region_checked(
        &mut self,
        start_vaddr: VirtAddr,
        get_paddr: impl FnMut(VirtAddr) -> PagingResult<PhysAddr>,
        size: usize,
        config: PteConfigOf<T>,
    ) -> PagingResult {
        self.map_region_with_selection(
            start_vaddr,
            get_paddr,
            size,
            config,
            RegionPageSelection::BasePages,
        )
    }

    fn map_region_with_selection(
        &mut self,
        start_vaddr: VirtAddr,
        mut get_paddr: impl FnMut(VirtAddr) -> PagingResult<PhysAddr>,
        size: usize,
        config: PteConfigOf<T>,
        page_selection: RegionPageSelection,
    ) -> PagingResult {
        if size == 0 {
            return Err(PagingError::invalid_size("Region size cannot be zero"));
        }
        if !start_vaddr.as_usize().is_multiple_of(T::PAGE_SIZE)
            || !size.is_multiple_of(T::PAGE_SIZE)
        {
            return Err(PagingError::alignment_error(
                "Region start and size must be base-page aligned",
            ));
        }
        start_vaddr.as_usize().checked_add(size).ok_or_else(|| {
            PagingError::address_overflow("Virtual address overflow in map_region")
        })?;
        Self::validate_address_width(start_vaddr, size, "map_region")?;

        let mut offset = 0;
        let mut flush_addrs = heapless::Vec::<VirtAddr, TARGETED_FLUSH_LIMIT>::new();
        let mut full_flush = false;
        let result = loop {
            if offset >= size {
                break Ok(());
            }
            let vaddr =
                VirtAddr::from_usize(start_vaddr.as_usize().checked_add(offset).ok_or_else(
                    || PagingError::address_overflow("Virtual address overflow in map_region"),
                )?);
            let paddr = match get_paddr(vaddr) {
                Ok(paddr) => paddr,
                Err(error) => {
                    let rollback_result = if offset == 0 {
                        Ok(())
                    } else {
                        self.unmap_with_config(&UnmapConfig {
                            start_vaddr,
                            size: offset,
                            flush: false,
                        })
                    };
                    break match rollback_result {
                        Ok(()) => Err(error),
                        Err(rollback_err) => Err(rollback_err),
                    };
                }
            };
            if !paddr.as_usize().is_multiple_of(T::PAGE_SIZE) {
                let rollback_result = if offset == 0 {
                    Ok(())
                } else {
                    self.unmap_with_config(&UnmapConfig {
                        start_vaddr,
                        size: offset,
                        flush: false,
                    })
                };
                break match rollback_result {
                    Ok(()) => Err(PagingError::alignment_error(
                        "Physical resolver returned an unaligned base page",
                    )),
                    Err(rollback_err) => Err(rollback_err),
                };
            }
            let page_size = match page_selection {
                RegionPageSelection::BasePages => T::PAGE_SIZE,
                RegionPageSelection::Linear { max_leaf_size } => {
                    largest_page_size::<T, A>(vaddr, paddr, size - offset, max_leaf_size)
                }
            };
            if let Err(err) = self.map(&MapConfig {
                vaddr: vaddr.align_down(page_size),
                paddr: paddr.align_down(page_size),
                size: page_size,
                pte: config,
                allow_huge: page_size > T::PAGE_SIZE,
                flush: false,
            }) {
                let rollback_result = if offset == 0 {
                    Ok(())
                } else {
                    self.unmap_with_config(&UnmapConfig {
                        start_vaddr,
                        size: offset,
                        flush: false,
                    })
                };
                break match rollback_result {
                    Ok(()) => Err(err),
                    Err(rollback_err) => Err(rollback_err),
                };
            }
            if !full_flush && flush_addrs.push(vaddr).is_err() {
                full_flush = true;
                flush_addrs.clear();
            }
            offset = match offset.checked_add(page_size) {
                Some(offset) => offset,
                None => {
                    let _ = self.unmap_with_config(&UnmapConfig {
                        start_vaddr,
                        size: offset,
                        flush: false,
                    });
                    break Err(PagingError::address_overflow(
                        "Mapping offset overflow in map_region",
                    ));
                }
            };
        };

        if full_flush {
            T::flush(None);
        } else {
            for vaddr in flush_addrs {
                T::flush(Some(vaddr));
            }
        }
        result
    }

    /// Unmaps one page and returns its physical address, flags, and page size.
    ///
    /// Descriptor publication and invalidation complete in the metadata's
    /// flush domain before returning. Empty child tables remain linked for
    /// reuse or root teardown, so this call never frees a frame that a remote
    /// hardware walker might still reference. The caller keeps the mapped
    /// physical owner alive until all hardware users have invalidated it.
    pub fn unmap_page(
        &mut self,
        vaddr: VirtAddr,
    ) -> PagingResult<(PhysAddr, PteConfigOf<T>, usize)> {
        let leaf = self.query_occupied_leaf(vaddr)?;
        let end = leaf
            .vaddr
            .as_usize()
            .checked_add(leaf.size)
            .ok_or_else(|| PagingError::address_overflow("unmap_page"))?;
        let range = leaf.vaddr..end.into();
        self.validate_owned_unmap_range(&range)?;
        self.root
            .clear_occupied_leaf(leaf.vaddr, Frame::<T, A>::table_levels())?;
        T::flush_leaf_batch(core::slice::from_ref(&leaf.vaddr));
        Ok((leaf.paddr, leaf.config, leaf.size))
    }

    pub(crate) fn retained_root_entry_range(&self) -> Option<(usize, usize)> {
        self.retained_root_entries
            .map(|span| (span.start, span.end))
    }

    pub(crate) fn validate_owned_unmap_range(&self, range: &Range<VirtAddr>) -> PagingResult {
        let size = range
            .end
            .as_usize()
            .checked_sub(range.start.as_usize())
            .ok_or_else(|| PagingError::invalid_range("Unmap range is reversed"))?;
        if size == 0 {
            return Ok(());
        }
        self.validate_unmap_params(range.start, size)?;
        Self::validate_address_width(range.start, size, "unmap_owned")
    }

    /// Unmaps one occupied leaf without reclaiming detached intermediate
    /// page-table frames.
    ///
    /// The returned ownership token must be retained by the stage-1 TLB gather
    /// until every CPU that could use this page table confirms invalidation.
    /// This method performs no TLB invalidation itself.
    pub fn unmap_page_deferred(
        &mut self,
        vaddr: VirtAddr,
    ) -> PagingResult<(PhysAddr, PteConfigOf<T>, usize, DeferredPageTableFrames<A>)> {
        let leaf = self.query_occupied_leaf(vaddr)?;
        let end = leaf
            .vaddr
            .as_usize()
            .checked_add(leaf.size)
            .ok_or_else(|| PagingError::address_overflow("unmap_page_deferred"))?;
        let mut deferred = None;
        let removed =
            self.unmap_range_deferred(leaf.vaddr..VirtAddr::from_usize(end), |batch| {
                deferred = Some(batch);
            })?;
        debug_assert_eq!(removed, 1);
        let tables = deferred.expect("an occupied leaf emits one deferred batch");
        Ok((leaf.paddr, leaf.config, leaf.size, tables))
    }

    /// Returns the huge block covering `vaddr` without changing the table.
    /// Retained non-present blocks are reported when the PTE format preserves
    /// their descriptor state.
    pub fn peek_huge_block(&self, vaddr: VirtAddr) -> Option<(PhysAddr, PteConfigOf<T>, usize)> {
        let (pte, level) = self
            .root
            .find_occupied_leaf(vaddr, Frame::<T, A>::table_levels())
            .ok()?;
        let is_dir = level > 1;
        pte.huge(is_dir).then(|| {
            (
                pte.paddr(is_dir),
                pte.config(is_dir),
                Frame::<T, A>::level_size(level),
            )
        })
    }

    /// Captures the existing page-table prefix for one currently absent leaf.
    ///
    /// This operation performs no allocation.  The returned plan owns only an
    /// allocator capability and copyable identity data, so a caller can drop
    /// its page-table lock before [`PageTableMapPlan::prepare`] allocates the
    /// missing suffix.  Apply rewalks the prefix and rejects a stale plan.
    pub fn plan_map_page(
        &self,
        vaddr: VirtAddr,
        page_size: usize,
    ) -> PagingResult<PageTableMapPlan<T, A>> {
        let Some(target_level) = Frame::<T, A>::level_for_page_size(page_size) else {
            return Err(PagingError::invalid_size(
                "Page size is not represented by the page-table levels",
            ));
        };
        if target_level > 1 && target_level > T::max_block_level() {
            return Err(PagingError::invalid_size(
                "Page size exceeds the architecture's block-mapping level",
            ));
        }
        if !vaddr.as_usize().is_multiple_of(page_size) {
            return Err(PagingError::alignment_error(
                "Virtual address not aligned to map-deposit leaf size",
            ));
        }
        Self::validate_address_width(vaddr, page_size, "plan_map_page")?;

        let mut parent = self.root.clone();
        let mut level = Frame::<T, A>::table_levels();
        loop {
            let index = Frame::<T, A>::virt_to_index(vaddr, level);
            let entry = parent.as_slice()[index];
            if level == target_level || entry.unused() {
                if level == target_level && !entry.unused() {
                    return Err(PagingError::mapping_conflict(vaddr, entry.paddr(level > 1)));
                }
                return Ok(PageTableMapPlan {
                    root_paddr: self.root_paddr(),
                    parent_paddr: parent.paddr,
                    vaddr,
                    page_size,
                    attach_level: level,
                    target_level,
                    allocator: self.root.allocator.clone(),
                    _marker: PhantomData,
                });
            }
            if entry.huge(true) {
                return Err(PagingError::mapping_conflict(vaddr, entry.paddr(true)));
            }
            if !entry.present() {
                return Err(PagingError::hierarchy_error(
                    "Non-present intermediate entry is not a leaf",
                ));
            }
            parent = Frame::from_paddr(entry.paddr(true), self.root.allocator.clone());
            level -= 1;
        }
    }

    /// Installs one fully prepared leaf without allocating or releasing memory.
    ///
    /// On failure the move-only deposit is returned to the caller, which must
    /// drop it after leaving any non-sleeping page-table critical section.  A
    /// successful apply publishes an already initialized suffix with one
    /// release-ordered parent store, then transfers every reserved frame to the
    /// live page-table tree.
    pub fn try_map_page_with(
        &mut self,
        mut deposit: PageTableMapDeposit<T, A>,
    ) -> Result<(), PageTableMapApplyError<T, A>> {
        if self.root_paddr() != deposit.plan.root_paddr {
            return Err(PageTableMapApplyError {
                error: PagingError::stale_map_deposit(deposit.plan.vaddr),
                deposit,
            });
        }

        let mut parent = self.root.clone();
        let mut level = Frame::<T, A>::table_levels();
        while level > deposit.plan.attach_level {
            let index = Frame::<T, A>::virt_to_index(deposit.plan.vaddr, level);
            let entry = parent.as_slice()[index];
            if entry.unused() || entry.huge(true) || !entry.present() {
                return Err(PageTableMapApplyError {
                    error: PagingError::stale_map_deposit(deposit.plan.vaddr),
                    deposit,
                });
            }
            parent = Frame::from_paddr(entry.paddr(true), self.root.allocator.clone());
            level -= 1;
        }
        if parent.paddr != deposit.plan.parent_paddr {
            return Err(PageTableMapApplyError {
                error: PagingError::stale_map_deposit(deposit.plan.vaddr),
                deposit,
            });
        }
        let index = Frame::<T, A>::virt_to_index(deposit.plan.vaddr, level);
        if !parent.as_slice()[index].unused() {
            return Err(PageTableMapApplyError {
                error: PagingError::stale_map_deposit(deposit.plan.vaddr),
                deposit,
            });
        }

        if let Some(path) = deposit.path.as_mut() {
            let path_root = path.root();
            // Every child descriptor and the leaf were initialized before the
            // suffix becomes reachable.  The release fence is the generic
            // counterpart of Linux pmd_install()'s smp_wmb().
            fence(Ordering::Release);
            parent.as_slice_mut()[index] = T::P::new_table(path_root.paddr);
            path.disarm();
        } else {
            debug_assert_eq!(deposit.plan.attach_level, deposit.plan.target_level);
            parent.as_slice_mut()[index] =
                T::P::new_page(deposit.paddr, deposit.config, deposit.plan.target_level > 1);
        }
        Ok(())
    }

    /// Publishes a prepared, empty page-table suffix.
    ///
    /// The operation only revalidates the captured prefix and performs one
    /// release-ordered parent-entry store.  It never allocates, frees, or
    /// flushes; a failed apply returns the detached suffix to its caller.
    pub fn try_install_map_path(
        &mut self,
        mut deposit: PageTablePathDeposit<T, A>,
    ) -> Result<(), PageTablePathApplyError<T, A>> {
        let stale = || PagingError::stale_map_deposit(deposit.plan.vaddr);
        if self.root_paddr() != deposit.plan.root_paddr
            || deposit.plan.attach_level <= deposit.plan.target_level
        {
            return Err(PageTablePathApplyError {
                error: stale(),
                deposit,
            });
        }

        let mut parent = self.root.clone();
        let mut level = Frame::<T, A>::table_levels();
        while level > deposit.plan.attach_level {
            let index = Frame::<T, A>::virt_to_index(deposit.plan.vaddr, level);
            let entry = parent.as_slice()[index];
            if entry.unused() || entry.huge(true) || !entry.present() {
                return Err(PageTablePathApplyError {
                    error: stale(),
                    deposit,
                });
            }
            parent = Frame::from_paddr(entry.paddr(true), self.root.allocator.clone());
            level -= 1;
        }
        if parent.paddr != deposit.plan.parent_paddr {
            return Err(PageTablePathApplyError {
                error: stale(),
                deposit,
            });
        }
        let index = Frame::<T, A>::virt_to_index(deposit.plan.vaddr, level);
        if !parent.as_slice()[index].unused() {
            return Err(PageTablePathApplyError {
                error: stale(),
                deposit,
            });
        }

        let path_root = deposit.path.root();
        fence(Ordering::Release);
        parent.as_slice_mut()[index] = T::P::new_table(path_root.paddr);
        deposit.path.disarm();
        Ok(())
    }

    /// Captures the exact occupied leaf covering `vaddr` without allocating.
    pub fn plan_unmap_page(&self, vaddr: VirtAddr) -> PagingResult<PageTableLeafPlan<T>> {
        if T::strict_address_width() && !Self::is_addr_in_width(vaddr.as_usize()) {
            return Err(PagingError::address_overflow("plan_unmap_page"));
        }
        let (pte, level) = self
            .root
            .find_occupied_leaf(vaddr, Frame::<T, A>::table_levels())?;
        let page_size = Frame::<T, A>::level_size(level);
        let leaf_vaddr = vaddr.align_down(page_size);
        let mut parent = self.root.clone();
        let mut current_level = Frame::<T, A>::table_levels();
        while current_level > level {
            let index = Frame::<T, A>::virt_to_index(leaf_vaddr, current_level);
            let entry = parent.as_slice()[index];
            if entry.unused() || entry.huge(true) || !entry.present() {
                return Err(PagingError::hierarchy_error(
                    "Occupied leaf path changed while it was captured",
                ));
            }
            parent = Frame::from_paddr(entry.paddr(true), self.root.allocator.clone());
            current_level -= 1;
        }
        Ok(PageTableLeafPlan {
            root_paddr: self.root_paddr(),
            parent_paddr: parent.paddr,
            vaddr: leaf_vaddr,
            paddr: pte.paddr(level > 1),
            config: pte.config(level > 1),
            page_size,
            level,
            _marker: PhantomData,
        })
    }

    /// Captures one source leaf and the destination state for a later batch
    /// move.  The destination hierarchy must already exist when it is vacant.
    pub fn plan_move_page(
        &self,
        source_vaddr: VirtAddr,
        destination_vaddr: VirtAddr,
    ) -> PagingResult<PageTableMovePlan<T, A>> {
        let source = self.plan_unmap_page(source_vaddr)?;
        if source.vaddr != source_vaddr
            || !destination_vaddr
                .as_usize()
                .is_multiple_of(source.page_size)
        {
            return Err(PagingError::alignment_error(
                "Page move endpoints must align to the source leaf",
            ));
        }
        Self::validate_address_width(destination_vaddr, source.page_size, "plan_move_page")?;

        let destination = match self.plan_map_page(destination_vaddr, source.page_size) {
            Ok(plan) if plan.attach_level == plan.target_level => {
                PageTableMoveDestination::Vacant(plan)
            }
            Ok(_) => {
                return Err(PagingError::hierarchy_error(
                    "Destination page-table path must be prepared before a move",
                ));
            }
            Err(PagingError::MappingConflict { .. }) => {
                PageTableMoveDestination::Occupied(self.plan_unmap_page(destination_vaddr)?)
            }
            Err(error) => return Err(error),
        };
        Ok(PageTableMovePlan {
            source,
            destination_vaddr,
            destination,
        })
    }

    fn validate_leaf_plan(&self, plan: &PageTableLeafPlan<T>) -> PagingResult<()>
    where
        PteConfigOf<T>: PartialEq,
    {
        let stale = || PagingError::stale_map_deposit(plan.vaddr);
        if self.root_paddr() != plan.root_paddr {
            return Err(stale());
        }
        let mut parent = self.root.clone();
        let mut level = Frame::<T, A>::table_levels();
        while level > plan.level {
            let index = Frame::<T, A>::virt_to_index(plan.vaddr, level);
            let entry = parent.as_slice()[index];
            if entry.unused() || entry.huge(true) || !entry.present() {
                return Err(stale());
            }
            parent = Frame::from_paddr(entry.paddr(true), self.root.allocator.clone());
            level -= 1;
        }
        if parent.paddr != plan.parent_paddr {
            return Err(stale());
        }
        let entry = parent.as_slice()[Frame::<T, A>::virt_to_index(plan.vaddr, level)];
        if entry.unused()
            || (level > 1 && !entry.huge(true))
            || entry.paddr(level > 1) != plan.paddr
            || entry.config(level > 1) != plan.config
            || Frame::<T, A>::level_size(level) != plan.page_size
        {
            return Err(stale());
        }
        Ok(())
    }

    fn validate_vacant_move_target(&self, plan: &PageTableMapPlan<T, A>) -> PagingResult<()> {
        let stale = || PagingError::stale_map_deposit(plan.vaddr);
        if self.root_paddr() != plan.root_paddr || plan.attach_level != plan.target_level {
            return Err(stale());
        }
        let mut parent = self.root.clone();
        let mut level = Frame::<T, A>::table_levels();
        while level > plan.target_level {
            let index = Frame::<T, A>::virt_to_index(plan.vaddr, level);
            let entry = parent.as_slice()[index];
            if entry.unused() || entry.huge(true) || !entry.present() {
                return Err(stale());
            }
            parent = Frame::from_paddr(entry.paddr(true), self.root.allocator.clone());
            level -= 1;
        }
        if parent.paddr != plan.parent_paddr
            || !parent.as_slice()[Frame::<T, A>::virt_to_index(plan.vaddr, level)].unused()
        {
            return Err(stale());
        }
        Ok(())
    }

    /// Clears one previously planned leaf without pruning directories or
    /// performing a TLB flush.
    ///
    /// The caller retains ownership of the mapped data frame and must attach a
    /// later TLB obligation before releasing it.  Empty page-table directories
    /// remain owned by this page table and can be reused by a subsequent fault.
    pub fn try_unmap_page_with(
        &mut self,
        plan: PageTableLeafPlan<T>,
    ) -> PagingResult<(PhysAddr, PteConfigOf<T>, usize)>
    where
        PteConfigOf<T>: PartialEq,
    {
        self.validate_leaf_plan(&plan)?;
        let mut parent: Frame<T, A> =
            Frame::from_paddr(plan.parent_paddr, self.root.allocator.clone());
        parent.as_slice_mut()[Frame::<T, A>::virt_to_index(plan.vaddr, plan.level)].clear();
        Ok((plan.paddr, plan.config, plan.page_size))
    }

    /// Applies a sorted batch of page moves after validating every preimage.
    ///
    /// No descriptor is changed until the whole slice passes validation.  The
    /// apply phase then consists only of PTE clears/stores: it cannot allocate,
    /// free, flush, or fail.  Source directories are intentionally retained,
    /// matching Linux's PTE move before `free_pgtables()` handles the detached
    /// source VMA.
    pub fn try_move_pages_with(&mut self, plans: &[PageTableMovePlan<T, A>]) -> PagingResult<usize>
    where
        PteConfigOf<T>: PartialEq,
    {
        let mut source_bounds = None::<(VirtAddr, VirtAddr)>;
        let mut destination_bounds = None::<(VirtAddr, VirtAddr)>;
        let mut previous_source_end = None::<VirtAddr>;
        let mut previous_destination_end = None::<VirtAddr>;

        for plan in plans {
            let source_end = plan
                .source
                .vaddr
                .checked_add(plan.source.page_size)
                .ok_or_else(|| PagingError::address_overflow("page move source range"))?;
            let destination_end = plan
                .destination_vaddr
                .checked_add(plan.source.page_size)
                .ok_or_else(|| PagingError::address_overflow("page move destination range"))?;
            if previous_source_end.is_some_and(|end| end > plan.source.vaddr)
                || previous_destination_end.is_some_and(|end| end > plan.destination_vaddr)
            {
                return Err(PagingError::invalid_range(
                    "Page move plans must be sorted and non-overlapping",
                ));
            }
            previous_source_end = Some(source_end);
            previous_destination_end = Some(destination_end);
            source_bounds = Some(
                source_bounds.map_or((plan.source.vaddr, source_end), |(start, _)| {
                    (start, source_end)
                }),
            );
            destination_bounds = Some(
                destination_bounds
                    .map_or((plan.destination_vaddr, destination_end), |(start, _)| {
                        (start, destination_end)
                    }),
            );

            self.validate_leaf_plan(&plan.source)?;
            match &plan.destination {
                PageTableMoveDestination::Vacant(target) => {
                    self.validate_vacant_move_target(target)?;
                }
                PageTableMoveDestination::Occupied(target) => {
                    self.validate_leaf_plan(target)?;
                }
            }
        }
        if let (Some((source_start, source_end)), Some((destination_start, destination_end))) =
            (source_bounds, destination_bounds)
            && source_start < destination_end
            && destination_start < source_end
        {
            return Err(PagingError::invalid_range(
                "Page move source and destination ranges overlap",
            ));
        }

        let allocator = self.root.allocator.clone();
        for plan in plans {
            let mut source_parent: Frame<T, A> =
                Frame::from_paddr(plan.source.parent_paddr, allocator.clone());
            source_parent.as_slice_mut()
                [Frame::<T, A>::virt_to_index(plan.source.vaddr, plan.source.level)]
            .clear();
            if let PageTableMoveDestination::Vacant(target) = &plan.destination {
                let mut destination_parent: Frame<T, A> =
                    Frame::from_paddr(target.parent_paddr, allocator.clone());
                fence(Ordering::Release);
                destination_parent.as_slice_mut()
                    [Frame::<T, A>::virt_to_index(target.vaddr, target.target_level)] =
                    T::P::new_page(
                        plan.source.paddr,
                        plan.source.config,
                        target.target_level > 1,
                    );
            }
        }
        Ok(plans.len())
    }

    /// Allocates a pre-zeroed child table and binds it to the currently
    /// observed huge leaf.
    ///
    /// The returned deposit may be stored by a mapping owner until a future
    /// partial operation needs to split the leaf.  Apply revalidates the root,
    /// virtual range, physical frame, configuration, and size before touching
    /// any descriptor.
    pub fn prepare_huge_split(&self, vaddr: VirtAddr) -> PagingResult<HugeSplitDeposit<T, A>> {
        let (block_paddr, block_config, block_size) = self
            .peek_huge_block(vaddr)
            .ok_or_else(PagingError::not_mapped)?;
        let block_vaddr = vaddr.align_down(block_size);
        let table = ReservedTable {
            frame: Some(Frame::<T, A>::new(self.root.allocator.clone())?),
            retired: false,
        };
        Ok(HugeSplitDeposit {
            table,
            root_paddr: self.root_paddr(),
            block_vaddr,
            block_paddr,
            block_config,
            block_size,
        })
    }

    fn validate_huge_split_deposit(&self, deposit: &HugeSplitDeposit<T, A>) -> PagingResult
    where
        PteConfigOf<T>: PartialEq,
    {
        if deposit.table.retired {
            return Err(PagingError::UnconfirmedHugeSplitRetirement);
        }
        let current = self.peek_huge_block(deposit.block_vaddr);
        if self.root_paddr() != deposit.root_paddr
            || !current.is_some_and(|(paddr, config, size)| {
                paddr == deposit.block_paddr
                    && config == deposit.block_config
                    && size == deposit.block_size
            })
        {
            return Err(PagingError::stale_huge_split(deposit.block_vaddr));
        }
        Ok(())
    }

    fn try_apply_huge_split_deposit(
        &mut self,
        mut deposit: HugeSplitDeposit<T, A>,
        fill: HugeSplitFill,
    ) -> Result<InstalledHugeSplit<T>, HugeSplitApplyError<T, A>>
    where
        PteConfigOf<T>: PartialEq,
    {
        if let Err(error) = self.validate_huge_split_deposit(&deposit) {
            return Err(HugeSplitApplyError { error, deposit });
        }
        let child_table_paddr = deposit.table.frame().paddr;
        let frame = deposit.table.frame();
        let (block_paddr, block_config, block_size) = match self.root.split_huge_page_recursive(
            deposit.block_vaddr,
            Frame::<T, A>::table_levels(),
            frame,
            fill,
        ) {
            Ok(installed) => installed,
            Err(error) => return Err(HugeSplitApplyError { error, deposit }),
        };
        // The child frame is now reachable from the tree.  Disarm immediately
        // after the structural apply so no later receipt construction can
        // accidentally free a live page-table frame.
        deposit.table.disarm();
        Ok(InstalledHugeSplit {
            root_paddr: deposit.root_paddr,
            block_vaddr: deposit.block_vaddr,
            block_paddr,
            block_config,
            block_size,
            child_table_paddr,
        })
    }

    /// Consumes a bound deposit and splits its huge block into inherited finer
    /// leaves.  No allocation occurs during apply.
    pub fn split_huge_page_with(
        &mut self,
        deposit: HugeSplitDeposit<T, A>,
    ) -> PagingResult<InstalledHugeSplit<T>>
    where
        PteConfigOf<T>: PartialEq,
    {
        self.try_split_huge_page_with(deposit)
            .map_err(|failure| failure.into_parts().0)
    }

    /// Transactional variant of [`Self::split_huge_page_with`].  On failure the
    /// caller receives the still-owned deposit and can put it back into its
    /// mapping slot without allocating during recovery.
    pub fn try_split_huge_page_with(
        &mut self,
        deposit: HugeSplitDeposit<T, A>,
    ) -> Result<InstalledHugeSplit<T>, HugeSplitApplyError<T, A>>
    where
        PteConfigOf<T>: PartialEq,
    {
        self.try_apply_huge_split_deposit(deposit, HugeSplitFill::Inherit)
    }

    /// Splits a huge block and installs an empty child table for a caller that
    /// will materialize non-contiguous finer leaves under the same mutation
    /// domain. The old block metadata is returned for rollback/accounting.
    pub fn split_huge_block_to_empty_table(
        &mut self,
        deposit: HugeSplitDeposit<T, A>,
    ) -> PagingResult<InstalledHugeSplit<T>>
    where
        PteConfigOf<T>: PartialEq,
    {
        self.try_apply_huge_split_deposit(deposit, HugeSplitFill::Empty)
            .map_err(|failure| failure.into_parts().0)
    }

    /// Rolls an installed split back to the exact huge descriptor captured by
    /// its receipt and returns ownership of the withdrawn child table.
    ///
    /// No allocation occurs.  The returned deposit is bound to the restored
    /// block, but cannot be reused or dropped to release the formerly live
    /// page-table frame until a remote TLB receipt confirms its retirement.
    /// Dropping an unconfirmed deposit deliberately leaks that frame. This is
    /// the inverse of
    /// [`Self::split_huge_page_with`] used by unpublished transaction aborts.
    pub fn restore_huge_split(
        &mut self,
        installed: InstalledHugeSplit<T>,
    ) -> PagingResult<HugeSplitDeposit<T, A>> {
        if self.root_paddr() != installed.root_paddr {
            return Err(PagingError::stale_huge_split(installed.block_vaddr));
        }
        let frame = self.root.restore_huge_page_recursive(
            installed.block_vaddr,
            installed.block_paddr,
            installed.block_config,
            installed.block_size,
            installed.child_table_paddr,
            Frame::<T, A>::table_levels(),
        )?;
        Ok(HugeSplitDeposit {
            table: ReservedTable {
                frame: Some(frame),
                retired: true,
            },
            root_paddr: installed.root_paddr,
            block_vaddr: installed.block_vaddr,
            block_paddr: installed.block_paddr,
            block_config: installed.block_config,
            block_size: installed.block_size,
        })
    }

    /// Prepares and performs an inherited huge split. Transactional callers
    /// should retain [`HugeSplitDeposit`] from [`Self::prepare_huge_split`]
    /// before entering their mutation critical section.
    pub fn split_huge_page(&mut self, vaddr: VirtAddr) -> PagingResult<usize>
    where
        PteConfigOf<T>: PartialEq,
    {
        let deposit = self.prepare_huge_split(vaddr)?;
        self.split_huge_page_with(deposit)
            .map(|installed| installed.block_size())
    }

    /// Changes one existing mapping's flags and returns its page size.
    /// Descriptor publication and invalidation complete in the metadata's
    /// flush domain. A shared table needs external shootdown before the caller
    /// may rely on access being revoked for every hardware user.
    pub fn protect_page(&mut self, vaddr: VirtAddr, config: PteConfigOf<T>) -> PagingResult<usize> {
        let (page_size, requires_bbm, old_config) =
            self.root
                .protect_recursive(vaddr, config, Frame::<T, A>::table_levels())?;
        if requires_bbm {
            T::complete_replaced_leaf(vaddr);
        } else {
            T::flush_leaf_batch_data(core::slice::from_ref(&vaddr));
            // Cross-modifying-code serialization only when the old or the new
            // permissions can place bytes into the instruction stream. Data
            // mappings never contribute stale instructions.
            if T::P::config_is_executable(&old_config) || T::P::config_is_executable(&config) {
                T::serialize_instruction_fetch();
            }
        }
        Ok(page_size)
    }

    /// Changes flags for a region. Unmapped base pages are skipped.
    ///
    /// Leaf invalidation stays per page, but the cross-modifying-code
    /// instruction serialization is hoisted to one barrier at the end of the
    /// region when the old or new permissions are executable. A serializing
    /// barrier is a global instruction-ordering point, so one after the last
    /// invalidation covers every earlier descriptor write; the local CPU runs
    /// kernel code in between, and remote CPUs synchronize through the
    /// platform shootdown (same batching argument as Linux mmu_gather and
    /// text_poke).
    pub fn protect_region(
        &mut self,
        start_vaddr: VirtAddr,
        size: usize,
        config: PteConfigOf<T>,
    ) -> PagingResult {
        let end = start_vaddr
            .as_usize()
            .checked_add(size)
            .ok_or_else(|| PagingError::address_overflow("protect_region"))?;
        if size == 0 {
            return Ok(());
        }

        // Linux splits only block mappings crossed by a protection boundary.
        // Interior blocks remain large mappings and can be updated as a unit.
        self.root.split_leaf_for_boundary(
            start_vaddr,
            start_vaddr,
            Frame::<T, A>::table_levels(),
        )?;
        self.root.split_leaf_for_boundary(
            VirtAddr::from_usize(end - 1),
            VirtAddr::from_usize(end),
            Frame::<T, A>::table_levels(),
        )?;

        let mut vaddr = start_vaddr;
        let mut exec_related = false;
        while vaddr.as_usize() < end {
            match self
                .root
                .protect_recursive(vaddr, config, Frame::<T, A>::table_levels())
            {
                Ok((page_size, requires_bbm, old_config)) => {
                    if requires_bbm {
                        T::complete_replaced_leaf(vaddr);
                    } else {
                        T::flush_leaf_batch_data(core::slice::from_ref(&vaddr));
                    }
                    exec_related |= T::P::config_is_executable(&old_config)
                        || T::P::config_is_executable(&config);
                    vaddr = vaddr
                        .as_usize()
                        .checked_add(page_size)
                        .map(VirtAddr::from_usize)
                        .ok_or_else(|| {
                            PagingError::address_overflow("protect_region address advance")
                        })?;
                }
                Err(PagingError::NotMapped) => {
                    vaddr = vaddr
                        .as_usize()
                        .checked_add(T::PAGE_SIZE)
                        .map(VirtAddr::from_usize)
                        .ok_or_else(|| {
                            PagingError::address_overflow("protect_region address advance")
                        })?;
                }
                Err(err) => {
                    if exec_related {
                        T::serialize_instruction_fetch();
                    }
                    return Err(err);
                }
            }
        }
        if exec_related {
            T::serialize_instruction_fetch();
        }
        Ok(())
    }

    /// Remaps one existing mapping and returns its page size.
    ///
    /// Changed physical backing is invalidated before publishing the replacement.
    /// The caller must retain both physical owners until this operation completes
    /// in the metadata's flush domain. A shared table needs external shootdown
    /// before the old owner can be reclaimed or globally revoked.
    pub fn remap_page(
        &mut self,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        config: PteConfigOf<T>,
    ) -> PagingResult<usize> {
        let (page_size, replaced) =
            self.root
                .remap_recursive(vaddr, paddr, config, Frame::<T, A>::table_levels())?;
        if replaced {
            T::complete_replaced_leaf(vaddr);
        } else {
            T::flush_leaf_batch(&[vaddr]);
        }
        Ok(page_size)
    }

    /// Queries one mapping and returns the translated physical address, flags, and page size.
    pub fn query(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PteConfigOf<T>, usize)> {
        let (paddr, pte, level) = self.translate_with_level(vaddr)?;
        Ok((
            paddr,
            pte.config(level > 1),
            Frame::<T, A>::level_size(level),
        ))
    }

    /// Queries one occupied leaf, including a non-present software mapping.
    ///
    /// Unlike [`Self::query`], this method distinguishes an unused entry from
    /// a leaf whose descriptor is retained while address translation is
    /// disabled. It is intended for ownership, rollback, and destructive
    /// page-table operations. Callers must not use a successful result as
    /// proof that the virtual address is currently accessible.
    pub fn query_occupied(&self, vaddr: VirtAddr) -> PagingResult<(T::P, usize)> {
        if T::strict_address_width() && !Self::is_addr_in_width(vaddr.as_usize()) {
            return Err(PagingError::address_overflow("query_occupied"));
        }
        self.root
            .find_occupied_leaf(vaddr, Frame::<T, A>::table_levels())
    }

    /// Queries descriptor ownership, including a non-present leaf.
    ///
    /// Unlike [`Self::query`], this returns the base addresses of the complete
    /// leaf and does not require hardware-valid translation. The result is
    /// metadata, not an access permission or a physical-memory lifetime pin.
    /// Callers must exclude table mutation while relying on this snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`PagingError::NotMapped`] for an unused entry or subtree and
    /// a hierarchy error for a malformed intermediate descriptor.
    fn query_occupied_leaf(&self, vaddr: VirtAddr) -> PagingResult<MappedLeaf<PteConfigOf<T>>> {
        let (pte, level) = self.query_occupied(vaddr)?;
        let size = Frame::<T, A>::level_size(level);
        Ok(MappedLeaf {
            vaddr: vaddr.align_down(size),
            paddr: pte.paddr(level > 1),
            size,
            config: pte.config(level > 1),
        })
    }

    /// 映射虚拟地址范围到物理地址范围
    pub fn map(&mut self, config: &MapConfig<PteConfigOf<T>>) -> PagingResult {
        self.root.map_range_recursive(Self::mapping_config(config)?)
    }

    /// 取消映射虚拟地址范围
    ///
    /// # 参数
    /// - `start_vaddr`: 要取消映射的起始虚拟地址
    /// - `size`: 要取消映射的大小（字节）
    ///
    /// # 返回值
    /// - `Ok(())`: 取消映射成功
    /// - `Err(PagingError)`: 取消映射失败
    ///
    /// # 行为
    /// - 清除指定虚拟地址范围内的所有页表项
    /// - 自动回收空的子页表帧
    /// - 支持大页和普通页面的取消映射
    /// - 根据配置刷新TLB
    pub fn unmap(&mut self, start_vaddr: VirtAddr, size: usize) -> PagingResult<()> {
        // 验证输入参数
        self.validate_unmap_params(start_vaddr, size)?;

        // 检查大小溢出
        let end_vaddr: VirtAddr = match start_vaddr.as_usize().checked_add(size) {
            Some(end) => VirtAddr::from_usize(end),
            None => {
                return Err(PagingError::address_overflow(
                    "Virtual address overflow in unmap",
                ));
            }
        };
        Self::validate_address_width(start_vaddr, size, "unmap")?;

        self.root.unmap_range_recursive(UnmapRecursiveConfig {
            start_vaddr,
            end_vaddr,
            level: Frame::<T, A>::table_levels(),
            flush: true, // 默认刷新TLB确保一致性
            retained_root_entries: self
                .retained_root_entries
                .map(|entries| (entries.start, entries.end)),
        })?;

        Ok(())
    }

    /// Removes mappings with configurable immediate leaf invalidation.
    ///
    /// `flush: false` does not suppress the completed invalidation required
    /// before recycling detached child tables. The caller must still invalidate
    /// stale leaf translations before releasing their physical pages.
    pub fn unmap_with_config(&mut self, config: &UnmapConfig) -> PagingResult<()> {
        self.validate_unmap_params(config.start_vaddr, config.size)?;

        let end_vaddr = match config.start_vaddr.as_usize().checked_add(config.size) {
            Some(end) => VirtAddr::from_usize(end),
            None => {
                return Err(PagingError::address_overflow(
                    "Virtual address overflow in unmap_with_config",
                ));
            }
        };
        Self::validate_address_width(config.start_vaddr, config.size, "unmap_with_config")?;

        self.root.unmap_range_recursive(UnmapRecursiveConfig {
            start_vaddr: config.start_vaddr,
            end_vaddr,
            level: Frame::<T, A>::table_levels(),
            flush: config.flush,
            retained_root_entries: self
                .retained_root_entries
                .map(|entries| (entries.start, entries.end)),
        })?;

        Ok(())
    }

    /// 验证取消映射参数的有效性
    fn validate_unmap_params(&self, start_vaddr: VirtAddr, size: usize) -> PagingResult<()> {
        if size == 0 {
            return Err(PagingError::invalid_size("Size cannot be zero in unmap"));
        }

        // 检查虚拟地址是否页对齐
        if !start_vaddr.as_usize().is_multiple_of(T::PAGE_SIZE) {
            return Err(PagingError::alignment_error(
                "Start virtual address not page aligned in unmap",
            ));
        }

        // 检查大小是否页对齐
        if !size.is_multiple_of(T::PAGE_SIZE) {
            return Err(PagingError::alignment_error(
                "Size not page aligned in unmap",
            ));
        }

        Ok(())
    }

    /// 创建页表遍历迭代器
    pub fn walk_all(&self, config: WalkConfig) -> PageTableWalker<'_, T, A> {
        PageTableWalker::new(self, config)
    }

    /// Visits physical storage of the root and every reachable table frame.
    /// Does not allocate, mutate PTEs, or report leaf data/huge-page frames.
    /// The borrow must exclude concurrent software mutation of the hierarchy.
    /// A concatenated root is reported as one span containing all root frames.
    pub fn visit_table_frames<E>(
        &self,
        mut visit: impl FnMut(PhysAddr, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        visit(self.root.paddr, T::PAGE_SIZE * Frame::<T, A>::root_frames())?;
        for info in self.walk_all(WalkConfig {
            start_vaddr: 0.into(),
            end_vaddr: usize::MAX.into(),
        }) {
            if info.pte.present() && !info.is_final_mapping {
                visit(info.pte.paddr(true), T::PAGE_SIZE)?;
            }
        }
        Ok(())
    }

    /// Walks present descriptors intersecting `[start_vaddr, end_vaddr)`.
    ///
    /// The iterator includes present intermediate page-table entries as well
    /// as leaf and huge-block mappings. Use [`Self::walk_valid`] to restrict
    /// the result to final mappings.
    pub fn walk(
        &self,
        start_vaddr: VirtAddr,
        end_vaddr: VirtAddr,
    ) -> impl Iterator<Item = crate::walk::PteInfo<T::P>> + '_ {
        let config = WalkConfig {
            start_vaddr,
            end_vaddr,
        };
        PageTableWalker::new(self, config).filter(|p| p.pte.present())
    }

    /// 遍历所有有效的最终映射页表项（过滤掉无效项和中间级别的页表指针）
    pub fn walk_valid(&self) -> impl Iterator<Item = crate::walk::PteInfo<T::P>> + '_ {
        self.walk(0.into(), usize::MAX.into())
            .filter(|p| p.pte.present() && p.is_final_mapping)
    }

    /// Walks every occupied final leaf, including retained non-present leaves.
    ///
    /// Rollback and quarantine code must distinguish an empty page-table slot
    /// from a descriptor that still owns a physical mapping but has had its
    /// access permissions removed. The walk scales with allocated page-table
    /// frames rather than with the represented virtual address span.
    pub fn walk_occupied(&self) -> impl Iterator<Item = crate::walk::PteInfo<T::P>> + '_ {
        self.walk_occupied_range(0.into(), usize::MAX.into())
    }

    /// Walks occupied final leaves whose represented range overlaps
    /// `[start_vaddr, end_vaddr)`.
    ///
    /// Unlike probing every base page, this follows only allocated page-table
    /// paths that intersect the requested range. Retained non-present leaves
    /// remain visible so rollback can keep PTE and software ownership in sync.
    pub fn walk_occupied_range(
        &self,
        start_vaddr: VirtAddr,
        end_vaddr: VirtAddr,
    ) -> impl Iterator<Item = crate::walk::PteInfo<T::P>> + '_ {
        let config = WalkConfig {
            start_vaddr,
            end_vaddr,
        };
        PageTableWalker::new_occupied(self, config)
            .filter(|p| p.level == 1 || p.pte.huge(p.level > 1))
    }

    /// Returns the mapping size represented by one page-table level.
    pub fn mapping_size_for_level(&self, level: usize) -> Option<usize> {
        (level != 0 && level <= T::level_bits().len()).then(|| Frame::<T, A>::level_size(level))
    }

    fn mapping_config(
        config: &MapConfig<PteConfigOf<T>>,
    ) -> PagingResult<MapRecursiveConfig<PteConfigOf<T>>> {
        let MapConfig {
            vaddr,
            paddr,
            size,
            pte,
            allow_huge,
            flush,
        } = *config;
        if size == 0 {
            return Err(PagingError::invalid_size("Size cannot be zero"));
        }
        if !vaddr.as_usize().is_multiple_of(T::PAGE_SIZE) {
            return Err(PagingError::alignment_error(
                "Virtual address not page aligned",
            ));
        }
        if !paddr.as_usize().is_multiple_of(T::PAGE_SIZE) {
            return Err(PagingError::alignment_error(
                "Physical address not page aligned",
            ));
        }

        // A partial final page still consumes a full base page. Keep the
        // requested end for block selection so padding cannot create a block.
        let overflow = || PagingError::address_overflow("Virtual or physical address overflow");
        let mapped_size = size
            .checked_next_multiple_of(T::PAGE_SIZE)
            .ok_or_else(overflow)?;
        if vaddr.as_usize().checked_add(mapped_size).is_none()
            || paddr.as_usize().checked_add(mapped_size).is_none()
        {
            return Err(overflow());
        }
        Self::validate_address_width(vaddr, size, "map")?;

        Ok(MapRecursiveConfig {
            start_vaddr: vaddr,
            start_paddr: paddr,
            end_vaddr: VirtAddr::from_usize(vaddr.as_usize() + size),
            level: Frame::<T, A>::table_levels(),
            allow_huge,
            flush,
            pte_template: pte,
        })
    }

    fn validate_address_width(
        start_vaddr: VirtAddr,
        size: usize,
        operation: &'static str,
    ) -> PagingResult<()> {
        if !T::strict_address_width() {
            return Ok(());
        }
        let Some(end) = start_vaddr.as_usize().checked_add(size) else {
            return Err(PagingError::address_overflow(
                "Virtual address range overflow",
            ));
        };
        let last = end - 1;
        if !Self::is_addr_in_width(start_vaddr.as_usize()) || !Self::is_addr_in_width(last) {
            return Err(PagingError::address_overflow(operation));
        }
        Ok(())
    }

    /// Returns the architectural base page size in bytes.
    pub const fn page_size() -> usize {
        T::PAGE_SIZE
    }

    /// Returns the number of page-table levels.
    pub fn table_levels() -> usize {
        T::level_bits().len()
    }

    /// Returns the number of significant low virtual-address bits represented
    /// by a page-table entry.
    pub fn valid_bits() -> usize {
        Frame::<T, A>::valid_bits()
    }

    fn is_addr_in_width(addr: usize) -> bool {
        let valid_bits = Self::valid_bits();
        if valid_bits >= usize::BITS as usize {
            return true;
        }
        addr < (1usize << valid_bits)
    }

    /// 通过虚拟地址查询页表项
    ///
    /// # 参数
    /// - `vaddr`: 要查询的虚拟地址
    ///
    /// # 返回值
    /// - `Ok(T::P)`: 找到的页表项，包含物理地址信息
    /// - `Err(PagingError)`: 查询失败，原因可能包括：
    ///   - 地址未映射
    ///   - 页表项无效
    ///   - 页表层次结构错误
    pub fn translate(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, T::P)> {
        self.translate_with_level(vaddr)
            .map(|(phys_addr, pte, _)| (phys_addr, pte))
    }

    /// Translates a virtual address and returns the matched PTE level.
    pub fn translate_with_level(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, T::P, usize)> {
        if T::strict_address_width() && !Self::is_addr_in_width(vaddr.as_usize()) {
            return Err(PagingError::address_overflow("translate"));
        }

        let (pte, level) = self
            .root
            .translate_recursive_with_level(vaddr, Frame::<T, A>::table_levels())?;

        let is_huge = pte.huge(level > 1);
        let pte_paddr = pte.paddr(level > 1);

        // 根据页表项类型计算正确的偏移
        let (phys_addr, _) = if is_huge {
            // 大页映射：需要使用实际级别的大小来计算偏移
            let level_size = Frame::<T, A>::level_size(level);
            let offset_in_page = vaddr.as_usize() % level_size;
            (
                PhysAddr::from_usize(pte_paddr.as_usize() + offset_in_page),
                level_size,
            )
        } else {
            // 普通页面映射：使用页面大小
            let offset_in_page = vaddr.as_usize() % T::PAGE_SIZE;
            (
                PhysAddr::from_usize(pte_paddr.as_usize() + offset_in_page),
                T::PAGE_SIZE,
            )
        };

        Ok((phys_addr, pte, level))
    }

    /// 通过虚拟地址查询物理地址（便利方法）
    ///
    /// # 参数
    /// - `vaddr`: 要查询的虚拟地址
    ///
    /// # 返回值
    /// - `Ok(PhysAddr)`: 找到的物理地址
    /// - `Err(PagingError)`: 查询失败
    pub fn translate_phys(&self, vaddr: VirtAddr) -> PagingResult<PhysAddr> {
        let (p, _) = self.translate(vaddr)?;
        Ok(p)
    }

    /// 检查虚拟地址是否已映射
    ///
    /// 这是一个便利方法，用于快速检查地址是否已映射而不需要获取页表项
    ///
    /// # 参数
    /// - `vaddr`: 要检查的虚拟地址
    ///
    /// # 返回值
    /// - `true`: 地址已映射
    /// - `false`: 地址未映射
    pub fn is_mapped(&self, vaddr: VirtAddr) -> bool {
        self.translate(vaddr).is_ok()
    }

    /// Whether the root slot covering this address has no descriptor at all.
    /// A directory with no mapped leaves still occupies its slot.
    pub fn root_entry_is_unused(&self, vaddr: VirtAddr) -> bool {
        let index = Frame::<T, A>::virt_to_index(vaddr, Frame::<T, A>::table_levels());
        self.root.as_slice()[index].unused()
    }

    /// 获取页表的根帧物理地址
    pub fn root_paddr(&self) -> crate::PhysAddr {
        self.root.paddr
    }
}

/// Returns the largest leaf size this step may install.
///
/// `max_leaf_size` bounds the block descriptor size; `None` leaves the
/// architecture's block level as the only bound.
fn largest_page_size<T: TableMeta, A: FrameAllocator>(
    vaddr: VirtAddr,
    paddr: PhysAddr,
    remaining: usize,
    max_leaf_size: Option<usize>,
) -> usize {
    let max_level = Frame::<T, A>::table_levels().min(T::max_block_level());
    for level in (2..=max_level).rev() {
        let page_size = Frame::<T, A>::level_size(level);
        if max_leaf_size.is_some_and(|max_leaf_size| page_size > max_leaf_size) {
            continue;
        }
        if vaddr.is_aligned(page_size) && paddr.is_aligned(page_size) && remaining >= page_size {
            return page_size;
        }
    }
    T::PAGE_SIZE
}

/// Rejects a leaf bound that no page-table level can represent.
fn validate_leaf_limit<T: TableMeta>(max_leaf_size: usize) -> PagingResult {
    if max_leaf_size < T::PAGE_SIZE || !max_leaf_size.is_power_of_two() {
        return Err(PagingError::invalid_size(
            "Leaf size limit must be a power of two and at least one base page",
        ));
    }
    Ok(())
}

/// Descriptor state accepted by one whole-leaf walk.
enum LeafEdit<'a, C> {
    Replace(&'a mut dyn FnMut(C) -> PagingResult<C>),
    Revoke,
    /// Reuse vacant slots in the hierarchy retained by a completed withdrawal.
    Restore(C),
}

/// A validated half-open request for a whole-leaf descriptor transaction.
struct WholeLeafRange {
    start_vaddr: VirtAddr,
    start_paddr: PhysAddr,
    size: usize,
    end_vaddr: VirtAddr,
}

/// Validates the arithmetic and alignment of a whole-leaf request.
///
/// Whether the request also starts and ends on whole *live* leaf boundaries
/// cannot be decided here: only the walk observes the actual leaf layout.
fn whole_leaf_range<T: TableMeta>(
    start_vaddr: VirtAddr,
    start_paddr: PhysAddr,
    size: usize,
) -> PagingResult<WholeLeafRange> {
    if size == 0 {
        return Err(PagingError::invalid_size(
            "Whole-leaf transaction size must not be empty",
        ));
    }
    if !start_vaddr.as_usize().is_multiple_of(T::PAGE_SIZE)
        || !start_paddr.as_usize().is_multiple_of(T::PAGE_SIZE)
    {
        return Err(PagingError::alignment_error(
            "Whole-leaf transaction address is not base-page aligned",
        ));
    }
    if !size.is_multiple_of(T::PAGE_SIZE) {
        return Err(PagingError::invalid_size(
            "Whole-leaf transaction size must cover whole base pages",
        ));
    }
    let end = start_vaddr
        .as_usize()
        .checked_add(size)
        .ok_or_else(|| PagingError::address_overflow("Whole-leaf transaction virtual range"))?;
    if start_paddr.as_usize().checked_add(size).is_none() {
        return Err(PagingError::address_overflow(
            "Whole-leaf transaction physical range",
        ));
    }
    Ok(WholeLeafRange {
        start_vaddr,
        start_paddr,
        size,
        end_vaddr: VirtAddr::from_usize(end),
    })
}

/// Collects every live leaf covering the part of `range` below `limit`, along
/// with the transaction's decision for that leaf.
///
/// The walk is driven by the requested address and indexes every level with
/// [`Frame::virt_to_index`], so it follows the metadata's real geometry: a
/// canonical AArch64 EL1 kernel address (`0xffff_...`) selects the same entries
/// as its low 48 bits, while a walk that rebuilt entry addresses from zero would
/// compare a low address against the request and reject it. Only the entries
/// covering the request are visited.
///
/// `cursor` strictly increases and each frame is entered at most once: a
/// directory is descended once, limited to the part of its span inside the
/// request, and a leaf must be the next expected leaf and map
/// `start_paddr + offset`. A data frame reused at a second address is therefore
/// rejected as a physical-address mismatch, and a reused *descriptor slot* can
/// only be reached through a shared physical table frame, which the safety
/// contract of [`PageTableRef::replace_whole_leaf_attributes`] excludes.
///
/// The request shape is shared by every whole-leaf transaction, so a capture
/// that withdraws leaves reuses the same preflight and the same rejection
/// boundaries as a replacement; only the decision recorded per leaf differs.
fn collect_whole_leaves<T: TableMeta, A: FrameAllocator>(
    frame: &mut Frame<T, A>,
    level: usize,
    range: &WholeLeafRange,
    limit: VirtAddr,
    cursor: &mut VirtAddr,
    scratch: &mut LeafReplacementScratch<T>,
    edit: &mut LeafEdit<'_, PteConfigOf<T>>,
) -> PagingResult {
    let level_size = Frame::<T, A>::level_size(level);
    let is_dir = level > 1;
    // SAFETY: the caller holds the page table's writer authority for the whole
    // transaction and keeps the covered hierarchy a tree, so this is the only
    // writer handle derived for this frame. Every access goes through it and no
    // reference to these entries is created while the handle is live.
    let entries = frame.as_slice_mut().as_mut_ptr();

    while cursor.as_usize() < limit.as_usize() {
        let index = Frame::<T, A>::virt_to_index(*cursor, level);
        let entry_base = (cursor.as_usize() / level_size)
            .checked_mul(level_size)
            .ok_or_else(|| PagingError::address_overflow("Leaf replacement entry base"))?;

        // SAFETY: `virt_to_index` returns an index inside this frame.
        let entry = unsafe { entries.add(index).read() };
        let vacant = entry.unused();
        let restoring = matches!(edit, LeafEdit::Restore(_));
        if vacant && !restoring || !vacant && !entry.present() {
            return Err(PagingError::not_mapped());
        }
        let entry_end = entry_base.checked_add(level_size);
        if vacant || level == 1 || entry.huge(is_dir) {
            if restoring && (!vacant || level > T::max_block_level().max(1)) {
                return Err(PagingError::hierarchy_error(
                    "Withdrawn leaf slot is occupied or its directory is missing",
                ));
            }
            let leaf_end = entry_end
                .ok_or_else(|| PagingError::address_overflow("Leaf replacement leaf end"))?;
            if entry_base < range.start_vaddr.as_usize() || leaf_end > range.end_vaddr.as_usize() {
                return Err(PagingError::invalid_range(
                    "Leaf replacement range does not start and end on whole live leaves",
                ));
            }
            if entry_base != cursor.as_usize() {
                return Err(PagingError::invalid_range(
                    "Leaf replacement range is not covered by consecutive live leaves",
                ));
            }
            let paddr = range.start_paddr + (entry_base - range.start_vaddr.as_usize());
            if !vacant && entry.paddr(is_dir) != paddr {
                return Err(PagingError::invalid_range(
                    "Leaf replacement leaf physical address does not match the request",
                ));
            }
            let config = match edit {
                LeafEdit::Replace(replace) => Some(replace(entry.config(is_dir))?),
                LeafEdit::Revoke => None,
                LeafEdit::Restore(config) => Some(*config),
            };
            let next = if let Some(config) = config {
                let next = T::P::new_page(paddr, config, is_dir);
                if !next.present() || next.huge(is_dir) != is_dir || next.paddr(is_dir) != paddr {
                    return Err(PagingError::hierarchy_error(
                        "Replacement descriptor does not describe the requested leaf",
                    ));
                }
                Some(next)
            } else {
                None
            };
            // SAFETY: `index` is inside this frame, so the address is non-null.
            let leaf = unsafe { core::ptr::NonNull::new_unchecked(entries.add(index)) };
            if !scratch.try_push(leaf, next) {
                return Err(PagingError::NoMemory);
            }
            *cursor = VirtAddr::from_usize(leaf_end);
            continue;
        }

        // Descend once, limited to the part of this directory inside the request,
        // so the frame below receives a single writer handle.
        let child_limit = entry_end.map_or(limit.as_usize(), |end| end.min(limit.as_usize()));
        let mut child = Frame::<T, A>::from_paddr(entry.paddr(true), frame.allocator.clone());
        collect_whole_leaves(
            &mut child,
            level - 1,
            range,
            VirtAddr::from_usize(child_limit),
            cursor,
            scratch,
            edit,
        )?;
    }
    Ok(())
}

impl<T: TableMeta, A: FrameAllocator> PageTableRef<T, A> {
    /// Runs the phases every whole-leaf transaction shares.
    ///
    /// The caller holds the page-table writer authority for the whole call and has
    /// already validated the request arithmetic through [`whole_leaf_range`].
    /// This helper applies the metadata's address-width rule and then captures
    /// every covered leaf before any descriptor changes, so a rejection returns
    /// [`LeafReplacementError::NotStarted`] with the mapping untouched. The
    /// architecture preflight then runs, `before_break` runs exactly once with
    /// every old leaf still live, every captured leaf is cleared, and one
    /// [`TableMeta::flush_before_make`] covers the whole request range.
    ///
    /// `Ok` is returned only after that invalidation completed, with the captured
    /// leaves still in `scratch`: the caller decides what follows the break
    /// (install replacements, or report the withdrawn extent). Emptying the
    /// buffer is not a job for these return paths; it is the [`LeafScratchGuard`]
    /// the caller holds, which also covers an unwind from the capture or
    /// maintenance closure. A failed flush reports
    /// [`LeafReplacementError::Unconfirmed`] with every captured leaf left
    /// cleared, because this helper never restores a descriptor.
    ///
    /// This is the only place that orders capture, preflight, maintenance, clear
    /// and the break flush, so the replacement and revocation entry points cannot
    /// drift apart. `operation` only names the entry point in the address-width
    /// diagnostic.
    fn begin_whole_leaf_break(
        &mut self,
        range: &WholeLeafRange,
        scratch: &mut LeafScratchGuard<'_, T>,
        mut edit: LeafEdit<'_, PteConfigOf<T>>,
        before_break: impl FnOnce(),
        operation: &'static str,
    ) -> Result<(), LeafReplacementError> {
        // Reuse the metadata's own width rule instead of inventing one: strict
        // metadata rejects an address the hardware could not form.
        Self::validate_address_width(range.start_vaddr, range.size, operation)
            .map_err(LeafReplacementError::NotStarted)?;

        let mut cursor = range.start_vaddr;
        if let Err(error) = collect_whole_leaves(
            &mut self.root,
            Frame::<T, A>::table_levels(),
            range,
            range.end_vaddr,
            &mut cursor,
            &mut **scratch,
            &mut edit,
        ) {
            return Err(LeafReplacementError::NotStarted(error));
        }
        if cursor != range.end_vaddr {
            // Every covered entry either advances the cursor or fails, so this
            // guards the "exactly covers" rule rather than a reachable state.
            return Err(LeafReplacementError::NotStarted(
                PagingError::invalid_range(
                    "Whole-leaf transaction range is not covered by live leaves",
                ),
            ));
        }

        // Architecture preflight: metadata that cannot confirm the
        // break-before-make domain reports it here, before any descriptor is
        // touched, and the mapping is still complete.
        if let Err(error) = T::prepare_break_before_make() {
            return Err(LeafReplacementError::NotStarted(error));
        }

        // The caller quiesces externally managed state with every old leaf still
        // live. It runs exactly once, after the preflight succeeded.
        before_break();

        // Break: every captured leaf becomes invalid. Nothing is reclaimed; this
        // layer never owned the physical frames.
        for (leaf, _) in scratch.slots() {
            // SAFETY: `leaf` still designates the descriptor captured above, in a
            // frame this call owns. Clearing it is the documented writer
            // operation on that frame.
            unsafe {
                let mut cleared = leaf.as_ptr().read();
                cleared.clear();
                leaf.as_ptr().write(cleared);
            }
        }

        if let Err(error) = T::flush_before_make(range.start_vaddr, range.size) {
            // The mapping is already broken. Reporting the transaction as
            // complete without a completed pre-make invalidation could revive a
            // stale translation, so every leaf stays invalid.
            return Err(LeafReplacementError::Unconfirmed(error));
        }
        Ok(())
    }

    /// Replaces the attributes of every live leaf covering
    /// `start_vaddr..start_vaddr + size` as one bounded transaction.
    ///
    /// The request must be a non-empty, base-page-aligned half-open range whose
    /// translated physical range starts at `start_paddr` and has the same size.
    /// It must be covered exactly by whole live leaves: the first and last leaf
    /// may not be partially covered, no leaf may be missing or not present, and
    /// every leaf must map `start_paddr + (leaf_base - start_vaddr)`. A block
    /// leaf is replaced as a block and a base page as a base page: this call
    /// never splits, merges, attaches or detaches a page-table descriptor, and
    /// it never allocates or releases a page-table frame.
    ///
    /// `replacement` observes the configuration of each live leaf and returns
    /// the configuration of its replacement. The physical frame and the leaf
    /// level are supplied by this function, and the resulting descriptor is
    /// preflighted to be a present leaf of the same kind for the same frame, so
    /// a configuration that would clear validity or redirect the mapping is
    /// rejected before any descriptor changes. A descriptor format whose
    /// hardware may update accessed/dirty state must preserve or deliberately
    /// clear it in the returned configuration.
    ///
    /// # Allocation
    ///
    /// The transaction allocates nothing: not a page-table frame and not
    /// scratch growth. `scratch` must already hold one slot per replaced leaf
    /// (reserve `size / T::PAGE_SIZE` when the live leaf layout is not known
    /// yet); an exhausted reservation fails with [`PagingError::NoMemory`]
    /// before any descriptor changes.
    ///
    /// # Ordering and failure
    ///
    /// 1. The request is validated and every leaf is captured for inspection
    ///    only, so a rejection returns [`LeafReplacementError::NotStarted`] with
    ///    the mapping untouched.
    /// 2. [`TableMeta::prepare_break_before_make`] runs as the architecture's
    ///    preflight; its error is reported as `NotStarted`, never swallowed.
    /// 3. `before_break` runs exactly once, with every old leaf still live, for
    ///    the work the caller's architecture needs before the break: it may read
    ///    the call stack, read metadata it prepared outside the lock, and touch
    ///    the old target mapping (for example cache maintenance over the frames
    ///    being re-described). It must not re-enter this page table and must not
    ///    publish or activate any access to the new mapping.
    /// 4. Every old leaf is cleared, then [`TableMeta::flush_before_make`] is
    ///    called once for the whole batch with the request range, not with one
    ///    address per leaf. A failure here leaves every leaf invalid and returns
    ///    [`LeafReplacementError::Unconfirmed`]: no replacement may be published
    ///    after an incomplete pre-make invalidation.
    /// 5. Every replacement leaf is written back serially, then
    ///    [`TableMeta::flush_after_make`] is called once for the whole request
    ///    range to publish them and to invalidate a translation the CPU may have
    ///    cached as invalid. That is a publication hook with its own contract,
    ///    not a second pre-make flush; a failure returns `Unconfirmed` with the
    ///    new leaves installed.
    ///
    /// # Scope and flush domain
    ///
    /// This is a bounded transaction for one production consumer, not a general
    /// page-table walker: it visits only the entries covering the request, uses
    /// this metadata's [`Frame::virt_to_index`] geometry, and assumes the covered
    /// hierarchy is a tree. Each phase uses its own metadata hook over the one
    /// range: [`TableMeta::flush_before_make`] for the break and
    /// [`TableMeta::flush_after_make`] for the publication. The coverage domain
    /// belongs to [`TableMeta`]: the default implementation performs a full
    /// invalidation when the range spans more than one base page and a
    /// single-address leaf invalidation for exactly one base page, in both
    /// phases. Metadata for architectures other than AArch64 must establish that
    /// its domain in each phase covers every CPU and stage that can hold a
    /// translation of the range. This API asserts no real hardware behaviour of a
    /// platform and never waits for a remote acknowledgment itself.
    ///
    /// # Caller obligations
    ///
    /// This layer owns no physical memory, so for the whole transaction the
    /// caller must:
    ///
    /// - be the only software writer of this page table and of the covered
    ///   hierarchy, and keep that hierarchy a tree: every physical page-table
    ///   frame reachable from the covered entries is reachable exactly once, with
    ///   no shared sub-table and no cycle. The walk holds one writer handle per
    ///   visited frame and does not deduplicate frames, so a shared frame would be
    ///   entered twice;
    /// - exclude every CPU and DMA agent from *using* the replaced range through
    ///   any alias, including a translation obtained before the call, until the
    ///   invalidation this API performs is confirmed in the caller's domain. A
    ///   hardware walker may still read the descriptors and cannot be prevented
    ///   from doing so; the caller owns the TLBI confirmation that makes those
    ///   walks, and any stale translation, harmless;
    /// - prevent any CPU from loading an old root or relying on a stale hierarchy
    ///   entry, and keep the page-table frames themselves, through every alias,
    ///   out of the replaced range;
    /// - treat `Unconfirmed` as permanent: the affected physical memory may
    ///   never be resumed, restored or returned to an allocator, because a failed
    ///   pre-make flush can leave a stale translation live on a CPU that never
    ///   acknowledged it.
    ///
    /// # Safety
    ///
    /// The caller must satisfy the obligations above and must be the only writer
    /// of the covered descriptors. From the clear step until the final flush the
    /// range may be untranslated on any CPU, so no access through the old or the
    /// new mapping may be relied on during the call.
    pub unsafe fn replace_whole_leaf_attributes(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        scratch: &mut LeafReplacementScratch<T>,
        replacement: impl FnMut(PteConfigOf<T>) -> PagingResult<PteConfigOf<T>>,
        before_break: impl FnOnce(),
    ) -> Result<(), LeafReplacementError> {
        let mut scratch = LeafScratchGuard::new(scratch);
        let mut replacement = replacement;
        let range = whole_leaf_range::<T>(start_vaddr, start_paddr, size)
            .map_err(LeafReplacementError::NotStarted)?;
        self.begin_whole_leaf_break(
            &range,
            &mut scratch,
            LeafEdit::Replace(&mut replacement),
            before_break,
            "replace_whole_leaf_attributes",
        )?;

        Self::publish_whole_leaves(&range, &scratch)
    }

    fn publish_whole_leaves(
        range: &WholeLeafRange,
        scratch: &LeafReplacementScratch<T>,
    ) -> Result<(), LeafReplacementError> {
        for (leaf, replacement) in scratch.slots() {
            if let Some(replacement) = replacement {
                // SAFETY: the exclusive walk retained each slot once. It is
                // still vacant and the break invalidation has completed.
                unsafe { leaf.as_ptr().write(replacement) };
            }
        }
        T::flush_after_make(range.start_vaddr, range.size)
            .map_err(LeafReplacementError::Unconfirmed)
    }

    /// Reinstalls a withdrawn linear extent with a caller-approved configuration.
    ///
    /// Rewalks the retained directories without allocating or splitting leaves.
    /// No descriptor is written until the entire extent is vacant and fits the
    /// scratch space. A failed publication must quarantine the backing.
    ///
    /// # Safety
    ///
    /// The caller must have kept this exact root and its covered hierarchy alive
    /// with the same directories since withdrawal, exclusive writer access and no other
    /// aliases. It must own the frames, have stopped all users (including DMA),
    /// completed cache maintenance and invalidations in every other translation
    /// domain, and verified that `config` is valid for the full extent. No agent
    /// may access the range until publication is confirmed. A failed publication
    /// forbids reuse of the extent, including through the new mapping.
    pub unsafe fn restore_whole_leaves(
        &mut self,
        revoked: RevokedLeafExtent<T>,
        config: PteConfigOf<T>,
        scratch: &mut LeafReplacementScratch<T>,
    ) -> Result<(), LeafReplacementError> {
        let mut scratch = LeafScratchGuard::new(scratch);
        if self.root_paddr() != revoked.root_paddr {
            return Err(LeafReplacementError::NotStarted(
                PagingError::hierarchy_error("Withdrawal belongs to a different root"),
            ));
        }
        let range = whole_leaf_range::<T>(revoked.vaddr, revoked.paddr, revoked.size)
            .map_err(LeafReplacementError::NotStarted)?;
        let mut cursor = revoked.vaddr;
        collect_whole_leaves(
            &mut self.root,
            Frame::<T, A>::table_levels(),
            &range,
            range.end_vaddr,
            &mut cursor,
            &mut scratch,
            &mut LeafEdit::Restore(config),
        )
        .map_err(LeafReplacementError::NotStarted)?;
        if cursor != range.end_vaddr || scratch.len() != revoked.leaves {
            return Err(LeafReplacementError::NotStarted(
                PagingError::hierarchy_error("Withdrawn leaf layout changed"),
            ));
        }
        T::prepare_break_before_make().map_err(LeafReplacementError::NotStarted)?;
        Self::publish_whole_leaves(&range, &scratch)
    }

    /// Withdraws every live leaf covering `start_vaddr..start_vaddr + size` as
    /// one break-before-make transaction.
    ///
    /// The request has exactly the shape
    /// [`Self::replace_whole_leaf_attributes`] documents: non-empty,
    /// base-page-aligned, translating forward to `start_paddr..start_paddr +
    /// size`, and covered by whole live leaves, including block leaves, which are
    /// withdrawn as blocks. No descriptor is split, merged, attached or detached,
    /// and no page-table or data frame is allocated or released. Empty
    /// intermediate directories stay linked, so a later mapping through the same
    /// path reuses them instead of allocating a new hierarchy.
    ///
    /// # Ordering
    ///
    /// This is the same transaction
    /// [`Self::replace_whole_leaf_attributes`] documents, including its
    /// allocation rule, its capture-before-change rule, the architecture
    /// preflight, the single `before_break` maintenance call with every old leaf
    /// still live, and one [`TableMeta::flush_before_make`] over the whole request
    /// range. It stops after that break phase: there is no make phase, so a
    /// successful flush returns the [`RevokedLeafExtent`] instead of installing
    /// descriptors. The scratch is left empty, no raw descriptor handle outlives
    /// the call, and no alias to the extent is activated.
    ///
    /// # Failure handling
    ///
    /// A rejection before the break returns [`LeafReplacementError::NotStarted`]
    /// with every descriptor, page-table frame and cached translation still
    /// describing the original mapping. A failed break flush returns
    /// [`LeafReplacementError::Unconfirmed`] with every captured leaf already
    /// cleared and left cleared: the extent must be retired permanently and must
    /// not be returned to an allocator. An `Unconfirmed` call yields no [`RevokedLeafExtent`] that
    /// could be used to put the extent back. Only the caller's own stop/reset of
    /// every user followed by a fresh mapping decision that re-proves exclusivity
    /// can establish a new mapping.
    ///
    /// # What the result establishes, and what it does not
    ///
    /// The result states that this root no longer establishes a translation for
    /// the extent, that the metadata's flush domain completed the invalidation
    /// for it, and which physical extent must now be retired. It deliberately
    /// does not establish that:
    ///
    /// - every CPU or DMA agent outside that flush domain has stopped using the
    ///   extent; the caller still owns that shootdown and must complete it before
    ///   reusing or freeing the physical frames;
    /// - the extent is free of guest cache state, of a host-canonical alias in
    ///   any other page table, or of device DMA that reached the same physical
    ///   memory through another root; retiring those is a separate owner decision
    ///   made above this layer;
    /// - the caller may restore the mapping: [`Self::restore_whole_leaves`]
    ///   requires a fresh quiescence and cache handoff proof;
    /// - the withdrawal still holds later: the value observes one call. It
    ///   describes the table only while the same owner keeps this root identity,
    ///   keeps the hierarchy exclusive and does not remap the range through this
    ///   or any other root. The root address it carries is metadata about where
    ///   the withdrawal happened, not a long-lived capability, ownership token or
    ///   reusable handle.
    ///
    /// # Scope
    ///
    /// This is a bounded primitive for one root's covered hierarchy. It owns no
    /// physical memory, implements no pool or owner, and makes no claim about the
    /// hardware state of any other root.
    ///
    /// # Caller obligations
    ///
    /// For the whole transaction the caller must:
    ///
    /// - be the only software writer of this page table and of the covered
    ///   hierarchy, and own every frame reachable through the covered entries: the
    ///   hierarchy under the request must be a tree that no other root shares,
    ///   including entries shared by `share_root_entries_from`, because the walk
    ///   holds one writer handle per visited frame and does not deduplicate
    ///   frames;
    /// - prove that every covered leaf is exclusively this caller's: no other
    ///   vCPU, host path or agent may use the extent through any alias, and the
    ///   caller's lock must already exclude writers that could repopulate a leaf
    ///   during the call;
    /// - exclude every CPU and DMA agent from *using* the extent from the clear
    ///   step until the invalidation is confirmed in the caller's domain, and keep
    ///   the page-table frames themselves, through every alias, out of the revoked
    ///   range;
    /// - treat `Unconfirmed` as permanent: the affected physical memory may never
    ///   be resumed, restored or returned to an allocator, because a failed
    ///   pre-make flush can leave a stale translation live on a CPU that never
    ///   acknowledged it.
    ///
    /// # Safety
    ///
    /// The caller must satisfy the obligations above: exclusively own the covered
    /// leaves and their hierarchy, and be the only writer of the covered
    /// descriptors. From the clear step until the flush returns, the extent may be
    /// untranslated on any CPU, so no access through it may be relied on during
    /// the call.
    pub unsafe fn revoke_whole_leaves(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        scratch: &mut LeafReplacementScratch<T>,
        before_break: impl FnOnce(),
    ) -> Result<RevokedLeafExtent<T>, LeafReplacementError> {
        let mut scratch = LeafScratchGuard::new(scratch);
        let range = whole_leaf_range::<T>(start_vaddr, start_paddr, size)
            .map_err(LeafReplacementError::NotStarted)?;
        self.begin_whole_leaf_break(
            &range,
            &mut scratch,
            LeafEdit::Revoke,
            before_break,
            "revoke_whole_leaves",
        )?;
        // Read the captured count before the scratch is reused: it is the only
        // place the per-leaf decomposition exists and it is not retained.
        let leaves = scratch.len();
        Ok(RevokedLeafExtent {
            root_paddr: self.root_paddr(),
            vaddr: start_vaddr,
            paddr: start_paddr,
            size,
            leaves,
            _marker: PhantomData,
        })
    }
}

/// Observation of one completed whole-leaf withdrawal.
///
/// [`PageTableRef::revoke_whole_leaves`] returns this only after every covered
/// descriptor was cleared and the metadata's pre-make invalidation completed. It
/// names the root that was mutated, the virtual range that no longer translates
/// and the physical extent whose translations were withdrawn; the leaf count
/// records how the request was decomposed.
///
/// The value owns no memory and hands out no descriptor handle: the mapped data
/// frames, every page-table frame and every byte of the hierarchy remain with
/// their owners. Reusing or freeing the named extent therefore still requires
/// the caller's own quiescence and shootdown proof, including when using
/// [`PageTableRef::restore_whole_leaves`].
///
/// It describes the page table only while the same owner keeps this root
/// identity, keeps the hierarchy exclusive and does not remap the extent through
/// this or any other root. The root address is metadata about where the
/// withdrawal happened; it is not a capability, an ownership token or a handle
/// that may be reused later, and no state is revalidated when this value is read.
pub struct RevokedLeafExtent<T: TableMeta> {
    root_paddr: PhysAddr,
    vaddr: VirtAddr,
    paddr: PhysAddr,
    size: usize,
    leaves: usize,
    _marker: PhantomData<T>,
}

impl<T: TableMeta> RevokedLeafExtent<T> {
    /// Returns the physical root whose descriptors were cleared.
    pub const fn root_paddr(&self) -> PhysAddr {
        self.root_paddr
    }

    /// Returns the first virtual address that no longer translates.
    pub const fn vaddr(&self) -> VirtAddr {
        self.vaddr
    }

    /// Returns the first physical address of the withdrawn extent.
    pub const fn paddr(&self) -> PhysAddr {
        self.paddr
    }

    /// Returns the number of bytes withdrawn, starting at [`Self::paddr`].
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Returns how many live leaves represented the withdrawn extent.
    pub const fn leaf_count(&self) -> usize {
        self.leaves
    }
}

impl<T: TableMeta> core::fmt::Debug for RevokedLeafExtent<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RevokedLeafExtent")
            .field("root_paddr", &self.root_paddr)
            .field("vaddr", &self.vaddr)
            .field("paddr", &self.paddr)
            .field("size", &self.size)
            .field("leaves", &self.leaves)
            .finish_non_exhaustive()
    }
}
