//! Dynamic `perf_event_mmap_page` ownership for direct PMU reads.
//!
//! A mapped page is owned by its VMA. The event retains only a weak reference,
//! so `munmap` permits a later mapping and fd close cannot free a page still
//! visible to userspace. Scheduler hooks publish active/inactive counter state
//! with Linux's sequence protocol; no callback or userspace pointer enters the
//! IRQ-off scheduling path.

use alloc::sync::{Arc, Weak};
use core::{
    any::Any,
    num::NonZeroUsize,
    sync::atomic::{AtomicU32, Ordering, fence},
};

use ax_alloc::{OwnedPages, PageRequest, UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr};
use kbpf_basic::linux_bpf::perf_event_mmap_page;

use crate::sync::RawSpinLock;

/// Values published atomically to one perf mmap page.
#[derive(Clone, Copy, Debug)]
pub(super) struct RdpmcSnapshot {
    pub(super) offset: u64,
    pub(super) time_enabled: u64,
    pub(super) time_running: u64,
}

/// One VMA-owned perf metadata page.
pub(super) struct PerfRdpmcPage {
    /// The VMA-owned page. Its owner releases the frame when the last VMA (and
    /// therefore this object) goes away, just as it releases any other
    /// allocation, so there is no separate free path to keep in sync.
    _pages: OwnedPages,
    kernel_address: usize,
    physical_address: PhysAddr,
    /// Serializes the bounded ABI publication transaction across scheduler and
    /// sleepable control paths. The lock never covers PMU access, allocation,
    /// wakeup, or an owner-CPU rendezvous.
    publish_gate: RawSpinLock<()>,
}

impl core::fmt::Debug for PerfRdpmcPage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PerfRdpmcPage")
            .field("physical_address", &self.physical_address)
            .finish_non_exhaustive()
    }
}

impl PerfRdpmcPage {
    fn allocate(initial: RdpmcSnapshot) -> crate::StarryResult<Arc<Self>> {
        let mut pages = global_allocator().allocate_pages(PageRequest::contiguous(
            NonZeroUsize::MIN,
            UsageKind::Global,
        ))?;
        // Zero before the page is published to any VMA or to `publish`; this
        // owner is still the only writer here.
        pages.zero();
        // A contiguous request is served by one block, so a single segment
        // carries both the kernel address and the physical address.
        let segment = pages
            .contiguous_segment()
            .ok_or(crate::StarryError::BadState)?;
        let kernel_address = segment.virtual_start.as_usize();
        let physical_address = segment.physical_start;
        let page = Arc::new(Self {
            _pages: pages,
            kernel_address,
            physical_address,
            publish_gate: RawSpinLock::new(()),
        });

        let header = page.header();
        // SAFETY: the page is freshly allocated, zeroed, and not yet published.
        // Every field is naturally aligned within `perf_event_mmap_page`.
        unsafe {
            core::ptr::addr_of_mut!((*header).version).write_volatile(1);
            core::ptr::addr_of_mut!((*header).compat_version).write_volatile(0);
            // Direct access requires an event-owned authorization that is
            // revoked at every scheduling/slot handoff. No such grant is
            // established by this metadata mapping; readers must use read(2).
            core::ptr::addr_of_mut!((*header).pmc_width).write_volatile(0);
            core::ptr::addr_of_mut!((*header).__bindgen_anon_1.capabilities).write_volatile(0);
        }
        page.publish(initial);
        Ok(page)
    }

    fn header(&self) -> *mut perf_event_mmap_page {
        self.kernel_address as *mut perf_event_mmap_page
    }

    fn sequence(&self) -> &AtomicU32 {
        // SAFETY: `lock` is a naturally aligned `u32` in the live, page-aligned
        // allocation. Kernel writers access it only through this atomic view.
        unsafe { AtomicU32::from_ptr(core::ptr::addr_of_mut!((*self.header()).lock)) }
    }

    fn publish(&self, snapshot: RdpmcSnapshot) {
        let _publish = self.publish_gate.lock_irqsave();
        let sequence = self.sequence();
        let odd = sequence.load(Ordering::Relaxed).wrapping_add(1) | 1;

        // The bounded gate makes scheduler and control publications single
        // writer. SeqCst at the opening edge prevents metadata stores from
        // becoming visible before the odd marker.
        sequence.store(odd, Ordering::SeqCst);
        let header = self.header();
        // SAFETY: the VMA and this kernel object share the live page. Volatile
        // stores make every ABI field publication observable to userspace.
        unsafe {
            core::ptr::addr_of_mut!((*header).index).write_volatile(0);
            core::ptr::addr_of_mut!((*header).offset).write_volatile(snapshot.offset as i64);
            core::ptr::addr_of_mut!((*header).time_enabled).write_volatile(snapshot.time_enabled);
            core::ptr::addr_of_mut!((*header).time_running).write_volatile(snapshot.time_running);
        }
        fence(Ordering::Release);
        sequence.store(odd.wrapping_add(1), Ordering::Release);
    }

    fn physical_address(&self) -> PhysAddr {
        self.physical_address
    }
}

/// Weak event-side publication for at most one live VMA.
#[derive(Debug)]
pub(super) struct RdpmcMapping {
    page: RawSpinLock<Option<Weak<PerfRdpmcPage>>>,
}

impl RdpmcMapping {
    pub(super) const fn new() -> Self {
        Self {
            page: RawSpinLock::new(None),
        }
    }

    /// Allocates and publishes a new inactive page.
    pub(super) fn install(
        &self,
        len: usize,
        initial: RdpmcSnapshot,
    ) -> crate::StarryResult<Arc<PerfRdpmcPage>> {
        // Mapping more than the allocated metadata page would expose unrelated
        // adjacent physical memory through a shared linear mapping.
        if len != PAGE_SIZE_4K {
            return Err(crate::StarryError::InvalidInput);
        }
        let page = PerfRdpmcPage::allocate(initial)?;
        let mut published = self.page.lock_irqsave();
        if published.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(crate::StarryError::ResourceBusy);
        }
        *published = Some(Arc::downgrade(&page));
        Ok(page)
    }

    /// Withdraws a page whose mmap transaction failed before VMA publication.
    pub(super) fn withdraw(&self, page: &Arc<PerfRdpmcPage>) {
        let mut published = self.page.lock_irqsave();
        if published
            .as_ref()
            .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(page)))
        {
            published.take();
        }
    }

    pub(super) fn publish_active(&self, snapshot: RdpmcSnapshot) {
        if let Some(page) = self.page.lock_irqsave().as_ref().and_then(Weak::upgrade) {
            page.publish(snapshot);
        }
    }

    pub(super) fn publish_inactive(&self, snapshot: RdpmcSnapshot) {
        if let Some(page) = self.page.lock_irqsave().as_ref().and_then(Weak::upgrade) {
            page.publish(snapshot);
        }
    }
}

pub(super) fn mapping_result(page: Arc<PerfRdpmcPage>) -> (PhysAddr, Arc<dyn Any + Send + Sync>) {
    let physical_address = page.physical_address();
    let anchor: Arc<dyn Any + Send + Sync> = page;
    (physical_address, anchor)
}
