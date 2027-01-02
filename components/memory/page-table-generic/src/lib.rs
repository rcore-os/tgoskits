//! Generic page-table construction, mapping, walking, and teardown support.
//!
//! Architecture crates supply a [`TableMeta`] describing page size, index
//! widths, and PTE representation, plus a [`FrameAllocator`]. This crate then
//! provides allocation-aware mapping, huge-page splitting, deferred table
//! reclamation, and non-owning [`PageTableRef`] views without exposing
//! architecture-specific descriptor layouts.

#![no_std]

extern crate alloc;

use core::fmt::Debug;

mod def;
/// Page-table frame allocation, traversal, protection, and reclamation
/// primitives.
pub mod frame;
mod map;
mod table;
mod unmap;
mod walk;

pub use def::*;
pub use frame::{DetachedPageTableFrame, Frame};
pub use map::*;
pub use table::*;
pub use walk::*;

/// Result type used by page-table operations.
pub type PagingResult<T = ()> = Result<T, PagingError>;

/// The opaque leaf-entry configuration used by a page-table metadata type.
pub type PteConfigOf<T> = <<T as TableMeta>::P as PageTableEntry>::PteConfig;

/// Failure of a whole-leaf descriptor transaction.
///
/// [`PageTableRef::replace_whole_leaf_attributes`], [`PageTableRef::revoke_whole_leaves`]
/// and [`PageTableRef::restore_whole_leaves`] report through this type. The variants
/// differ in whether the page table still describes the original mapping, so a
/// caller must never treat them interchangeably.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LeafReplacementError {
    /// The transaction was rejected before any descriptor changed.
    ///
    /// Every leaf, page-table frame and cached translation still describes the
    /// original mapping, so the caller may release its reservation and retry.
    #[error("whole-leaf transaction rejected without changing a descriptor: {0}")]
    NotStarted(
        /// Failure that stopped the transaction before any descriptor changed:
        /// an address width the metadata cannot form, a range the live leaves do
        /// not cover exactly, an exhausted scratch reservation, or a rejected
        /// architecture preflight.
        PagingError,
    ),
    /// The original mapping was broken and the outcome is not confirmed.
    ///
    /// A pre-make invalidation or the publication step failed after the old
    /// leaves had been cleared. The caller must retire the affected physical
    /// memory permanently: neither the old nor any new translation may be used,
    /// the old leaves must not be restored, and the physical frames must not be
    /// returned to an allocator. A revocation reports this variant when the
    /// descriptors are already withdrawn but the hardware range could not be
    /// invalidated in the required flush domain. Neither transaction offers a
    /// retry or restore path: only the caller's own stop/reset of the affected
    /// users and a fresh mapping decision can establish a new mapping.
    #[error("whole-leaf transaction cannot be confirmed: {0}")]
    Unconfirmed(
        /// Invalidation failure observed after the old leaves had already been
        /// cleared.
        PagingError,
    ),
}

/// One leaf captured by a whole-leaf descriptor transaction.
struct LeafReplacementSlot<T: TableMeta> {
    /// Writer handle to a live leaf descriptor inside a page-table frame.
    leaf: core::ptr::NonNull<T::P>,
    /// Descriptor installed after the old leaf has been cleared.
    ///
    /// `None` captures a leaf that a transaction withdraws instead of
    /// replacing, so the descriptor stays cleared after the break.
    replacement: Option<T::P>,
}

/// Caller-owned storage for a whole-leaf descriptor transaction.
///
/// A whole-leaf replacement or revocation runs while the caller holds the
/// page-table lock (with interrupts masked on the platforms that require it),
/// so it must not allocate. This buffer is the only storage the transaction
/// needs: capacity is reserved through [`Self::try_reserve`] before the call,
/// and the transaction refuses to grow it, so an exhausted reservation fails
/// the operation before any descriptor changes instead of allocating inside the
/// critical section.
///
/// The buffer stores raw writer handles to leaf descriptors owned by a page
/// table. A transaction installs a scope guard that empties the buffer when the
/// transaction is entered and whenever it leaves, including an unwind from the
/// caller's own callback; the guard allocates nothing, dereferences no captured
/// handle and suppresses no panic. A buffer that is not inside a transaction
/// therefore never carries a handle, which is what lets its owner move it between
/// lock phases, and one scratch value can be reused for other ranges or tables.
pub struct LeafReplacementScratch<T: TableMeta> {
    slots: alloc::vec::Vec<LeafReplacementSlot<T>>,
}

