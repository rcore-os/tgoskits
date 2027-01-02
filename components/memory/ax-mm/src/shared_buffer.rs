//! Page storage shared by a kernel consumer, its page tables and device
//! attachments.
//!
//! The owner keeps one page run, initializes it once and then publishes only
//! address descriptors, the cache attributes that run really carries and one
//! access gate. It offers no `&[u8]`, no `&mut [u8]` and no cache maintenance of
//! its own, because after construction other agents may write the same bytes and
//! a safe Rust slice would no longer describe the storage.
//!
//! Two closed kinds of storage are served, and the owner invents no third one:
//!
//! * the ordinary write-back frames of the kernel allocator, reported as
//!   [`CpuMemoryType::WriteBack`];
//! * one run that a [`NonCacheableAllocation`] already converted to Normal
//!   non-cacheable direct-map leaves, reported as
//!   [`CpuMemoryType::NonCacheable`].
//!
//! The kind is decided at construction and never changes afterwards: no caller
//! flag, no later call and no second alias can alter what every alias of the run
//! carries. A consumer therefore takes the attributes it has to map and to
//! synchronize with from [`SharedBuffer::cpu_memory_type`] instead of declaring
//! them, and a buffer whose kind it cannot use refuses that buffer rather than
//! retyping it.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{alloc::Layout, num::NonZeroUsize};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, global_allocator};
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K};
use ax_plat::mem::{DCacheOp, dcache_range};
use ax_sync::RawSpinLock;
use axklib::dma::DirectPagePlan;
use dma_api::{
    ByteRange, CpuAccessModel, CpuMemoryType, DeviceDma, DmaAccessError, DmaCoherency,
    DmaCpuAccess, DmaDirection, DmaDomainId, DmaError, DmaMapping, DmaMappingBacking,
    DmaMemoryAccess, DmaPhysAddr, DmaPhysRun, DmaSegment, SharedBinding, SharedPages,
};

use crate::{MmError, MmResult, NonCacheableAllocation};

/// The storage one shared buffer owns, in one of the two supported kinds.
///
/// The enum is private and closed: a consumer can neither add a kind nor choose
/// the attributes of the kind it receives.
enum Backing {
    /// Whole pages of the kernel allocator that the kernel direct map and every
    /// later cacheable alias reach as write-back memory.
    WriteBack(OwnedPages),
    /// One contiguous run whose direct-map leaves a [`NonCacheableAllocation`]
    /// already converted.
    NonCacheable {
        /// The run this owner publishes, copied out of the allocation once so
        /// that every inspection of the mapping stays lock- and allocation-free.
        segment: PageSegment,
        /// The real owner of the converted leaves.
        ///
        /// The lock carries no bookkeeping and is never acquired while the buffer
        /// is shared. It exists because the allocation's release metadata holds
        /// page-table writer handles and is therefore `Send` but not `Sync`, while
        /// a shared buffer has to be reachable from several CPUs. Moving the owner
        /// behind a lock states exactly that: one owner may be moved between CPUs,
        /// but it is never shared while it is mutated. Only the consuming
        /// [`SharedBuffer::release_after_retirement`] takes it out again, so no
        /// cache restoration can run through a reference count.
        owner: RawSpinLock<NonCacheableAllocation>,
    },
}

/// Move-only owner of the storage behind a shared buffer.
///
/// Keep this owner alive while any address it published is still reachable: page
/// table entries, mappings, TLB entries, device attachments and hardware
/// operations outlive the call that created them. Dropping it returns write-back
/// pages to the allocator that handed them out, and quarantines a converted run:
/// the non-cacheable owner cannot prove that every access stopped, so it keeps its
/// pages and their attributes instead of restoring them behind the caller's back.
/// [`SharedBuffer::release_after_retirement`] is the only path that gives a
/// converted run back.
///
/// Two lengths describe the storage, and they differ:
///
/// * the logical length reported by `len()` is the byte range an ABI publishes to
///   peers and the only range that carries defined data. It may shorten the
///   mapping.
/// * the mapped length reported by `mapped_len()` is the whole page-aligned
///   mapping a consumer installs, one base page per requested page.
///
/// A shorter logical length does not make the remaining bytes unreachable from the
/// CPU: a mapping of these pages still covers the in-page tail after `len()`, which
/// is why the whole requested run is initialized as zeroed pages rather than only
/// the published prefix. Only the rounded padding of the last allocator block, or
/// of a larger converted owner around a non-cacheable run, stays outside both
/// lengths, so no mapping ever describes it.
///
/// # Contract
///
/// The descriptors returned by `segments()` and `contiguous_segment()` are raw
/// addresses, not borrows. A consumer that installs them in a page table, hands
/// them to a device or exposes them to userspace must keep this owner alive. Such
/// a hand-off never becomes an exclusive Rust borrow of the bytes, and
/// `access_gate()` excludes only the agents that use it: a CPU alias that does not
/// participate in the gate, a userspace mapping for example, can still write these
/// pages at any time. Raw CPU operations therefore have to tolerate concurrent
/// writers, and the gate is no justification for forming an ordinary Rust
/// reference, slice or other value whose validity depends on exclusive access.
#[must_use = "dropping the owner releases or quarantines the shared pages"]
pub struct SharedBuffer {
    backing: Backing,
    len: NonZeroUsize,
    access: Arc<DmaMemoryAccess>,
}

