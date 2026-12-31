//! Shared write-back storage for coherent display and render devices.

use alloc::sync::Arc;
use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};
use ax_mm::SharedBuffer;
use axklib::dma::DirectPagePlan;
use dma_api::{
    DeviceDma, DmaAccessError, DmaCoherency, DmaDirection, DmaDomainId, DmaError, DmaMapping,
};
use rdif_display::transaction::DisplayError;

/// An owner of CPU-mappable framebuffer pages. CPU and GPU use compatible
/// cacheable mappings. The contents are shared bytes, not a Rust slice.
pub struct SharedFramebuffer {
    /// The write-back pages behind the addresses below.
    ///
    /// Kept here as well as in the DMA attachment, because a userspace VMA, its
    /// TLB entries and the boot console keep using these addresses after every
    /// DMA mapping of the same bytes is released.
    storage: Arc<SharedBuffer>,
    /// First physical address of the whole page-aligned allocation.
    physical_start: PhysAddr,
    /// Kernel address of the first page, kept as an address value so the owner
    /// stays `Send + Sync`. The accessor hands out a raw pointer, never a slice.
    cpu: VirtAddr,
}

impl SharedFramebuffer {
    pub(super) fn allocate(
        dma: &DeviceDma,
        bytes: NonZeroUsize,
        initialize: impl FnOnce(&Self),
    ) -> Result<(Arc<Self>, DmaMapping), DisplayError> {
        let framebuffer = Self::allocate_storage(dma, bytes)?;
        initialize(&framebuffer);
        let storage = &framebuffer.storage;
        // The attachment is built by the owner of the same pages, so it reports
        // this exact capability and the sole storage gate. The display pool
        // therefore imports one registration scope, not a re-derived one.
        let mapping = storage
            .attach(dma, DmaDirection::ToDevice)
            .map_err(|error| match error {
                DmaAccessError::Dma(DmaError::NoMemory) => DisplayError::OutOfMemory,
                _ => DisplayError::Unsupported,
            })?;
        Ok((framebuffer, mapping))
    }

    pub(super) fn allocate_storage(
        dma: &DeviceDma,
        bytes: NonZeroUsize,
    ) -> Result<Arc<Self>, DisplayError> {
        let info = dma.info();
        // Scanout of write-back pages needs a coherent direct device: no
        // streaming ownership transition covers it, and a non-cacheable or
        // translated alias is not something this path has proven.
        if info.domain() != DmaDomainId::Direct || info.coherency() != DmaCoherency::Coherent {
            return Err(DisplayError::Unsupported);
        }
        // The binding, not the allocator, decides where the pages may live. A
        // binding that reports no verified window cannot place them, so the
        // request is refused instead of assuming an identity window or moving
        // the bytes through a bounce buffer.
        let (windows, constraints) = dma
            .direct_placement(bytes)
            .map_err(|_| DisplayError::Unsupported)?;
        // One whole-page, physically contiguous run, aligned to both the layout
        // and the device, planned inside the device's own window.
        let layout = Layout::from_size_align(bytes.get(), PAGE_SIZE_4K)
            .map_err(|_| DisplayError::InvalidImage)?;
        // A plan the binding cannot express is a device limitation for this
        // mode, not a broken boot: report it as unavailable instead of failing
        // the whole native display.
        let plan = DirectPagePlan::new(windows, constraints, layout)
            .map_err(|_| DisplayError::Unsupported)?;
        // The planner hands over the owner of the pages; nothing has published
        // their addresses yet.
        let (pages, _) = plan.allocate().map_err(|_| DisplayError::OutOfMemory)?;
        // SAFETY: the pages come straight from this allocation, so no page table,
        // device mapping or other consumer has seen their addresses, and they are
        // ordinary write-back allocator frames whose kernel direct map already
        // carries the canonical attributes this owner reports. They are zeroed
        // before any address leaves the owner.
        let storage = unsafe { SharedBuffer::from_fresh_pages(pages, bytes) }
            .map_err(|_| DisplayError::OutOfMemory)?;
        Self::from_storage(storage)
    }