impl<T: TableMeta> LeafReplacementScratch<T> {
    /// Creates an empty reservation with no capacity.
    pub const fn new() -> Self {
        Self {
            slots: alloc::vec::Vec::new(),
        }
    }

    /// Reserves room for `additional` more leaves, in `Vec::try_reserve`
    /// semantics: after a successful call `capacity() >= len() + additional`.
    ///
    /// This is the only allocating method. A caller that cannot yet observe
    /// the live leaf layout reserves `size / T::PAGE_SIZE` slots, which covers
    /// every possible leaf decomposition of a base-page-aligned range. The
    /// reservation must happen before the page table is locked; failing to
    /// reserve enough makes the replacement fail with
    /// [`PagingError::NoMemory`] before touching a descriptor.
    pub fn try_reserve(&mut self, additional: usize) -> PagingResult {
        self.slots
            .try_reserve(additional)
            .map_err(|_| PagingError::NoMemory)
    }

    /// Returns how many leaves the reservation can hold.
    pub fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    /// Returns how many leaves are currently captured.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Returns whether no leaf is currently captured.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Drops every captured leaf while keeping the reserved capacity.
    pub(crate) fn reset(&mut self) {
        self.slots.clear();
    }

    /// Records one leaf without ever growing the buffer.
    ///
    /// Returns `false` when the caller's reservation is exhausted; the caller
    /// aborts the transaction before any descriptor is modified.
    pub(crate) fn try_push(
        &mut self,
        leaf: core::ptr::NonNull<T::P>,
        replacement: Option<T::P>,
    ) -> bool {
        if self.slots.len() == self.slots.capacity() {
            return false;
        }
        self.slots.push(LeafReplacementSlot { leaf, replacement });
        true
    }

    /// Iterates the captured leaves in the order the walk collected them.
    pub(crate) fn slots(
        &self,
    ) -> impl Iterator<Item = (core::ptr::NonNull<T::P>, Option<T::P>)> + '_ {
        self.slots.iter().map(|slot| (slot.leaf, slot.replacement))
    }
}

impl<T: TableMeta> Default for LeafReplacementScratch<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Allocator and address-translation provider for page-table frames.
pub trait FrameAllocator: Clone + Sync + Send + 'static {
    /// Allocates and returns one page-table frame, or `None` if memory is
    /// exhausted.
    fn alloc_frame(&self) -> Option<PhysAddr>;

    /// Releases one page-table frame previously returned by this allocator.
    fn dealloc_frame(&self, frame: PhysAddr);

    /// Converts a physical frame address into a writable virtual pointer.
    ///
    /// The returned mapping must cover at least one page-table frame.
    fn phys_to_virt(&self, paddr: PhysAddr) -> *mut u8;

    /// Allocates `frames` consecutive frames aligned to at least `align` bytes.
    ///
    /// The default implementation supports only single-frame requests and
    /// returns `None` for larger requests.
    fn alloc_frames(&self, frames: usize, _align: usize) -> Option<PhysAddr> {
        if frames == 1 {
            self.alloc_frame()
        } else {
            None
        }
    }

    /// Releases `frames` consecutive frames beginning at `start`, using
    /// `frame_size` as the stride between frame addresses in bytes.
    ///
    /// The default implementation releases each frame individually and stops
    /// before any address arithmetic that would overflow.
    fn dealloc_frames(&self, start: PhysAddr, frames: usize, frame_size: usize) {
        if frames == 1 {
            self.dealloc_frame(start);
            return;
        }
        // A malformed frame count/stride must never wrap back into a live
        // allocation.  Allocator implementations cannot return an error from
        // this legacy hook, so stop before the first unrepresentable address;
        // callers using the fallible detached-frame API get the full checked
        // range validation before reaching this path.
        for i in 0..frames {
            let Some(offset) = i.checked_mul(frame_size) else {
                break;
            };
            let Some(address) = start.as_usize().checked_add(offset) else {
                break;
            };
            self.dealloc_frame(PhysAddr::from_usize(address));
        }
    }
}