impl SharedBuffer {
    /// Allocates zeroed storage that can be bound to `dma` without remapping it.
    ///
    /// Direct devices use the verified windows to plan physical page requests.
    /// Translated devices allocate under their backend's physical encoding limit;
    /// the backend still chooses and validates the device addresses at binding.
    pub fn allocate_for_device(
        dma: &DeviceDma,
        size: NonZeroUsize,
        memory_type: CpuMemoryType,
    ) -> MmResult<Self> {
        match dma.info().domain() {
            DmaDomainId::Direct => {
                let (windows, constraints) = dma
                    .direct_placement(size)
                    .map_err(|_| MmError::Unsupported)?;
                let layout = Layout::from_size_align(size.get(), PAGE_SIZE_4K)
                    .map_err(|_| MmError::InvalidInput("shared DMA allocation layout"))?;
                let plan = DirectPagePlan::new(windows, constraints, layout)
                    .map_err(|_| MmError::InvalidInput("shared DMA placement constraints"))?;
                ax_alloc::allocate_from_candidates(
                    || plan.page_requests(),
                    |request| match Self::allocate(request, size, memory_type) {
                        Ok(buffer) => Some(Ok(buffer)),
                        Err(MmError::NoMemory) => None,
                        Err(error) => Some(Err(error)),
                    },
                )
                .unwrap_or(Err(MmError::NoMemory))
            }
            DmaDomainId::Translated(_) => {
                let limit = dma.shared_phys_limit().ok_or(MmError::Unsupported)?;
                let end = usize::try_from(limit)
                    .ok()
                    .and_then(|last| last.checked_add(1))
                    .unwrap_or(usize::MAX);
                let page_count = size
                    .get()
                    .checked_add(PAGE_SIZE_4K - 1)
                    .and_then(|bytes| NonZeroUsize::new(bytes / PAGE_SIZE_4K))
                    .ok_or(MmError::InvalidInput("shared DMA allocation size"))?;
                let request = PageRequest::contiguous(page_count, ax_alloc::UsageKind::Dma).within(
                    ax_memory_addr::PhysAddrRange::new(
                        ax_memory_addr::PhysAddr::from_usize(0),
                        ax_memory_addr::PhysAddr::from_usize(end),
                    ),
                );
                Self::allocate(request, size, memory_type)
            }
        }
    }

    /// Allocate fresh storage and zero the complete page range before publication.
    /// The requested memory type is binding, including when NC is unavailable.
    pub fn allocate(
        request: PageRequest,
        len: NonZeroUsize,
        memory_type: CpuMemoryType,
    ) -> MmResult<Self> {
        match memory_type {
            CpuMemoryType::WriteBack => {
                let owner = global_allocator()
                    .allocate_pages(request)
                    .map_err(crate::error::map_alloc_error)?;
                // SAFETY: no address has escaped the fresh WB allocation.
                unsafe { Self::from_fresh_pages(owner, len) }
            }
            CpuMemoryType::NonCacheable => {
                let owner = crate::allocate_non_cacheable(request)?;
                // SAFETY: the provider owns the exclusive converted run. No
                // mapping, attachment or CPU access has been published yet.
                unsafe { Self::from_non_cacheable(owner, len) }
            }
        }
    }

    /// Takes over a fresh page allocation as the storage of one shared buffer.
    ///
    /// `len` is the logical byte length published to peers. It may be shorter
    /// than the allocation and must not describe more bytes than the request
    /// owns.
    ///
    /// The whole requested page run is zeroed here, before any address leaves
    /// this owner, so a later mapping of these pages cannot expose another
    /// object's bytes. That includes the in-page tail a mapping can still reach
    /// after `len`: it does not widen the logical range a device or an ABI peer
    /// may use, and it never reaches the rounded padding of the last allocator
    /// block, because the kept descriptors end exactly at the requested page
    /// count.
    ///
    /// # Errors
    ///
    /// [`MmError::InvalidInput`] reports a page count whose byte size overflows
    /// or a logical length larger than the pages this allocation owns.
    /// [`MmError::BadState`] reports allocator descriptors that do not describe
    /// exactly those pages: an unaligned start, a range end that overflows, or
    /// a truncated or padded run. [`MmError::NoMemory`] reports a failed gate
    /// allocation. A rejected buffer leaves the allocation with its owner, whose
    /// destructor returns the pages.
    ///
    /// # Safety
    ///
    /// The caller must guarantee both of the following.
    ///
    /// * The allocation has not been published to any other agent through a
    ///   page table, a device mapping or another consumer of its addresses.
    ///   [`OwnedPages`] cannot check this, because publishing a [`PageSegment`]
    ///   ends that exclusivity without telling the owner. Taking over pages that
    ///   are already published would let the initialization below race the
    ///   existing writer, and nothing can restore freshness afterwards.
    /// * These pages are ordinary write-back memory that every CPU alias,
    ///   including the kernel direct map and any second-level mapping that
    ///   exists right now, already maps with the canonical write-back
    ///   attributes. This owner publishes `CpuMemoryType::WriteBack` for them
    ///   and can neither inspect nor change an existing mapping, so pages that
    ///   are mapped differently, or not mapped yet, would make that report
    ///   false.
    ///
    /// A non-cacheable shared buffer needs [`Self::from_non_cacheable`], which
    /// states its own obligations about every alias of its storage.
    pub unsafe fn from_fresh_pages(mut pages: OwnedPages, len: NonZeroUsize) -> MmResult<Self> {
        // A request whose page count does not fit in bytes cannot be described,
        // so refuse it before deriving any address from it.
        let capacity = pages
            .requested_pages()
            .checked_mul(PAGE_SIZE_4K)
            .ok_or(MmError::InvalidInput("shared buffer page count"))?;
        // The logical length decides how much of the mapping peers may read,
        // so it may shorten the storage but never reach past the owned pages.
        if len.get() > capacity {
            return Err(MmError::InvalidInput("shared buffer logical length"));
        }
        // Walk the allocator's own descriptors instead of trusting the request:
        // an unaligned start or an end that wraps would make a consumer map
        // memory this owner does not hold.
        let mut covered = 0usize;
        for segment in pages.segments() {
            let bytes = segment_bytes(segment)?;
            covered = covered
                .checked_add(bytes)
                .ok_or(MmError::BadState("shared buffer segment coverage"))?;
        }
        // The owned runs are cut at the remaining requested pages, so they cannot
        // overlap; comparing their sum with the requested size proves they end
        // exactly there, which also keeps the rounded padding of the last block
        // undescribed.
        if covered != capacity {
            return Err(MmError::BadState("shared buffer segment coverage"));
        }
        // The gate must exist before any address leaves this owner. Allocating
        // it before the initialization only avoids zeroing pages that a failed
        // allocation returns immediately.
        let access = Arc::try_new(DmaMemoryAccess::default()).map_err(|_| MmError::NoMemory)?;
        // No other writer can reach these pages yet, per the caller's guarantee,
        // so this initialization cannot race one and runs before any address is
        // published.
        pages.zero();
        Ok(Self {
            backing: Backing::WriteBack(pages),
            len,
            access,
        })
    }

