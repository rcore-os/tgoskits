//! Write-back page storage shared by a kernel consumer, its page tables and
//! device attachments.
//!
//! The owner keeps the pages, initializes them once and then publishes only
//! address descriptors and one access gate. It offers no `&[u8]`, no
//! `&mut [u8]` and no cache maintenance, because after construction other
//! agents may write the same bytes and a safe Rust slice would no longer
//! describe the storage.

use alloc::sync::Arc;
use core::num::NonZeroUsize;

use ax_alloc::{OwnedPages, PageSegment};
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K};
use dma_api::{CpuMemoryType, DmaMemoryAccess};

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
    /// * No other agent can reach these pages yet: no page table entry, device,
    ///   user mapping or other CPU has been given any of their addresses.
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
}
