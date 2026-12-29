use alloc::{boxed::Box, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicUsize, Ordering},
};

use dma_api::DeviceDma;

use crate::{RknpuError, ioctrl::RknpuMemSync};

/// Resolved CPU and device view of one GEM handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GemBufferInfo {
    /// CPU-visible virtual base address of the buffer.
    pub obj_addr: usize,
    /// Device-visible DMA or physical base address of the buffer.
    pub dma_addr: u64,
    /// Buffer length in bytes.
    pub size: usize,
}

// These are resource policy limits, not RK3588 hardware limits. Charge full
// pages, and leave room for other users of the shared contiguous DMA allocator.
const MAX_ALLOCATION_BYTES: usize = 64 * 1024 * 1024;
const MAX_OWNER_BYTES: usize = 256 * 1024 * 1024;
const MAX_OWNER_OBJECTS: usize = 1024;
const MAX_DEVICE_BYTES: usize = 512 * 1024 * 1024;
const MAX_DEVICE_OBJECTS: usize = 4096;

/// Allocation account for one open file description. Share this account across
/// dup/fork; create a new account for each independent open. Outstanding GEM
/// backing retains the account even after its file or handle has been closed.
/// Imported buffers retain their exporter's allocation account unchanged.
pub struct GemOwner {
    usage: Arc<GemUsage>,
}

impl Default for GemOwner {
    fn default() -> Self {
        Self {
            usage: Arc::new(GemUsage::new(MAX_OWNER_BYTES, MAX_OWNER_OBJECTS)),
        }
    }
}

struct GemUsage {
    bytes: AtomicUsize,
    objects: AtomicUsize,
    max_bytes: usize,
    max_objects: usize,
}

impl GemUsage {
    fn new(max_bytes: usize, max_objects: usize) -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            objects: AtomicUsize::new(0),
            max_bytes,
            max_objects,
        }
    }

    fn reserve(self: &Arc<Self>, bytes: usize) -> Result<GemCharge, RknpuError> {
        // These atomics only account resources; Arc and the pool's exclusive
        // borrow publish buffers. Reserve each independent limit before DMA
        // allocation. A partial reservation is conservative and rolls back on
        // failure; it can never admit usage beyond either limit.
        self.objects
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(1).filter(|next| *next <= self.max_objects)
            })
            .map_err(|_| RknpuError::OutOfMemory)?;
        if self
            .bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|next| *next <= self.max_bytes)
            })
            .is_err()
        {
            self.objects.fetch_sub(1, Ordering::Relaxed);
            return Err(RknpuError::OutOfMemory);
        }
        Ok(GemCharge {
            usage: self.clone(),
            bytes,
        })
    }
}

struct GemCharge {
    usage: Arc<GemUsage>,
    bytes: usize,
}