    /// Takes over one already converted non-cacheable run as the storage of one
    /// shared buffer.
    ///
    /// `len` is the logical byte length published to peers. It may shorten the
    /// run, because a mapping of these pages still covers the in-page tail after
    /// it, but it never describes more bytes than the run holds.
    ///
    /// Every page a consumer can map is zeroed here, before any address leaves
    /// this owner, so a later mapping cannot expose another object's bytes. That is
    /// the whole run and not only the prefix `len()` reports: the bytes after
    /// `len()` are reachable through a mapping even though no ABI peer may use
    /// them. The run ends exactly at the requested pages, so this owner never
    /// writes the padding of a larger converted owner that may surround it.
    ///
    /// A refused call restores the run through its own allocation before
    /// returning: the contract below is stronger than what
    /// [`NonCacheableAllocation::release`] needs, so the pages are neither
    /// discarded nor left behind silently, and whatever that restore reports is
    /// what the caller gets back.
    ///
    /// # Errors
    ///
    /// [`MmError::InvalidInput`] reports a logical length larger than the run
    /// holds. [`MmError::BadState`] reports a run whose byte size overflows, whose
    /// addresses are not page aligned, whose range is not representable, whose
    /// kernel address is null or whose span no single writable region can hold.
    /// [`MmError::NoMemory`] reports a failed gate allocation.
    ///
    /// A restore failure is preferred over the admission failure that triggered
    /// it, because a run that could not be restored may still be non-cacheable or
    /// partly converted, and that is the fact the caller has to act on. The
    /// admission failure is logged next to it. This includes the
    /// [`MmError::BadState`] of a run leased from an extent whose record is gone,
    /// which the allocation reports without a log of its own, so no refusal is
    /// reported by a log alone.
    ///
    /// # Safety
    ///
    /// The caller must guarantee all of the following.
    ///
    /// * The allocation is fresh and exclusive: since the attribute switch, no
    ///   page table, device mapping, kernel alias such as an `iomap_*` result,
    ///   userspace mapping, second-level alias or other consumer has received its
    ///   addresses, so the initialization below cannot race an existing writer.
    ///   [`NonCacheableAllocation`] cannot check this, because handing out a
    ///   [`PageSegment`] ends that exclusivity without telling the allocation.
    /// * Every alias that can be created from now on inherits the attributes the
    ///   run already carries. This owner neither retypes the run nor allocates a
    ///   second one: it reports [`CpuMemoryType::NonCacheable`] and every mapping
    ///   of these bytes has to be created non-cacheable. A write-back alias would
    ///   put cache lines back over memory a device and the CPU share uncached,
    ///   which no later maintenance could reconcile.
    /// * The run stays non-cacheable as long as any of its addresses is
    ///   reachable. Only [`Self::release_after_retirement`] gives it back, and
    ///   dropping the allocation keeps it non-cacheable instead of restoring it.
    pub unsafe fn from_non_cacheable(
        owner: NonCacheableAllocation,
        len: NonZeroUsize,
    ) -> MmResult<Self> {
        let segment = owner.segment();
        let bytes = match verified_non_cacheable_run(segment, len) {
            Ok(bytes) => bytes,
            Err(refusal) => return Err(refusal_error(owner, refusal)),
        };
        // The gate must exist before any address leaves this owner. Reserving it
        // before the initialization only avoids writing pages that a failed
        // allocation gives back immediately.
        let access = match Arc::try_new(DmaMemoryAccess::default()) {
            Ok(access) => access,
            Err(_) => return Err(refusal_error(owner, MmError::NoMemory)),
        };
        // SAFETY: the contract above proves a fresh, exclusive run, so no core, no
        // device and no mapping reaches these bytes while they are written, and
        // this call is their only owner. `verified_non_cacheable_run` proved the
        // run is page aligned, that its whole byte range is representable, that its
        // kernel address exists and that the span is no larger than `isize::MAX`,
        // so the bytes form one writable region of this address space instead of
        // merely an addition that does not overflow; `write_bytes` needs exactly
        // that and nothing outside the allocation's own pages is touched — neither
        // the padding of a larger converted owner nor another object. Only raw byte
        // stores are used: a slice, reference or `&mut` would claim an exclusive
        // Rust borrow of bytes that a device and ungated CPU aliases may access
        // later. Non-cacheable memory needs no cache maintenance for these stores,
        // because they reach memory directly, which is the property the run was
        // converted for.
        unsafe { core::ptr::write_bytes(segment.virtual_start.as_usize() as *mut u8, 0, bytes) };
        Ok(Self {
            backing: Backing::NonCacheable {
                segment,
                owner: RawSpinLock::new_initialized(owner),
            },
            len,
            access,
        })
    }

    /// The logical byte length this buffer publishes to peers.
    pub const fn len(&self) -> NonZeroUsize {
        self.len
    }

    /// The byte length of the whole mapping, which is the requested page count
    /// in bytes.
    ///
    /// This never grows into the rounded padding of the allocation or into the
    /// padding of a larger converted owner, and it is the largest logical length
    /// this owner accepts.
    pub fn mapped_len(&self) -> usize {
        match &self.backing {
            // The constructor refused a page count whose byte size overflows, and
            // the request behind an allocation never changes afterwards.
            Backing::WriteBack(pages) => pages.requested_pages() * PAGE_SIZE_4K,
            // A converted run reports exactly the requested pages, never the
            // leaves the attribute switch replaced around them.
            Backing::NonCacheable { segment, .. } => segment.page_count.get() * PAGE_SIZE_4K,
        }
    }