/// Completes the metadata's own range invalidation for a whole-leaf transaction.
///
/// A single base page is invalidated by address and a wider request by the
/// metadata-wide flush: the scope the whole-leaf transaction has always used.
/// The pre-make and publication defaults share this implementation while keeping
/// separate contracts and separate failure meanings.
fn complete_range_invalidation<T: TableMeta>(vaddr: VirtAddr, page_size: usize) {
    if page_size > T::PAGE_SIZE {
        T::flush(None);
    } else {
        T::flush_leaf_batch(core::slice::from_ref(&vaddr));
    }
}

bitflags::bitflags! {
    /// Runtime stage-1 mapping permissions and memory attributes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct MappingFlags: usize {
        /// The memory is readable.
        const READ = 1 << 0;
        /// The memory is writable.
        const WRITE = 1 << 1;
        /// The memory is executable.
        const EXECUTE = 1 << 2;
        /// The memory is accessible from a lower-privileged context.
        const USER = 1 << 3;
        /// The memory is device memory.
        const DEVICE = 1 << 4;
        /// The memory is uncached.
        const UNCACHED = 1 << 5;
    }
}

/// Architecture-specific page-table geometry and TLB cooperation contract.
pub trait TableMeta: Sync + Send + Clone + Copy + 'static {
    /// Page-table entry representation used at every level.
    type P: PageTableEntry;

    /// 页面大小（支持4KB、16KB、64KB等）
    const PAGE_SIZE: usize;

    /// Index widths for tables with compile-time geometry, from root to leaf.
    ///
    /// Link-time providers must implement [`Self::level_bits`] instead.
    const LEVEL_BITS: &[usize] = panic!("page-table geometry is supplied by the linked backend");

    /// Highest block level for tables with compile-time geometry.
    ///
    /// Link-time providers must implement [`Self::max_block_level`] instead.
    const MAX_BLOCK_LEVEL: usize = panic!("block geometry is supplied by the linked backend");

    /// Whether addresses must fit the address width described by the levels.
    const STRICT_ADDRESS_WIDTH: bool = false;

    /// Returns index widths from root to leaf.
    fn level_bits() -> &'static [usize] {
        Self::LEVEL_BITS
    }

    /// Returns the highest level that accepts a block descriptor.
    fn max_block_level() -> usize {
        Self::MAX_BLOCK_LEVEL
    }

    /// Reports whether the walker must reject addresses outside the geometry.
    fn strict_address_width() -> bool {
        Self::STRICT_ADDRESS_WIDTH
    }

    /// Converts an address reconstructed from page-table indexes into the
    /// architecture's virtual-address representation.
    fn canonicalize_vaddr(vaddr: VirtAddr) -> VirtAddr {
        vaddr
    }

    /// 刷新TLB
    fn flush(vaddr: Option<VirtAddr>);

    /// Completes invalidation for changed mapping/table descriptors in this
    /// metadata implementation's flush domain.
    ///
    /// Implementors supply the descriptor-publication and completion barriers
    /// required by their architecture. The default preserves the scope of
    /// `flush(Some(address))`; a local flush does not confirm remote CPUs.
    /// Immediate table-frame reclamation therefore requires exclusive hardware
    /// use of the table or an implementation covering every active user. Shared
    /// stage-1 tables must use deferred reclamation and an external shootdown.
    fn flush_batch(vaddrs: &[VirtAddr]) {
        for &vaddr in vaddrs {
            Self::flush(Some(vaddr));
        }
    }

    /// Completes invalidation after changes confined to leaf descriptors.
    ///
    /// No parent entry may have been linked or detached in this batch. The
    /// default retains the invalidation scope of [`Self::flush_batch`].
    fn flush_leaf_batch(vaddrs: &[VirtAddr]) {
        Self::flush_batch(vaddrs);
    }

    /// Completes invalidation after changes confined to leaf descriptors that
    /// never placed bytes into the instruction stream.
    ///
    /// Data mappings never contribute instructions, so this path skips any
    /// cross-modifying-code serialization; the invalidation scope itself is
    /// unchanged from [`Self::flush_leaf_batch`].
    fn flush_leaf_batch_data(vaddrs: &[VirtAddr]) {
        Self::flush_leaf_batch(vaddrs);
    }

    /// Serializes instruction fetch after modified bytes may have entered the
    /// instruction stream.
    ///
    /// Called once per operation, after the data-side invalidation, when the
    /// old or the new permissions are executable. Architectures with a
    /// coherent instruction cache need no work; the default is a no-op.
    fn serialize_instruction_fetch() {}

    /// Completes invalidation after clearing an old descriptor, before its
    /// replacement is installed or a withdrawal is reported as complete.
    ///
    /// The implementation must satisfy its architecture's pre-make ordering
    /// in the required flush domain before this call returns. An error means the
    /// invalidation is not complete and must never be treated as one; what the
    /// caller may still do with the cleared descriptor or its physical owner
    /// belongs to each operation's own contract, not to this hook: a whole-leaf
    /// replacement leaves the extent invalid and unconfirmed, while a single-leaf
    /// path may restore its original descriptor and report a recoverable error.
    /// The default preserves the metadata's local flush domain. Reclaiming the
    /// old physical owner still requires separate shootdown confirmation.
    fn flush_before_make(vaddr: VirtAddr, page_size: usize) -> PagingResult {
        complete_range_invalidation::<Self>(vaddr, page_size);
        Ok(())
    }

    /// Completes publication of the replacement leaves of one whole-leaf
    /// replacement transaction.
    ///
    /// Runs once per transaction with the whole request range, after every
    /// replacement descriptor was written and after
    /// [`Self::flush_before_make`] completed for the same range. The
    /// implementation must make the new descriptors observable in the domain it
    /// claims and return an error when it cannot confirm that. A returned error
    /// makes the transaction unconfirmed: the new descriptors are already
    /// installed, so they cannot be withdrawn, and the affected memory must be
    /// retired.
    ///
    /// This is a publication hook, not a second pre-make hook: it does not
    /// replace the ordering [`Self::flush_before_make`] provides and must not be
    /// used for it. The provided default completes the same local invalidation
    /// scope the metadata already uses for a single leaf or a wider range, which
    /// keeps a metadata that does not distinguish the two phases behaving as
    /// before. Metadata whose pre-make domain is wider than its local flush —
    /// for example an implementation that validates and uses an inner-shareable
    /// stage-1 domain — must override this hook with the same domain, otherwise
    /// publication only completes locally.
    fn flush_after_make(vaddr: VirtAddr, page_size: usize) -> PagingResult {
        complete_range_invalidation::<Self>(vaddr, page_size);
        Ok(())
    }

    /// Checks that the required pre-make invalidation domain is available.
    ///
    /// This runs before clearing the old descriptor, so an unsupported
    /// platform can return an error without changing the mapping. Once it
    /// succeeds, [`Self::flush_before_make`] still must return success before
    /// the replacement becomes valid.
    fn prepare_break_before_make() -> PagingResult {
        Ok(())
    }

    /// Completes publication of a replacement leaf after break-before-make.
    ///
    /// The old leaf must already have been cleared and invalidated through
    /// [`Self::flush_before_make`] before the new descriptor was written.
    /// Architectures that can cache a translation fault still need to
    /// invalidate that cached result after the write.
    fn complete_replaced_leaf(vaddr: VirtAddr) {
        Self::flush_leaf_batch(core::slice::from_ref(&vaddr));
    }

    /// Completes publication of a newly installed descriptor.
    ///
    /// The caller has excluded concurrent software mutation. For a replacement,
    /// [`Self::flush_before_make`] has completed the required pre-make ordering;
    /// this hook then publishes the new descriptor. Architectures that can
    /// retain an invalid translation must also invalidate it after the write.
    /// This does not confirm remote revocation or permit owner reclamation;
    /// those still require the caller's shootdown. `config` describes the
    /// published bytes so an implementation can skip instruction-fetch
    /// serialization for mappings that can never enter the instruction
    /// stream: cross-modifying code only matters for executable bytes. The
    /// default retains the metadata's batch invalidation scope.
    fn publish_new_mapping(vaddr: VirtAddr, config: PteConfigOf<Self>) {
        let _ = config;
        Self::flush_batch(core::slice::from_ref(&vaddr));
    }
}

