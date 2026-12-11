//! Write-back page storage shared by a kernel consumer, its page tables and
//! device attachments.
//!
//! The owner keeps the pages, initializes them once and then publishes only
//! address descriptors and one access gate. It offers no `&[u8]`, no
//! `&mut [u8]` and no cache maintenance, because after construction other
//! agents may write the same bytes and a safe Rust slice would no longer
//! describe the storage.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::num::{NonZeroU64, NonZeroUsize};

use ax_alloc::{OwnedPages, PageSegment};
use ax_hal::mem::{DCacheOp, dcache_range};
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr};
use dma_api::{
    CpuMemoryType, DeviceDma, DmaAccessError, DmaCoherency, DmaDirection, DmaError,
    DmaMemoryAccess, DmaPhysAddr, DmaSegment, DmaSharedMappingBacking,
};

use crate::{MmError, MmResult};

/// Move-only owner of the write-back pages behind a shared buffer.
///
/// Keep this owner alive while any address it published is still reachable:
/// page table entries, mappings, TLB entries, device attachments and hardware
/// operations outlive the call that created them. Dropping it returns the
/// pages to the allocator.
///
/// Two lengths describe the storage, and they differ:
///
/// * the logical length reported by `len()` is the byte range an ABI publishes
///   to peers and the only range that carries defined data. It may shorten the
///   mapping.
/// * the mapped length reported by `mapped_len()` is the whole page-aligned
///   mapping a consumer installs, one base page per requested page.
///
/// A shorter logical length does not make the remaining bytes unreachable from
/// the CPU: a mapping of these pages still covers the in-page tail after `len()`,
/// which is why the whole requested run is initialized as zeroed pages rather
/// than only the published prefix. Only the rounded padding of the last
/// allocator block stays outside both lengths, so no mapping ever describes it.
///
/// # Contract
///
/// The descriptors returned by `segments()` and `contiguous_segment()` are raw
/// addresses, not borrows. A consumer that installs them in a page table,
/// hands them to a device or exposes them to userspace must keep this owner
/// alive. Such a hand-off never becomes an exclusive Rust borrow of the bytes,
/// and `access_gate()` excludes only the agents that use it: a CPU alias that
/// does not participate in the gate, a userspace mapping for example, can still
/// write these pages at any time. Raw CPU operations therefore have to tolerate
/// concurrent writers, and the gate is no justification for forming an ordinary
/// Rust reference, slice or other value whose validity depends on exclusive
/// access.
#[must_use = "dropping the owner releases the shared pages"]
pub struct SharedBuffer {
    pages: OwnedPages,
    len: NonZeroUsize,
    access: Arc<DmaMemoryAccess>,
}