    /// Iterates the checked descriptors of the whole mapping in logical order.
    ///
    /// Neighbouring descriptors are not guaranteed to be contiguous in physical
    /// or virtual memory, because a scatter allocation is served from several
    /// blocks. A converted run is one contiguous owner, so it is one descriptor.
    /// The iteration covers exactly the requested pages, stops before the rounded
    /// padding of the last block, and allocates nothing: a caller inspecting one
    /// run pays for that run only.
    pub fn segments(&self) -> impl Iterator<Item = PageSegment> + '_ {
        match &self.backing {
            Backing::WriteBack(pages) => Runs::Many(pages.segments()),
            Backing::NonCacheable { segment, .. } => Runs::One(core::iter::once(*segment)),
        }
    }

    /// Returns one descriptor when a single allocator block served the whole
    /// request, and `None` when several blocks did.
    ///
    /// A converted run is always one block, so this reports it. A consumer that
    /// needs one contiguous run still has to refuse the scattered case instead of
    /// mapping the pieces as if they were adjacent.
    pub fn contiguous_segment(&self) -> Option<PageSegment> {
        match &self.backing {
            Backing::WriteBack(pages) => pages.contiguous_segment(),
            Backing::NonCacheable { segment, .. } => Some(*segment),
        }
    }

    /// The cache attributes of every CPU alias of these pages.
    ///
    /// One fixed value describes the storage this owner holds, and it is the value
    /// the storage really carries: write-back allocator frames whose kernel direct
    /// map and later cacheable aliases agree, or a run whose direct-map leaves were
    /// already converted. Neither a caller flag nor a single uncached alias can
    /// describe every alias, so this owner offers no way to weaken or change the
    /// report after publication.
    pub const fn cpu_memory_type(&self) -> CpuMemoryType {
        match &self.backing {
            Backing::WriteBack(_) => CpuMemoryType::WriteBack,
            Backing::NonCacheable { .. } => CpuMemoryType::NonCacheable,
        }
    }

    /// The gate every mapping of these bytes must share.
    ///
    /// The owner creates it once and publishes it to every overlapping view, so
    /// device readers of the same storage may hold it together while a write, a
    /// CPU access and an exclusive mapping need it alone. The gate neither
    /// blocks nor waits, and it is neither a hardware barrier nor cache
    /// maintenance: the consumer keeps its own publication and completion
    /// evidence. Holding the gate grants no way to form a Rust slice over the
    /// bytes.
    pub const fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        &self.access
    }

    /// Gives the storage back once every user of it is retired.
    ///
    /// Write-back frames go back to the allocator that handed them out. A
    /// converted run switches its direct-map leaves back to Normal write-back and
    /// releases its pages, or, when that switch cannot be confirmed, stays
    /// quarantined and keeps its pages instead of handing out memory of unknown
    /// attributes.
    ///
    /// This is the only path that gives non-cacheable storage back. Dropping the
    /// owner keeps the quarantine the allocation already implements, and neither a
    /// destructor nor a reference count restores attributes behind the caller's
    /// back.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that nothing reaches the bytes any more:
    ///
    /// * no CPU executes an access to them, on any core and through any alias;
    /// * every mapping of them is gone and unpublished — page-table entries
    ///   removed, the affected TLB entries invalidated on every core, and no
    ///   second-level, userspace or `iomap_*` alias left behind;
    /// * every device attachment is dropped, every in-flight device transaction
    ///   completed and the device quiesced, with no address of the run programmed
    ///   anywhere;
    /// * the translation that produced those device addresses is retired as well,
    ///   so no hardware walk can recreate one.
    ///
    /// These are the obligations of [`NonCacheableAllocation::release`], stated
    /// once for both kinds of storage. A consumer holds its reference until its
    /// ports and leases are retired and calls this after that reference is the
    /// last one: the call consumes the buffer, so the type system already refuses
    /// it while another [`Arc`] exists. Unwrap first and call this on the value,
    /// never release through a destructor or a reference count.
    pub unsafe fn release_after_retirement(self) -> MmResult<()> {
        match self.backing {
            // Write-back frames carry no attribute switch of their own: the owner
            // returns them to the allocator it took them from.
            Backing::WriteBack(pages) => {
                drop(pages);
                Ok(())
            }
            // SAFETY: the caller's retirement proof is exactly what the allocation
            // needs before it switches the run back and frees it. Taking the owner
            // out of its lock consumes the only handle to it.
            Backing::NonCacheable { owner, .. } => unsafe { owner.into_inner().release() },
        }
    }

    /// Attaches the buffer while retaining an exporter, quota, or retirement
    /// guard in the same owner-bearing mapping. Device binding is performed by
    /// `DeviceDma` from the real physical runs owned by this buffer.
    pub fn attach_with_owner<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        dma: &DeviceDma,
        direction: DmaDirection,
        exporter: T,
    ) -> Result<DmaMapping, DmaAccessError> {
        let backing = self.make_attachment(dma, direction, exporter)?;
        // SAFETY: the provider retains the exact shared binding and owner
        // produced by `dma`, and has not published a hardware access.
        unsafe { DmaMapping::from_backing(dma, backing) }
    }

    fn make_attachment<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        dma: &DeviceDma,
        direction: DmaDirection,
        exporter: T,
    ) -> Result<Box<dyn DmaMappingBacking>, DmaAccessError> {
        if self.needs_maintenance()
            && dma.info().coherency() == DmaCoherency::NonCoherent
            && !ax_plat::mem::has_dma_cache_maintenance()
        {
            return Err(DmaAccessError::Unsupported(
                "write-back DMA cache maintenance is unavailable",
            ));
        }
        let owner = Arc::try_new(SharedOwner {
            buffer: Arc::clone(self),
            _exporter: exporter,
        })
        .map_err(|_| DmaError::NoMemory)?;
        let pages_owner: Arc<dyn Send + Sync> = owner.clone();
        let pages = self.shared_pages(pages_owner)?;
        let binding = dma.bind_shared(pages, direction)?;
        let attachment: Box<dyn DmaMappingBacking> = Box::try_new(BufferAttachment {
            owner,
            device: dma.clone(),
            binding,
            direction,
        })
        .map_err(|_| DmaAccessError::from(DmaError::NoMemory))?;
        Ok(attachment)
    }

    fn shared_pages(&self, owner: Arc<dyn Send + Sync>) -> Result<SharedPages, DmaAccessError> {
        let runs = shared_page_runs(self.segments(), self.len.get())?;
        // SAFETY: this buffer owns every page in the trimmed run prefix covering
        // `self.len`, has initialized the complete mapped ranges, and the owner
        // retains both this buffer and its exporter for the binding's lifetime.
        unsafe {
            SharedPages::new(
                runs.into_boxed_slice(),
                self.len,
                self.cpu_memory_type(),
                owner,
                Arc::clone(&self.access),
            )
        }
    }

    /// Whether a cache-ownership transition has to run over these bytes.
    ///
    /// Only write-back bytes own cache lines that must be cleaned or invalidated at
    /// a handover. Non-cacheable bytes reach memory directly, so the real
    /// transition has nothing to do for them; maintaining them would need a second
    /// alias with different attributes over the same frames, which is exactly what
    /// this owner refuses to create.
    const fn needs_maintenance(&self) -> bool {
        matches!(&self.backing, Backing::WriteBack(_))
    }

    /// Iterates the page runs carrying the published bytes with the number of
    /// logical bytes each one contributes.
    fn covered_pages(&self) -> impl Iterator<Item = (PageSegment, usize)> + '_ {
        covered_runs(self.segments(), self.len.get())
    }
}

