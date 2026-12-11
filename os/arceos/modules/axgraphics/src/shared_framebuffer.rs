//! CPU-mappable storage for a hardware-coherent native boot display.

use alloc::{boxed::Box, sync::Arc};
use core::{num::NonZeroUsize, ptr::NonNull};

use ax_driver::display::GraphicsOwner;
use ax_memory_addr::{PhysAddrRange, VirtAddr};
use dma_api::{
    CoherentArray, CpuMemoryType, DeviceDma, DmaCoherency, DmaDirection, DmaDomainId, DmaMapping,
    DmaMemoryAccess, DmaSegment, DmaSharedMappingBacking,
};
use rdif_display::transaction::DisplayError;

/// An owner of CPU-mappable framebuffer pages. CPU and GPU use compatible
/// cacheable mappings. The contents are shared bytes, not a Rust slice.
pub struct SharedFramebuffer {
    data: CoherentArray<u8>,
    physical: PhysAddrRange,
    gate: Arc<DmaMemoryAccess>,
}

struct BootUploadMemory {
    owner: Arc<SharedFramebuffer>,
    segments: [DmaSegment; 1],
}

impl SharedFramebuffer {
    pub(super) fn allocate(
        owner: &dyn GraphicsOwner,
        dma: &DeviceDma,
        bytes: NonZeroUsize,
    ) -> Result<(Arc<Self>, DmaMapping), DisplayError> {
        let info = dma.info();
        // The alias allocator on non-snooping platforms retains a cached
        // direct map. Do not expose those pages as shared device memory.
        if info.domain() != DmaDomainId::Direct || info.coherency() != DmaCoherency::Coherent {
            return Err(DisplayError::Unsupported);
        }
        let page_size = dma.page_size();
        let length = bytes
            .get()
            .checked_next_multiple_of(page_size)
            .and_then(NonZeroUsize::new)
            .ok_or(DisplayError::InvalidImage)?;
        let data = dma
            .coherent_array_zero_with_align(length.get(), page_size)
            .map_err(|_| DisplayError::OutOfMemory)?;
        let phys = ax_hal::mem::virt_to_phys(VirtAddr::from(data.as_ptr().as_ptr() as usize));
        if data.dma_addr().as_u64() != phys.as_usize() as u64 {
            return Err(DisplayError::InvalidImage);
        }
        let physical = PhysAddrRange::from_start_size(phys, length.get());
        let segments = [DmaSegment::new(data.dma_addr(), length)];
        let storage = Arc::new(Self {
            data,
            physical,
            gate: Arc::default(),
        });
        let backing = Box::new(BootUploadMemory {
            owner: storage.clone(),
            segments,
        });
        // SAFETY: `dma` came from this exact graphics registration. Its
        // coherent direct allocation covers the checked physical range.
        // This private source is its only DMA import. Its published CPU
        // mappings are cacheable normal memory and never create Rust slices.
        let mapping = unsafe { owner.import_shared_display_mapping(backing) }?;
        Ok((storage, mapping))
    }

    /// The range to map with normal cacheable CPU attributes. Keep an owner
    /// reference until the VMA, all its aliases, and their TLB entries retire.
    pub fn physical(&self) -> PhysAddrRange {
        self.physical
    }

    /// A raw kernel CPU address of the retained shared bytes. Only use it
    /// with bounded operations that support concurrent external accesses.
    /// Do not form Rust references or slices of this storage.
    pub fn cpu_address(&self) -> NonNull<u8> {
        self.data.as_ptr()
    }
}

// SAFETY: The coherent direct allocation is retained by the storage Arc.
// The physical range was checked against its device address. This owner
// uses normal cacheable CPU aliases, exposes no Rust byte borrows, and passes
// device access through the matching display pool and the sole storage gate.
unsafe impl DmaSharedMappingBacking for BootUploadMemory {
    fn domain_id(&self) -> DmaDomainId {
        DmaDomainId::Direct
    }

    fn cpu_memory_type(&self) -> CpuMemoryType {
        // `SharedFramebuffer::allocate` accepts only a coherent direct device,
        // so these write-back pages and the display already observe each
        // other and the derived maintenance is `NoneRequired`.
        CpuMemoryType::WriteBack
    }

    fn direction(&self) -> DmaDirection {
        DmaDirection::ToDevice
    }

    fn segments(&self) -> &[DmaSegment] {
        &self.segments
    }

    fn access_gate(&self) -> &Arc<DmaMemoryAccess> {
        &self.owner.gate
    }

    unsafe fn sync_for_device(&self, _direction: DmaDirection) {
        // Deliberately empty. The coherent allocation above is the object's
        // own cacheable memory, the registered device was proved
        // hardware-coherent, and the derived maintenance is therefore
        // `NoneRequired`, so this hook is never reached. A fence here would not
        // be cache maintenance; publishing a scanout still needs the driver's
        // own publication barrier and completion evidence.
    }

    unsafe fn sync_for_cpu(&self, _direction: DmaDirection) {
        // Deliberately empty for the same reason as `sync_for_device`: these
        // pages stay coherent with the display, so ending an epoch needs no
        // invalidate and the driver keeps its own completion barrier.
    }
}