impl Drop for GemCharge {
    fn drop(&mut self) {
        self.usage.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
        self.usage.objects.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Both charges follow the allocation through every export, job and VMA.
pub struct GemReservation {
    owner: GemCharge,
    _device: GemCharge,
}

impl GemReservation {
    fn new(
        owner: &GemOwner,
        device: &Arc<GemUsage>,
        size: usize,
        page_size: usize,
    ) -> Result<Self, RknpuError> {
        let bytes = page_align_size(size, page_size)?;
        if bytes == 0 {
            return Err(RknpuError::InvalidParameter);
        }
        if bytes > MAX_ALLOCATION_BYTES {
            return Err(RknpuError::OutOfMemory);
        }
        Ok(Self {
            owner: owner.usage.reserve(bytes)?,
            _device: device.reserve(bytes)?,
        })
    }

    /// Page-aligned byte size charged to both the owner and the device.
    pub fn bytes(&self) -> usize {
        self.owner.bytes
    }
}

/// Storage exported by a dma-buf owner. The same object describes its mmap
/// attributes, synchronizes CPU access and pins its mapping during execution.
///
/// # Safety
/// The returned addresses must describe the same live contiguous allocation
/// for the lifetime of this owner. The access guard must reserve that storage
/// for the specified device, and release it only on drop after DMA stops.
pub unsafe trait GemImport: Any + Send + Sync {
    /// Current CPU and device view of the whole buffer, which keeps the same
    /// live allocation for the lifetime of this owner.
    fn info(&self) -> GemBufferInfo;
    /// Reserves the buffer for one device execution and returns a guard that
    /// holds the reservation until it drops. `dma` is the device that will
    /// reach the buffer, and acquisition fails when the buffer cannot be
    /// made accessible in its scope or is already reserved.
    fn begin_access(&self, dma: &DeviceDma) -> Result<Box<dyn Send + Sync>, RknpuError>;
    /// Runs the cache maintenance of whole-buffer CPU access. `end` is `true`
    /// when CPU ownership ends and dirty CPU lines must be cleaned for the
    /// device, and `false` when CPU access resumes and the CPU must observe
    /// what the device wrote.
    fn sync_cpu(&self, end: bool);
}

/// Device-wide registry of owned and imported GEM buffers.
pub struct GemPool {
    dma: DeviceDma,
    pool: BTreeMap<u32, Arc<dyn GemImport>>,
    handle_counter: u32,
    usage: Arc<GemUsage>,
}

impl GemPool {
    /// Creates an empty GEM pool backed by `dma` with per-device quotas.
    pub fn new(dma: DeviceDma) -> Self {
        GemPool {
            dma,
            pool: BTreeMap::new(),
            handle_counter: 1,
            usage: Arc::new(GemUsage::new(MAX_DEVICE_BYTES, MAX_DEVICE_OBJECTS)),
        }
    }

    fn next_handle(&mut self) -> u32 {
        let handle = self.handle_counter;
        self.handle_counter = self.handle_counter.wrapping_add(1);
        handle
    }

    /// Reserves `size` bytes against both the owner and the device quota,
    /// rounded up to whole pages.
    ///
    /// Fails with [`RknpuError::InvalidParameter`] for a zero-sized request
    /// and with [`RknpuError::OutOfMemory`] when the per-allocation limit or
    /// either quota would be exceeded.
    pub fn reserve(&self, owner: &GemOwner, size: usize) -> Result<GemReservation, RknpuError> {
        GemReservation::new(owner, &self.usage, size, self.dma.page_size())
    }

    /// Import the owner itself, so an mmap cannot acquire different
    /// cache attributes or a longer lifetime than the underlying pages.
    pub fn import(&mut self, owner: Arc<dyn GemImport>) -> u32 {
        let handle = self.next_handle();
        self.pool.insert(handle, owner);
        handle
    }

    /// Raw task descriptors do not enumerate the handles they reference.
    /// Reserve each distinct imported allocation once before publication.
    pub fn begin_imports(&self) -> Result<Vec<Box<dyn Send + Sync>>, RknpuError> {
        let mut active = BTreeMap::new();
        for owner in self.pool.values() {
            let address = owner.info().dma_addr;
            if let alloc::collections::btree_map::Entry::Vacant(slot) = active.entry(address) {
                slot.insert(owner.begin_access(&self.dma)?);
            }
        }
        Ok(active.into_values().collect())
    }

    /// Looks up `handle` and returns its addresses and size.
    ///
    /// Returns `None` when the handle is not registered or has been destroyed.
    pub fn get_buffer_info(&self, handle: u32) -> Option<GemBufferInfo> {
        self.pool.get(&handle).map(|buffer| buffer.info())
    }

    /// A lifetime retainer for the buffer backing `handle`. Cloning the returned
    /// `Arc` keeps the physical pages alive independent of the pool, so a mapping
    /// (card1 `mmap` / PRIME export) can outlive a `destroy` without dangling.
    ///
    /// Returns `None` when the handle is not registered or has been destroyed.
    pub fn buffer_retainer(&self, handle: u32) -> Option<Arc<dyn Any + Send + Sync>> {
        Some(self.pool.get(&handle)?.clone())
    }

    /// Get the physical address and size of the memory object.
    pub fn get_phys_addr_and_size(&self, handle: u32) -> Option<(u64, usize)> {
        self.get_buffer_info(handle)
            .map(|info| (info.dma_addr, info.size))
    }

    /// Get the CPU-visible virtual address and size of the memory object.
    pub fn get_obj_addr_and_size(&self, handle: u32) -> Option<(usize, usize)> {
        self.get_buffer_info(handle)
            .map(|info| (info.obj_addr, info.size))
    }

    /// Synchronizes a byte range of the GEM buffer containing `args.obj_addr`.
    ///
    /// `args.offset` is added to the offset of `args.obj_addr` within its
    /// buffer. A zero `args.size` selects the remainder of that buffer. Flag
    /// bit 0 prepares the range for device access and bit 1 completes device
    /// writes for CPU access; imported buffers are coherent and require no
    /// cache maintenance. Returns [`RknpuError::InvalidHandle`] when no buffer
    /// contains `args.obj_addr`, or [`RknpuError::InvalidParameter`] for owned
    /// buffers when the resolved range is out of bounds.
    pub fn sync(&mut self, args: &mut RknpuMemSync) -> Result<(), RknpuError> {
        const RKNPU_MEM_SYNC_TO_DEVICE: u32 = 1 << 0;
        const RKNPU_MEM_SYNC_FROM_DEVICE: u32 = 1 << 1;

        // Locate the buffer whose CPU range covers `args.obj_addr`.
        for buffer in self.pool.values() {
            let info = buffer.info();
            let Some(relative) = args.obj_addr.checked_sub(info.obj_addr as u64) else {
                continue;
            };
            if relative >= info.size as u64 {
                continue;
            }
            let offset = relative
                .checked_add(args.offset)
                .ok_or(RknpuError::InvalidParameter)?;
            if offset > info.size as u64 || args.size > info.size as u64 - offset {
                return Err(RknpuError::InvalidParameter);
            }
            if args.flags & RKNPU_MEM_SYNC_TO_DEVICE != 0 {
                buffer.sync_cpu(true);
            }
            if args.flags & RKNPU_MEM_SYNC_FROM_DEVICE != 0 {
                buffer.sync_cpu(false);
            }
            return Ok(());
        }
        Err(RknpuError::InvalidHandle)
    }

    /// Removes `handle` from the pool; destroying an unknown handle is a no-op.
    ///
    /// Owned backing remains alive while a mapping or retainer still pins it.
    pub fn destroy(&mut self, handle: u32) {
        self.pool.remove(&handle);
    }
}

fn page_align_size(size: usize, page_size: usize) -> Result<usize, RknpuError> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(RknpuError::InvalidParameter);
    }
    size.checked_add(page_size - 1)
        .map(|size| size & !(page_size - 1))
        .ok_or(RknpuError::InvalidParameter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_gem_backing_is_page_aligned_before_mmap_export() {
        assert_eq!(page_align_size(0x1000, 0x1000), Ok(0x1000));
        assert_eq!(page_align_size(0x1001, 0x1000), Ok(0x2000));
        assert_eq!(page_align_size(0, 0x1000), Ok(0));
        assert_eq!(
            page_align_size(usize::MAX, 0x1000),
            Err(RknpuError::InvalidParameter)
        );
        assert_eq!(
            page_align_size(0x1001, 0),
            Err(RknpuError::InvalidParameter)
        );
    }

    #[test]
    fn reservation_follows_exports_and_rolls_back_partial_charges() {
        let owner = GemOwner {
            usage: Arc::new(GemUsage::new(8192, 1)),
        };
        let other = GemOwner::default();
        let device = Arc::new(GemUsage::new(8192, 2));
        let reserve = |file, bytes| GemReservation::new(file, &device, bytes, 4096);
        assert!(matches!(
            reserve(&owner, 0),
            Err(RknpuError::InvalidParameter)
        ));
        assert!(matches!(
            reserve(&other, MAX_ALLOCATION_BYTES + 1),
            Err(RknpuError::OutOfMemory)
        ));
        let handle = Arc::new(reserve(&owner, 4097).unwrap());
        let export = handle.clone();
        drop(handle);
        assert_eq!(export.bytes(), 8192);
        assert!(matches!(reserve(&owner, 1), Err(RknpuError::OutOfMemory)));
        assert!(matches!(reserve(&other, 1), Err(RknpuError::OutOfMemory)));
        assert_eq!(other.usage.objects.load(Ordering::Relaxed), 0);
        assert_eq!(other.usage.bytes.load(Ordering::Relaxed), 0);
        drop(export);
        let _again = reserve(&owner, 8192).unwrap();
    }
}