/// Iterates the page runs carrying the published bytes with the number of logical
/// bytes each one contributes.
///
/// Both constructors proved that the logical length fits the mapping and that
/// every run is page aligned, so the walk reaches `len` exactly and the last entry
/// is cut at it. Runs past the logical length are never yielded: that keeps device
/// translations and cache maintenance inside the published range, while the
/// in-page tail of the last run stays owned storage nobody described.
fn covered_runs(
    runs: impl Iterator<Item = PageSegment>,
    len: usize,
) -> impl Iterator<Item = (PageSegment, usize)> {
    runs.scan(len, |remaining, segment| {
        if *remaining == 0 {
            return None;
        }
        // The constructors checked this product for every run they kept.
        let bytes = segment.page_count.get() * PAGE_SIZE_4K;
        let take = bytes.min(*remaining);
        *remaining -= take;
        Some((segment, take))
    })
}

/// Two-state cursor over the runs of one backing.
///
/// The write-back runs of an [`OwnedPages`] allocation are an unnameable iterator
/// and a converted run publishes exactly one descriptor, so this small enum keeps
/// both shapes behind one [`Iterator`] without a trait object, an allocation or a
/// second pass over the descriptors.
enum Runs<A, B> {
    /// One run per allocator block.
    Many(A),
    /// One contiguous owner, so one run.
    One(B),
}

impl<A, B> Iterator for Runs<A, B>
where
    A: Iterator<Item = PageSegment>,
    B: Iterator<Item = PageSegment>,
{
    type Item = PageSegment;

    fn next(&mut self) -> Option<PageSegment> {
        match self {
            Self::Many(runs) => runs.next(),
            Self::One(run) => run.next(),
        }
    }
}

/// Checks one run's address arithmetic, returning the byte size it describes.
///
/// The mapping a consumer installs covers whole base pages, so a run whose size
/// overflows, whose starts are not page aligned or whose end wraps would describe
/// memory this owner does not hold. Each is refused here instead of being rounded,
/// truncated or trusted.
fn segment_bytes(segment: PageSegment) -> MmResult<usize> {
    let bytes = segment
        .page_count
        .get()
        .checked_mul(PAGE_SIZE_4K)
        .ok_or(MmError::BadState("shared buffer segment size"))?;
    if !segment.physical_start.is_aligned_4k() || !segment.virtual_start.is_aligned_4k() {
        return Err(MmError::BadState("shared buffer segment alignment"));
    }
    if segment.physical_start.checked_add(bytes).is_none()
        || segment.virtual_start.checked_add(bytes).is_none()
    {
        return Err(MmError::BadState("shared buffer segment range"));
    }
    Ok(bytes)
}

/// Checks a converted run against the logical length it has to publish, returning
/// the byte size of the whole run.
///
/// The logical length may shorten the mapping but never describe bytes the run
/// does not hold, and the run itself has to be a mapped, page-aligned range. The
/// returned size is the whole run, which is what has to be zeroed before
/// publication and what `mapped_len()` reports.
///
/// The constructor writes those bytes through the run's own kernel address before
/// anything is published, so arithmetic is not the whole proof: a null base names
/// no object, and a span above [`isize::MAX`] cannot be one writable region. Both
/// are refused here, before a byte is touched, instead of leaving a `write_bytes`
/// whose precondition they break. A descriptor a real conversion produced
/// satisfies all of this, so only a run that could never have been mapped is
/// refused.
fn verified_non_cacheable_run(segment: PageSegment, len: NonZeroUsize) -> MmResult<usize> {
    let bytes = segment_bytes(segment)?;
    if segment.virtual_start.as_usize() == 0 {
        return Err(MmError::BadState("shared buffer run has no kernel address"));
    }
    if bytes > isize::MAX as usize {
        return Err(MmError::BadState(
            "shared buffer run exceeds one writable region",
        ));
    }
    if len.get() > bytes {
        return Err(MmError::InvalidInput("shared buffer logical length"));
    }
    Ok(bytes)
}

/// Restores a run this constructor refuses to publish and reports the refusal.
///
/// The refusal happens before any address left this owner and before the run was
/// zeroed, which is exactly the "nothing reaches it" state
/// [`NonCacheableAllocation::release`] needs: the constructor's own safety contract
/// is stronger.
///
/// A restore failure becomes the error the caller receives. The run may then still
/// be non-cacheable or partly converted, and a run leased from an extent whose
/// record is gone is reported without any log of its own, so this is the only place
/// that fact can leave the constructor. The admission failure that caused the
/// refusal is logged beside it instead of replacing it.
fn refusal_error(owner: NonCacheableAllocation, refusal: MmError) -> MmError {
    // SAFETY: nothing was published from the run and the caller's contract proves
    // that no access reaches it, so the restore runs on memory this call alone
    // owns.
    match unsafe { owner.release() } {
        Ok(()) => refusal,
        Err(restore) => {
            error!(
                "a refused shared buffer could not be restored (admission: {refusal}): {restore}"
            );
            restore
        }
    }
}

/// CPU cache ownership transition for shared DMA bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuSync {
    /// Publish CPU writes before the device reads or writes the range.
    PublishCpuWrites,
    /// Discard stale CPU lines after the device has completed its writes.
    AcquireDeviceWrites,
}

/// Owns a shared buffer and the exporter whose lifetime backs its pages.
///
/// Drop our reference first. An exporter may need exclusive ownership of its
/// own buffer reference in its finalizer to restore page attributes and quota.
struct SharedOwner<T> {
    buffer: Arc<SharedBuffer>,
    _exporter: T,
}

/// One device view of a [`SharedBuffer`]'s logical bytes.
///
/// The binding owns the backend's address-release record. The shared owner
/// retains the page allocation and exporter for as long as that record lives.
struct BufferAttachment<T> {
    // Drop the binding before its device capability and page/exporter owner.
    binding: SharedBinding,
    device: DeviceDma,
    owner: Arc<SharedOwner<T>>,
    direction: DmaDirection,
}