/// One encoded page-table descriptor.
pub trait PageTableEntry: Debug + Sync + Send + Clone + Copy + Sized + 'static {
    /// Configuration understood by this concrete PTE format.
    type PteConfig: Copy;

    /// Creates a leaf or block entry.
    fn new_page(paddr: PhysAddr, config: Self::PteConfig, is_huge: bool) -> Self;

    /// Creates an entry that points to a child page-table frame.
    fn new_table(paddr: PhysAddr) -> Self;

    /// Returns the physical address encoded by this entry.
    ///
    /// `is_dir` lets formats with level-dependent layouts decode the address
    /// without exposing those layout rules to the generic walker.
    fn paddr(&self, is_dir: bool) -> PhysAddr;

    /// Whether replacing this leaf needs the old descriptor cleared and
    /// invalidated before the new descriptor is installed.
    ///
    /// Physical replacement requires this ordering by default. A descriptor
    /// format may also require it for changes to memory type, shareability,
    /// or translation scope even when the physical address stays the same.
    fn requires_break_before_make(&self, replacement: &Self, is_dir: bool) -> bool {
        self.paddr(is_dir) != replacement.paddr(is_dir)
    }

    /// Decodes the owner-defined leaf configuration.
    fn config(&self, is_dir: bool) -> Self::PteConfig;

    /// Whether `config` can place bytes into the instruction stream.
    ///
    /// A permission change only needs cross-modifying-code serialization when
    /// the old or the new configuration is executable. The default is
    /// conservative `true`; formats that carry an execute permission override
    /// it.
    fn config_is_executable(_config: &Self::PteConfig) -> bool {
        true
    }

    /// Returns whether this entry participates in address translation.
    ///
    /// Implementations must recognize both leaf mappings and child-table entries.
    fn present(&self) -> bool;

    /// Returns whether this entry is a block mapping at the current level.
    ///
    /// CPU page-table formats should preserve this structural answer for a
    /// retained non-present block. Formats that encode an empty-permission
    /// block as zero may return `false`; typed split then reports `NotMapped`.
    fn huge(&self, is_dir: bool) -> bool;

    /// Returns whether this entry contains no descriptor state at all.
    ///
    /// This is distinct from [`Self::present`]: a non-present leaf may retain its
    /// physical address so that a later protection change can activate it.
    fn unused(&self) -> bool;

    /// Clears all descriptor state from this entry.
    fn clear(&mut self);
}