impl SharedBuffer {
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
    /// A non-cacheable shared buffer needs a separate owner that can make the
    /// same statement about every alias of its storage.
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
        Ok(Self { pages, len, access })
    }

    /// The logical byte length this buffer publishes to peers.
    pub const fn len(&self) -> NonZeroUsize {
        self.len
    }

    /// The byte length of the whole mapping, which is the requested page count
    /// in bytes.
    ///
    /// This never grows into the rounded padding of the last allocator block,
    /// and it is the largest logical length this owner accepts.
    pub fn mapped_len(&self) -> usize {
        // The constructor refused a page count whose byte size overflows, and
        // the request behind an allocation never changes afterwards.
        self.pages.requested_pages() * PAGE_SIZE_4K
    }

    /// Iterates the checked descriptors of the whole mapping in logical order.
    ///
    /// Neighbouring descriptors are not guaranteed to be contiguous in physical
    /// or virtual memory, because a scatter allocation is served from several
    /// blocks. The iteration covers exactly the requested pages and stops before
    /// the rounded padding of the last block.
    pub fn segments(&self) -> impl Iterator<Item = PageSegment> + '_ {
        self.pages.segments()
    }

    /// Returns one descriptor when a single allocator block served the whole
    /// request, and `None` when several blocks did.
    ///
    /// A consumer that needs one contiguous run has to refuse the buffer in the
    /// second case instead of mapping the pieces as if they were adjacent.
    pub fn contiguous_segment(&self) -> Option<PageSegment> {
        self.pages.contiguous_segment()
    }

    /// The cache attributes of every CPU alias of these pages.
    ///
    /// The pages are the ordinary write-back frames of the kernel allocator, so
    /// the kernel direct map and a later cacheable mapping of the same pages
    /// agree. Neither a caller flag nor a single uncached alias can describe
    /// every alias, so this owner reports one fixed value and offers no way to
    /// weaken it after publication; a non-cacheable shared buffer needs a
    /// separate owner that can make the same statement about all of its aliases.
    pub const fn cpu_memory_type(&self) -> CpuMemoryType {
        CpuMemoryType::WriteBack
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

    /// Creates one device view of the published bytes for `dma`.
    ///
    /// The attachment keeps this buffer alive, so every address it reports stays
    /// valid while the device can still reach it. It exposes the logical length
    /// only: the in-page tail beyond `len()` is owned storage but carries no
    /// defined data, and the rounded padding of the last allocator block is
    /// never described at all.
    ///
    /// Each device segment is translated from a real physical run through the
    /// windows of `dma` itself. Addresses are neither assumed identical to the
    /// physical ones nor diverted through a bounce buffer, so a device whose
    /// binding cannot place these pages is refused instead of given a wrong
    /// address. The direction fixes the permissions the consumer may request.
    ///
    /// # Errors
    ///
    /// [`DmaAccessError::Dma`] reports a binding that cannot place the range, a
    /// missing platform cache-maintenance backend for write-back bytes behind a
    /// non-coherent device, or a failed descriptor allocation.
    /// [`DmaAccessError::TooManySegments`] reports a scattered allocation that
    /// exceeds the device limit, and [`DmaAccessError::LengthOverflow`] an
    /// unrepresentable logical range.
    pub fn direct_attachment(
        self: &Arc<Self>,
        dma: &DeviceDma,
        direction: DmaDirection,
    ) -> Result<Box<dyn DmaSharedMappingBacking>, DmaAccessError> {
        // Asking the binding to plan this exact range makes it state its own
        // effective limits. Nothing is allocated, translated or published here.
        let (_, constraints) = dma.direct_placement(self.len)?;
        // Write-back pages behind a non-coherent device change cache ownership
        // at every device request. A platform that cannot run the real
        // maintenance would let a stale line overwrite what the device wrote.
        if dma.info().coherency() == DmaCoherency::NonCoherent
            && !ax_hal::mem::has_dma_cache_maintenance()
        {
            // `DmaAccessError` has no variant for a missing platform capability,
            // so the refusal is reported as a failed attachment: none could be
            // established for this device.
            return Err(DmaError::MappingFailed.into());
        }
        let segments = self.direct_segments(dma)?;
        if let Some(max) = constraints.max_segments
            && segments.len() > max.get()
        {
            return Err(DmaAccessError::TooManySegments {
                actual: segments.len(),
                max: max.get(),
            });
        }
        let attachment: Box<dyn DmaSharedMappingBacking> = Box::try_new(DirectAttachment {
            owner: Arc::clone(self),
            device: dma.clone(),
            segments,
            direction,
        })
        .map_err(|_| DmaAccessError::from(DmaError::NoMemory))?;
        Ok(attachment)
    }

    /// Translates the logical bytes into the device segments of `dma`.
    ///
    /// The walk stops once `len()` is covered, so the last run is trimmed to the
    /// remaining bytes instead of exposing the whole allocator block.
    fn direct_segments(&self, dma: &DeviceDma) -> Result<Box<[DmaSegment]>, DmaAccessError> {
        // The descriptor table is exact: the vector keeps one entry per covered
        // run, so it never grows behind the caller's back and the conversion to a
        // box cannot ask for more memory.
        let mut segments = Vec::new();
        segments
            .try_reserve_exact(self.covered_pages().count())
            .map_err(|_| DmaAccessError::from(DmaError::NoMemory))?;
        let mut covered = 0usize;
        for (page, bytes) in self.covered_pages() {
            let len = NonZeroUsize::new(bytes).ok_or(DmaAccessError::LengthOverflow)?;
            let transfer = NonZeroU64::new(bytes as u64).ok_or(DmaAccessError::LengthOverflow)?;
            // Only this capability's own verified windows may produce the device
            // address of a physical run, and they also recheck the device mask,
            // alignment, segment size and periodic boundary for it.
            let addr = dma.translate_direct_range(
                DmaPhysAddr::new(page.physical_start.as_usize() as u64),
                transfer,
            )?;
            segments.push(DmaSegment::new(addr, len));
            covered = covered
                .checked_add(bytes)
                .ok_or(DmaAccessError::LengthOverflow)?;
        }
        // A short walk would describe fewer bytes than `len()`, which the
        // constructor already refused; keeping the check makes the descriptor
        // table prove its own coverage.
        if covered != self.len.get() {
            return Err(DmaAccessError::LengthOverflow);
        }
        Ok(segments.into_boxed_slice())
    }

    /// Iterates the page runs carrying the published bytes with the number of
    /// logical bytes each one contributes.
    ///
    /// `from_fresh_pages` proved the logical length fits the requested pages and
    /// that every run is page aligned, so the walk reaches `len()` exactly and
    /// the last entry is cut at it. The rounded padding of the last allocator
    /// block stays outside every run, which is why no cache maintenance can ever
    /// touch it.
    fn covered_pages(&self) -> impl Iterator<Item = (PageSegment, usize)> + '_ {
        self.pages
            .segments()
            .scan(self.len.get(), |remaining, segment| {
                if *remaining == 0 {
                    return None;
                }
                // The constructor checked this product for every run it kept.
                let bytes = segment.page_count.get() * PAGE_SIZE_4K;
                let take = bytes.min(*remaining);
                *remaining -= take;
                Some((segment, take))
            })
    }
}