impl SharedBuffer {
    /// Acquires an exclusive CPU access guard on this buffer's shared gate.
    pub fn try_cpu_access(&self) -> Result<DmaCpuAccess, DmaAccessError> {
        self.access.try_cpu_access()
    }

    /// Synchronizes one checked byte range with the CPU cache.
    ///
    /// The caller must order publication before device access and acquisition
    /// after confirmed device completion. This method is not a fence and does
    /// not stop a device. The shared access gate excludes conflicting gated
    /// CPU/device users while the cache operation runs.
    pub fn sync_range(&self, action: CpuSync, range: ByteRange) -> Result<(), DmaAccessError> {
        let range = checked_buffer_range(range, self.len.get())?;
        if self.access.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        if range.is_empty() {
            return Ok(());
        }
        let _access = self.access.try_cpu_access()?;
        self.sync_range_checked(action, range);
        Ok(())
    }

    /// Performs cache maintenance under an already-held [`DmaCpuAccess`] guard.
    ///
    /// Rejects guards belonging to another gate, quarantined storage, and
    /// out-of-bounds ranges. Empty ranges still verify gate identity and
    /// quarantine without touching the cache.
    pub fn sync_range_with_access(
        &self,
        access: &DmaCpuAccess,
        action: CpuSync,
        range: ByteRange,
    ) -> Result<(), DmaAccessError> {
        if !access.belongs_to(&self.access) {
            return Err(DmaAccessError::WrongOwner);
        }
        let range = checked_buffer_range(range, self.len.get())?;
        if self.access.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        if range.is_empty() {
            return Ok(());
        }
        self.sync_range_checked(action, range);
        Ok(())
    }

    fn sync_range_checked(&self, action: CpuSync, range: ByteRange) {
        // make_attachment rejects non-coherent write-back mappings on
        // platforms without cache maintenance. CPU-only and coherent users
        // still need the access checks above, but no cache operation.
        if !self.needs_maintenance() || !ax_plat::mem::has_dma_cache_maintenance() {
            return;
        }
        let op = match action {
            CpuSync::PublishCpuWrites => DCacheOp::Clean,
            CpuSync::AcquireDeviceWrites => DCacheOp::Invalidate,
        };
        self.maintain_range(op, range);
    }

    /// Maintains only the byte intersections of `range` with owned page runs.
    fn maintain_range(&self, op: DCacheOp, range: ByteRange) {
        let covered = self
            .covered_pages()
            .map(|(page, bytes)| (page.virtual_start.as_usize(), bytes));
        maintain_range_with(op, range, covered, |op, start, len| {
            dcache_range(op, start.into(), len);
        });
    }

    /// Applies the full-range operation used by the DMA access pool.
    fn maintain(&self, op: DCacheOp) {
        if !self.needs_maintenance() {
            return;
        }
        let range = ByteRange::new(0, self.len.get(), self.len.get())
            .expect("the buffer's logical range is valid");
        self.maintain_range(op, range);
    }
}

// SAFETY: The binding and shared owner retain the exact storage, exporter,
// capability and backend release record for the mapping's lifetime. `bind_shared`
// validates exact logical coverage and produces immutable segments either through
// verified direct windows or the translated backend; neither path introduces a
// hole, alias or bounce copy. The reported cache attributes are the owner's own:
// write-back frames whose CPU aliases the constructor proved canonical, or a run
// whose direct-map leaves were converted. Cache hooks maintain only bytes in this
// owner, skip non-cacheable storage and leave publication/completion ordering to
// the caller. The gate is the one shared by every attachment; no Rust reference
// or slice over the shared bytes is created here.
unsafe impl<T: Send + Sync + 'static> DmaMappingBacking for BufferAttachment<T> {
    fn device(&self) -> &DeviceDma {
        &self.device
    }

    fn cpu_memory_type(&self) -> CpuMemoryType {
        self.owner.buffer.cpu_memory_type()
    }

    fn access_model(&self) -> CpuAccessModel {
        CpuAccessModel::SharedBytes
    }

    fn direction(&self) -> DmaDirection {
        self.direction
    }

    fn segments(&self) -> &[DmaSegment] {
        self.binding.segments()
    }

    fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        self.owner.buffer.access_gate()
    }

    unsafe fn sync_for_device(&self, _direction: DmaDirection) {
        // Bring CPU-written bytes to memory before the device reaches them, and
        // do it the same way for every direction:
        // - a device read must observe what the CPU wrote;
        // - a device write would be overwritten by a dirty line evicted
        //   afterwards, so those lines have to reach memory first.
        // Cleaning never discards CPU data, which is why it is the only correct
        // transition here. The backend issues the real operation at the point of
        // coherency and, on AArch64, its own completion barrier; publishing the
        // device address stays with the caller.
        //
        // Beside a CPU alias that does not take the gate this hook is memory
        // safe, and nothing more: it maintains only whole cache lines of pages
        // this owner holds, touches no unrelated line and forms no Rust
        // reference or `&mut` over the bytes. It does not widen the ABI's data
        // protocol, so a CPU write racing the transfer is owned by neither side
        // and may be lost; the request this hook prepares is the only handover
        // boundary.
        self.owner.buffer.maintain(DCacheOp::Clean);
    }

    unsafe fn sync_for_cpu(&self, direction: DmaDirection) {
        // Only an epoch that may contain device writes has bytes to read back. A
        // read-only epoch ended without any device update, so inventing an
        // invalidate here would drop CPU dirty lines nobody handed over.
        if direction == DmaDirection::ToDevice {
            return;
        }
        // Bytes the device did not update survive because the epoch's start
        // cleaned them to memory, and this transition discards only CPU copies.
        // It must not clean: writing a stale line back would overwrite what the
        // device put there. The caller's completion evidence, not this hook,
        // proves the device stopped.
        self.owner.buffer.maintain(DCacheOp::Invalidate);
    }
}