/// Object-safe page-table operations for code that cannot name the concrete
/// metadata and allocator types.
pub trait PageTableOp: Send + 'static {
    /// Architecture-defined leaf configuration used by this table.
    type PteConfig: Copy;

    /// Returns the physical address of the page-table root.
    fn addr(&self) -> PhysAddr;
    /// Maps the range described by `config`.
    fn map(&mut self, config: &MapConfig<Self::PteConfig>) -> PagingResult;
    /// Removes mappings for `[virt_start, virt_start + size)`.
    fn unmap(&mut self, virt_start: VirtAddr, size: usize) -> Result<(), PagingError>;
}

impl<T: TableMeta, A: FrameAllocator> PageTableOp for PageTable<T, A> {
    type PteConfig = PteConfigOf<T>;

    fn addr(&self) -> PhysAddr {
        self.root_paddr()
    }

    fn map(&mut self, config: &MapConfig<Self::PteConfig>) -> PagingResult {
        PageTableRef::map(self, config)
    }

    fn unmap(&mut self, virt_start: VirtAddr, size: usize) -> PagingResult {
        PageTableRef::unmap(self, virt_start, size)
    }
}

impl<T: TableMeta, A: FrameAllocator> PageTableOp for PageTableRef<T, A> {
    type PteConfig = PteConfigOf<T>;

    fn addr(&self) -> PhysAddr {
        self.root_paddr()
    }

    fn map(&mut self, config: &MapConfig<Self::PteConfig>) -> PagingResult {
        self.map(config)
    }

    fn unmap(&mut self, virt_start: VirtAddr, size: usize) -> Result<(), PagingError> {
        self.unmap(virt_start, size)
    }
}