    /// Ordinary write-back pages never attached to a DMA requester.
    pub fn cpu_only(bytes: NonZeroUsize) -> Result<Arc<Self>, super::DisplayError> {
        let count = NonZeroUsize::new(bytes.get().div_ceil(PAGE_SIZE_4K))
            .ok_or(super::DisplayError::InvalidState)?;
        let pages = ax_alloc::PageRequest::contiguous(count, ax_alloc::UsageKind::VirtMem);
        let storage = SharedBuffer::allocate(pages, bytes, dma_api::CpuMemoryType::WriteBack)
            .map_err(|_| super::DisplayError::NotAvailable)?;
        Self::from_storage(storage).map_err(|_| super::DisplayError::NotAvailable)
    }

    fn from_storage(storage: SharedBuffer) -> Result<Arc<Self>, DisplayError> {
        let storage = Arc::try_new(storage).map_err(|_| DisplayError::OutOfMemory)?;
        // The planned request is contiguous, so the whole mapping is one run and
        // its first address describes every page of it.
        let segment = storage
            .contiguous_segment()
            .ok_or(DisplayError::OutOfMemory)?;
        Arc::try_new(Self {
            physical_start: segment.physical_start,
            cpu: segment.virtual_start,
            storage,
        })
        .map_err(|_| DisplayError::OutOfMemory)
    }

    /// The range to map with normal cacheable CPU attributes. Keep an owner
    /// reference until the VMA, all its aliases, and their TLB entries retire.
    pub fn physical(&self) -> PhysAddrRange {
        // `physical_start` and the owner's mapping length describe the same run:
        // the constructor checked the contiguous segment of the whole mapping.
        PhysAddrRange::from_start_size(self.physical_start, self.storage.mapped_len())
    }

    /// The page owner behind [`Self::physical`] and [`Self::cpu_address`].
    ///
    /// A consumer that publishes those addresses in another address space keeps
    /// this owner for as long as the last alias can still reach the bytes,
    /// including a page-table entry and its TLB retirement. The owner supplies
    /// the extent and the cache attributes; this accessor adds no second owner
    /// and no other view of the same pages.
    pub fn shared_buffer(&self) -> Arc<SharedBuffer> {
        Arc::clone(&self.storage)
    }

    /// A raw kernel CPU address of the retained shared bytes. Only use it
    /// with bounded operations that support concurrent external accesses.
    /// Do not form Rust references or slices of this storage.
    pub fn cpu_address(&self) -> NonNull<u8> {
        NonNull::new(self.cpu.as_usize() as *mut u8)
            .expect("a retained page run has a non-null kernel address")
    }
}

impl rdif_display::transaction::CpuImage for SharedFramebuffer {
    fn byte_len(&self) -> usize {
        self.storage.len().get()
    }
    fn read_pixels(&self, start: usize, out: &mut [u32]) {
        let count = out.len().min((self.byte_len() / 4).saturating_sub(start));
        let (visible, padding) = out.split_at_mut(count);
        padding.fill(0);
        let src = self.cpu_address().as_ptr().cast::<u32>();
        for (i, pixel) in visible.iter_mut().enumerate() {
            // SAFETY: The retained aligned page run covers the validated span.
            // Shared mappings may change between volatile loads. No Rust
            // reference or slice is formed over the externally writable data.
            *pixel = unsafe { src.add(start + i).read_volatile() };
        }
    }
    fn read_pixel(&self, index: usize) -> u32 {
        if index >= self.byte_len() / 4 {
            return 0;
        }
        // SAFETY: the retained contiguous page run is naturally aligned and
        // covers this pixel. Read shared bytes without borrowing the mapping.
        unsafe {
            self.cpu_address()
                .as_ptr()
                .cast::<u32>()
                .add(index)
                .read_volatile()
        }
    }
}