/// Trims owned page segments to the minimum whole-page prefix covering `logical_len`.
fn shared_page_runs(
    segments: impl Iterator<Item = PageSegment>,
    logical_len: usize,
) -> Result<Vec<DmaPhysRun>, DmaAccessError> {
    let mut remaining = logical_len
        .checked_next_multiple_of(PAGE_SIZE_4K)
        .ok_or(DmaAccessError::LengthOverflow)?;
    let mut runs = Vec::new();
    for segment in segments {
        if remaining == 0 {
            break;
        }
        let bytes = segment
            .page_count
            .get()
            .checked_mul(PAGE_SIZE_4K)
            .ok_or(DmaAccessError::LengthOverflow)?;
        let take = bytes.min(remaining);
        let len = NonZeroUsize::new(take).ok_or(DmaAccessError::LengthOverflow)?;
        runs.try_reserve(1).map_err(|_| DmaError::NoMemory)?;
        runs.push(DmaPhysRun {
            start: DmaPhysAddr::new(segment.physical_start.as_usize() as u64),
            len,
        });
        remaining -= take;
    }
    if remaining != 0 {
        return Err(DmaAccessError::LengthOverflow);
    }
    Ok(runs)
}

fn maintain_range_with(
    op: DCacheOp,
    range: ByteRange,
    covered: impl Iterator<Item = (usize, usize)>,
    mut maintain: impl FnMut(DCacheOp, usize, usize),
) {
    let range_end = range.offset() + range.len();
    let mut logical_start = 0usize;
    for (virt_start, bytes) in covered {
        if let Some((offset, len)) =
            range_intersection(logical_start, bytes, range.offset(), range_end)
        {
            let start = virt_start + (offset - logical_start);
            maintain(op, start, len);
        }
        logical_start += bytes;
    }
}

fn range_intersection(
    run_start: usize,
    run_len: usize,
    range_start: usize,
    range_end: usize,
) -> Option<(usize, usize)> {
    let run_end = run_start.checked_add(run_len)?;
    let start = run_start.max(range_start);
    let end = run_end.min(range_end);
    (start < end).then(|| (start, end - start))
}

