use core::{alloc::Layout, ptr::NonNull};

use rdif_iommu::IommuError;

/// Physical page-table memory used by a Rockchip IOMMU v2 walker.
///
/// # Safety
///
/// Implementations must return a stable, physically contiguous region at least
/// `layout.size()` bytes long and aligned in both CPU and physical address
/// spaces to `layout.align()`. The allocation must remain live and unaliased
/// until `deallocate` is called. [`PhysicalMemory::sync_for_device`] must make
/// prior CPU writes inside `[ptr, ptr + len)` visible to the IOMMU page-table
/// walker (for example, a data-cache clean to the point of coherency followed
/// by a memory barrier on non-coherent hardware).
pub unsafe trait PhysicalMemory: Send + Sync {
    /// Allocates physically contiguous page-table memory satisfying `layout`.
    fn allocate(&'static self, layout: Layout) -> Result<PhysicalRegion, IommuError>;

    /// Makes CPU writes in `[ptr, ptr + len)` visible to the IOMMU walker.
    fn sync_for_device(&self, ptr: NonNull<u8>, len: usize);

    /// Releases a previously allocated region.
    ///
    /// # Safety
    ///
    /// `ptr`, `physical`, and `layout` must match one live allocation returned
    /// by this provider and may be released only once, after every IOMMU bank
    /// has stopped walking the region.
    unsafe fn deallocate(&self, ptr: NonNull<u8>, physical: u64, layout: Layout);
}

/// Owned page-table allocation kept alive while any IOMMU bank may walk it.
pub struct PhysicalRegion {
    ptr: NonNull<u8>,
    physical: u64,
    layout: Layout,
    owner: &'static dyn PhysicalMemory,
}

impl PhysicalRegion {
    /// Constructs an owned region, zeroing it and syncing the zeroed bytes for
    /// the IOMMU walker before returning.
    ///
    /// # Safety
    ///
    /// The pointer and physical range must satisfy [`PhysicalMemory`]'s
    /// contract and identify one unique live allocation owned by `owner`.
    pub unsafe fn new(
        ptr: NonNull<u8>,
        physical: u64,
        layout: Layout,
        owner: &'static dyn PhysicalMemory,
    ) -> Self {
        // SAFETY: the caller guarantees exclusive writable ownership of
        // `layout.size()` live bytes starting at `ptr`.
        unsafe { core::ptr::write_bytes(ptr.as_ptr(), 0, layout.size()) };
        owner.sync_for_device(ptr, layout.size());
        Self {
            ptr,
            physical,
            layout,
            owner,
        }
    }

    /// Returns the physical base address of this allocation.
    pub const fn physical(&self) -> u64 {
        self.physical
    }

    /// Returns the allocation size in bytes.
    pub const fn len(&self) -> usize {
        self.layout.size()
    }

    /// Returns whether the allocation has zero length.
    pub const fn is_empty(&self) -> bool {
        self.layout.size() == 0
    }

    /// Reads one little-endian 32-bit descriptor slot.
    pub(crate) fn read_u32(&self, index: usize) -> u32 {
        assert!(index < self.layout.size() / core::mem::size_of::<u32>());
        // SAFETY: `index` is checked against the aligned `layout.size()` bytes
        // owned exclusively by `self`.
        u32::from_le(unsafe {
            core::ptr::read_volatile(self.ptr.as_ptr().cast::<u32>().add(index))
        })
    }

    /// Writes one little-endian 32-bit descriptor slot and syncs it to the
    /// IOMMU walker.
    pub(crate) fn write_u32_and_sync(&self, index: usize, value: u32) {
        let entry_size = core::mem::size_of::<u32>();
        assert!(index < self.layout.size() / entry_size);
        // SAFETY: `index` is in bounds of the aligned, uniquely owned table
        // allocation; `entry_ptr` points at the exact slot just written.
        let entry_ptr = unsafe {
            let slot = self.ptr.as_ptr().cast::<u32>().add(index);
            core::ptr::write_volatile(slot, value.to_le());
            NonNull::new_unchecked(slot.cast::<u8>())
        };
        self.owner.sync_for_device(entry_ptr, entry_size);
    }

    /// Writes a contiguous run of little-endian 32-bit descriptor slots and
    /// syncs the entire modified span once.
    pub(crate) fn write_u32_range_and_sync(
        &self,
        start_index: usize,
        count: usize,
        mut value_for: impl FnMut(usize) -> u32,
    ) {
        if count == 0 {
            return;
        }
        let entry_size = core::mem::size_of::<u32>();
        let end = start_index
            .checked_add(count)
            .expect("descriptor range overflow");
        assert!(end <= self.layout.size() / entry_size);
        // SAFETY: `[start_index, end)` is checked against the aligned,
        // uniquely owned table allocation; `range_ptr` covers `count * 4` bytes.
        let range_ptr = unsafe {
            let base = self.ptr.as_ptr().cast::<u32>().add(start_index);
            for offset in 0..count {
                core::ptr::write_volatile(base.add(offset), value_for(offset).to_le());
            }
            NonNull::new_unchecked(base.cast::<u8>())
        };
        self.owner.sync_for_device(range_ptr, count * entry_size);
    }
}

// SAFETY: the backing allocation is stable and movable across CPUs. All table
// mutations require exclusive `&mut RockchipIommu` access serialized by the
// adapter, and every write is synced through `PhysicalMemory::sync_for_device`.
unsafe impl Send for PhysicalRegion {}

impl Drop for PhysicalRegion {
    fn drop(&mut self) {
        // SAFETY: `PhysicalRegion` is the sole owner of this allocation and is
        // only dropped when `RockchipIommu` proves no bank can still walk it.
        unsafe { self.owner.deallocate(self.ptr, self.physical, self.layout) };
    }
}