/// One device view of a [`SharedBuffer`]'s logical bytes.
///
/// It owns nothing of its own: the pages stay with the owner it retains, the
/// capability keeps the translation valid, and the immutable descriptor list
/// records what the device may reach.
struct DirectAttachment {
    owner: Arc<SharedBuffer>,
    device: DeviceDma,
    segments: Box<[DmaSegment]>,
    direction: DmaDirection,
}

impl DirectAttachment {
    /// Runs one real cache-ownership transition over the logical bytes.
    ///
    /// Every run is maintained through the owner's own kernel address. The run
    /// carrying the last published byte is extended to the end of its page:
    /// those bytes belong to this buffer as well, so a cache line shared with
    /// the in-page tail is handled without reaching another object's memory, and
    /// the allocator padding is never described by `covered_pages`.
    fn maintain(&self, op: DCacheOp) {
        for (page, bytes) in self.owner.covered_pages() {
            let owned = page.page_count.get() * PAGE_SIZE_4K;
            let maintained = bytes
                .div_ceil(PAGE_SIZE_4K)
                .saturating_mul(PAGE_SIZE_4K)
                .min(owned);
            dcache_range(
                op,
                VirtAddr::from_usize(page.virtual_start.as_usize()),
                maintained,
            );
        }
    }
}

// SAFETY: The attachment retains the sole storage owner, so all reported
// segments keep describing the same real pages for its lifetime. Each one was
// translated from a real physical run through this exact capability's verified
// windows, in logical order, with no hole, alias or bounce copy, and the list is
// immutable. The reported cache attributes are the owner's own write-back frames
// whose every CPU alias the constructor had to prove canonical. The cache hooks
// run the platform's real data-cache maintenance over full lines of pages this
// owner holds and leave publication and completion ordering to the caller; a
// barrier never stands in for maintenance. The gate is the single one the owner
// publishes, and no Rust reference or slice over the bytes is created here.
unsafe impl DmaSharedMappingBacking for DirectAttachment {
    fn device(&self) -> &DeviceDma {
        &self.device
    }

    fn cpu_memory_type(&self) -> CpuMemoryType {
        // Allocator frames: the kernel direct map and every later cacheable
        // mapping reach them with the canonical write-back attributes.
        CpuMemoryType::WriteBack
    }

    fn direction(&self) -> DmaDirection {
        self.direction
    }

    fn segments(&self) -> &[DmaSegment] {
        &self.segments
    }

    fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        self.owner.access_gate()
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
        self.maintain(DCacheOp::Clean);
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
        self.maintain(DCacheOp::Invalidate);
    }
}