fn checked_buffer_range(range: ByteRange, buffer_len: usize) -> Result<ByteRange, DmaAccessError> {
    ByteRange::new(range.offset(), range.len(), buffer_len)
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use ax_memory_addr::{PhysAddr, VirtAddr};

    use super::*;

    /// Virtual base of the synthetic runs, far above the physical ones.
    const VIRT: usize = 0xFFFF_0000_4000_0000;

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("a test value covers at least one page")
    }

    fn segment(physical_start: usize, virtual_start: usize, page_count: usize) -> PageSegment {
        PageSegment {
            physical_start: PhysAddr::from_usize(physical_start),
            virtual_start: VirtAddr::from_usize(virtual_start),
            page_count: nz(page_count),
        }
    }

    /// Physical start and logical bytes of every covered run.
    fn covered(runs: impl Iterator<Item = PageSegment>, len: usize) -> Vec<(usize, usize)> {
        covered_runs(runs, len)
            .map(|(segment, bytes)| (segment.physical_start.as_usize(), bytes))
            .collect()
    }

    /// The cursor instance a write-back backing publishes: several runs.
    fn many(runs: impl Iterator<Item = PageSegment>) -> impl Iterator<Item = PageSegment> {
        let cursor: Runs<_, core::iter::Empty<PageSegment>> = Runs::Many(runs);
        cursor
    }

    /// The cursor instance a converted run publishes: exactly one run.
    fn one(run: PageSegment) -> impl Iterator<Item = PageSegment> {
        let cursor: Runs<core::iter::Empty<PageSegment>, _> = Runs::One(core::iter::once(run));
        cursor
    }

    #[test]
    fn the_logical_length_cuts_the_last_run_and_stops() {
        let runs = [
            segment(0x10_0000, VIRT, 2),
            segment(0x20_0000, VIRT + 0x10_0000, 2),
        ];
        // Three pages published over two runs: the second one contributes its first
        // page only, and the in-page tail of it stays unpublished.
        assert_eq!(
            covered(many(runs.iter().copied()), 0x3000),
            [(0x10_0000, 0x2000), (0x20_0000, 0x1000)]
        );
        // A logical length that ends inside the first run stops there instead of
        // yielding an empty entry for the second one.
        assert_eq!(
            covered(many(runs.iter().copied()), 0x1800),
            [(0x10_0000, 0x1800)]
        );
        // The whole mapping is the largest length both constructors accept.
        assert_eq!(
            covered(many(runs.iter().copied()), 0x4000),
            [(0x10_0000, 0x2000), (0x20_0000, 0x2000)]
        );
    }

    #[test]
    fn a_converted_run_is_one_descriptor() {
        let run = segment(0x20_0000, VIRT, 4);
        // The transparent cursor yields exactly the one run of a contiguous owner
        // and then ends, without an allocation or a second pass.
        let mut runs = one(run);
        assert_eq!(runs.next(), Some(run));
        assert_eq!(runs.next(), None);
        // A shorter logical length keeps the whole mapped run and publishes only
        // its prefix, which is the difference `mapped_len()` and `len()` report.
        assert_eq!(covered(one(run), 0x1800), [(0x20_0000, 0x1800)]);
    }

    #[test]
    fn a_converted_run_publishes_only_bytes_it_holds() {
        let run = segment(0x20_0000, VIRT, 2);
        // A logical length may shorten the mapping: the whole run is still mapped
        // and zeroed, but only the prefix carries defined data.
        assert_eq!(verified_non_cacheable_run(run, nz(0x1800)), Ok(0x2000));
        assert_eq!(verified_non_cacheable_run(run, nz(0x2000)), Ok(0x2000));
        // A length past the run would publish bytes this owner does not hold.
        assert!(matches!(
            verified_non_cacheable_run(run, nz(0x2001)),
            Err(MmError::InvalidInput(_))
        ));
        // A page count whose byte size overflows, an unaligned start and a last
        // page past the top of the address space are refused, never rounded.
        assert!(matches!(
            verified_non_cacheable_run(
                segment(0x20_0000, VIRT, usize::MAX / PAGE_SIZE_4K + 1),
                nz(1)
            ),
            Err(MmError::BadState(_))
        ));
        assert!(matches!(
            verified_non_cacheable_run(segment(0x20_0500, VIRT, 1), nz(1)),
            Err(MmError::BadState(_))
        ));
        assert!(matches!(
            verified_non_cacheable_run(segment(0x20_0000, usize::MAX - PAGE_SIZE_4K + 1, 2), nz(1)),
            Err(MmError::BadState(_))
        ));
        // The initialization writes the run through its own kernel address, so a run
        // without one, and one whose span no single writable region can hold, are
        // refused before a byte is touched. The wide run starts one page above zero
        // so that only the span check can refuse it.
        assert!(matches!(
            verified_non_cacheable_run(segment(0x20_0000, 0, 1), nz(1)),
            Err(MmError::BadState(_))
        ));
        let wide = isize::MAX as usize / PAGE_SIZE_4K + 1;
        assert!(matches!(
            verified_non_cacheable_run(segment(0x20_0000, PAGE_SIZE_4K, wide), nz(1)),
            Err(MmError::BadState(_))
        ));
    }

    #[test]
    fn the_buffer_can_back_a_shared_attachment() {
        // Every attachment retains the buffer behind an `Arc` and implements a
        // `Send + Sync` trait, so both kinds of storage have to be reachable from
        // several CPUs while no exclusive borrow exists.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SharedBuffer>();
    }

    #[test]
    fn byte_ranges_intersect_only_the_requested_run_bytes() {
        assert_eq!(
            range_intersection(0x1000, 0x1000, 0x1800, 0x2800),
            Some((0x1800, 0x800))
        );
        assert_eq!(
            range_intersection(0x2000, 0x1000, 0x1800, 0x2800),
            Some((0x2000, 0x800))
        );
        assert_eq!(range_intersection(0x3000, 0x1000, 0x1800, 0x2800), None);
        assert_eq!(
            range_intersection(usize::MAX, 1, usize::MAX, usize::MAX),
            None
        );
    }

    #[test]
    fn byte_ranges_are_rechecked_against_the_backing_length() {
        let range = ByteRange::new(7, 2, 12).expect("range fits its original limit");
        assert!(matches!(
            checked_buffer_range(range, 8),
            Err(DmaAccessError::InvalidArgument(_))
        ));
        let empty = ByteRange::new(8, 0, 12).expect("empty range fits its original limit");
        assert_eq!(checked_buffer_range(empty, 8).unwrap().offset(), 8);
    }

    #[test]
    fn shared_page_runs_trim_to_the_logical_page_prefix() {
        let segments = [
            segment(0x20_0000, PAGE_SIZE_4K, 2),
            segment(0x30_0000, PAGE_SIZE_4K, 3),
        ];
        let trimmed = shared_page_runs(segments.into_iter(), PAGE_SIZE_4K + 128).unwrap();
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed[0].start.as_u64(), 0x20_0000);
        assert_eq!(trimmed[0].len.get(), 2 * PAGE_SIZE_4K);

        let cross = shared_page_runs(segments.into_iter(), 2 * PAGE_SIZE_4K + 1).unwrap();
        assert_eq!(cross.len(), 2);
        assert_eq!(cross[0].len.get(), 2 * PAGE_SIZE_4K);
        assert_eq!(cross[1].start.as_u64(), 0x30_0000);
        assert_eq!(cross[1].len.get(), PAGE_SIZE_4K);
    }

    #[test]
    fn maintain_range_models_publish_acquire_and_bidirectional_ordering() {
        struct CacheModel {
            cache: [u8; 64],
            dirty: [bool; 64],
            poc: [u8; 64],
            ops: Vec<(DCacheOp, usize, usize)>,
        }

        impl CacheModel {
            fn new(initial: u8) -> Self {
                Self {
                    cache: [initial; 64],
                    dirty: [false; 64],
                    poc: [initial; 64],
                    ops: Vec::new(),
                }
            }

            fn cpu_write(&mut self, offset: usize, byte: u8) {
                self.cache[offset] = byte;
                self.dirty[offset] = true;
            }

            fn device_write(&mut self, offset: usize, byte: u8) {
                self.poc[offset] = byte;
            }

            fn apply(&mut self, op: DCacheOp, start: usize, len: usize) {
                self.ops.push((op, start, len));
                for i in start..start + len {
                    match op {
                        DCacheOp::Clean => {
                            if self.dirty[i] {
                                self.poc[i] = self.cache[i];
                                self.dirty[i] = false;
                            }
                        }
                        DCacheOp::Invalidate => {
                            self.cache[i] = self.poc[i];
                            self.dirty[i] = false;
                        }
                        DCacheOp::CleanInvalidate => {
                            if self.dirty[i] {
                                self.poc[i] = self.cache[i];
                                self.dirty[i] = false;
                            }
                            self.cache[i] = self.poc[i];
                        }
                    }
                }
            }
        }

        let mut model = CacheModel::new(0x11);
        model.cpu_write(10, 0xaa);
        model.cpu_write(16, 0xbb);
        model.cpu_write(30, 0xcc);
        let sub = ByteRange::new(12, 12, 64).unwrap();
        let covered = [(0usize, 32usize), (32usize, 32usize)];

        // PublishCpuWrites (Clean) publishes dirty bytes inside range only.
        maintain_range_with(DCacheOp::Clean, sub, covered.into_iter(), |op, s, l| {
            model.apply(op, s, l);
        });
        assert_eq!(model.poc[16], 0xbb);
        assert_eq!(model.poc[10], 0x11, "outside range stays unpublished");
        assert_eq!(model.poc[30], 0x11, "outside range stays unpublished");

        // AcquireDeviceWrites (Invalidate) exposes device writes inside range
        // without clobbering dirty bytes outside range.
        model.device_write(16, 0xdd);
        model.device_write(10, 0xee);
        maintain_range_with(
            DCacheOp::Invalidate,
            sub,
            covered.into_iter(),
            |op, s, l| {
                model.apply(op, s, l);
            },
        );
        assert_eq!(model.cache[16], 0xdd);
        assert_eq!(model.cache[10], 0xaa, "outside dirty byte preserved");
        assert_eq!(model.cache[30], 0xcc, "outside dirty byte preserved");

        // Bidirectional order: Clean then Invalidate.
        let mut bi = CacheModel::new(0);
        bi.cpu_write(20, 0x55);
        maintain_range_with(DCacheOp::Clean, sub, covered.into_iter(), |op, s, l| {
            bi.apply(op, s, l);
        });
        assert_eq!(bi.poc[20], 0x55);
        bi.device_write(20, 0x66);
        maintain_range_with(
            DCacheOp::Invalidate,
            sub,
            covered.into_iter(),
            |op, s, l| {
                bi.apply(op, s, l);
            },
        );
        assert_eq!(bi.cache[20], 0x66);
        assert_eq!(bi.ops.len(), 2);
        assert!(matches!(bi.ops[0].0, DCacheOp::Clean));
        assert!(matches!(bi.ops[1].0, DCacheOp::Invalidate));
    }
}
