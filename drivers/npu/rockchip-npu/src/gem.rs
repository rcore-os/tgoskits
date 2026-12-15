use alloc::{boxed::Box, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicUsize, Ordering},
};

use dma_api::{ContiguousArray, DeviceDma, DmaDirection};

use crate::{
    RknpuError,
    ioctrl::{RknpuMemCreate, RknpuMemSync},
};

const RKNPU_MEM_CACHEABLE: u32 = 1 << 1;
const RKNPU_MEM_WRITE_COMBINE: u32 = 1 << 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GemCachePolicy {
    NonCacheable,
    Cacheable,
    WriteCombine,
}

impl GemCachePolicy {
    /// Translate the actual backing policy into the RKNPU memory ABI.
    pub const fn flags(self) -> u32 {
        match self {
            Self::Cacheable => RKNPU_MEM_CACHEABLE,
            Self::NonCacheable => 0,
            Self::WriteCombine => RKNPU_MEM_WRITE_COMBINE,
        }
    }

    fn from_flags(flags: u32) -> Self {
        if flags & RKNPU_MEM_CACHEABLE != 0 {
            Self::Cacheable
        } else if flags & RKNPU_MEM_WRITE_COMBINE != 0 {
            Self::WriteCombine
        } else {
            Self::NonCacheable
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GemBufferInfo {
    pub obj_addr: usize,
    pub dma_addr: u64,
    pub size: usize,
    pub flags: u32,
    pub cache_policy: GemCachePolicy,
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

struct OwnedGem {
    // Declaration order matters: release the DMA allocation before making its
    // quota available again. Mappings and PRIME exports retain this entire
    // object, so removing a handle cannot hide still-pinned DMA memory.
    data: ContiguousArray<u8>,
    _owner_charge: GemCharge,
    _device_charge: GemCharge,
}

impl core::ops::Deref for OwnedGem {
    type Target = ContiguousArray<u8>;

    fn deref(&self) -> &Self::Target {
        &self.data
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
    fn info(&self) -> GemBufferInfo;
    fn begin_access(&self, dma: &DeviceDma) -> Result<Box<dyn Send + Sync>, RknpuError>;
    fn sync_cpu(&self, end: bool);
}

/// A GEM handle's backing: either allocated by this pool, or imported by fd.
///
/// Owned allocations live behind an `Arc` so a live mapping (card1 `mmap` /
/// PRIME export) can pin them past a `destroy`, avoiding a use-after-free.
enum GemBuffer {
    Owned { data: Arc<OwnedGem>, flags: u32 },
    Imported(Arc<dyn GemImport>),
}

pub struct GemPool {
    dma: DeviceDma,
    pool: BTreeMap<u32, GemBuffer>,
    handle_counter: u32,
    usage: Arc<GemUsage>,
}

impl GemPool {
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

    /// Allocate page-rounded DMA backing charged to the file and device until
    /// the last handle, mapping, or PRIME retainer drops. Zero/overflowing sizes
    /// are invalid; allocation and quota exhaustion return `OutOfMemory`.
    pub fn create(
        &mut self,
        owner: &GemOwner,
        args: &mut RknpuMemCreate,
    ) -> Result<(), RknpuError> {
        let requested_size =
            usize::try_from(args.size).map_err(|_| RknpuError::InvalidParameter)?;
        // Owned GEMs are exposed through mmap as device mappings. Allocate and
        // zero the complete final page so that mmap never publishes bytes past
        // the initialized DMA backing. Imported buffers keep their exact size
        // and are capped to complete pages by the mmap path.
        let allocation_size = page_align_size(requested_size, self.dma.page_size())?;
        if allocation_size == 0 {
            return Err(RknpuError::InvalidParameter);
        }
        if allocation_size > MAX_ALLOCATION_BYTES {
            return Err(RknpuError::OutOfMemory);
        }
        let owner_charge = owner.usage.reserve(allocation_size)?;
        let device_charge = self.usage.reserve(allocation_size)?;
        let data = self
            .dma
            .contiguous_array_zero_with_align::<u8>(
                allocation_size,
                0x1000,
                DmaDirection::Bidirectional,
            )
            .map_err(|error| match error {
                dma_api::DmaError::NoMemory => RknpuError::OutOfMemory,
                _ => RknpuError::DmaError,
            })?;

        let handle = self.next_handle();

        args.handle = handle;
        args.sram_size = data.len() as _;
        args.dma_addr = data.dma_addr().as_u64();
        args.obj_addr = data.as_ptr().as_ptr() as _;
        self.pool.insert(
            args.handle,
            GemBuffer::Owned {
                data: Arc::new(OwnedGem {
                    data,
                    _owner_charge: owner_charge,
                    _device_charge: device_charge,
                }),
                flags: args.flags,
            },
        );
        Ok(())
    }

    /// Import the owner itself, so an mmap cannot acquire different
    /// cache attributes or a longer lifetime than the underlying pages.
    pub fn import(&mut self, owner: Arc<dyn GemImport>) -> u32 {
        let handle = self.next_handle();
        self.pool.insert(handle, GemBuffer::Imported(owner));
        handle
    }

    /// Raw task descriptors do not enumerate the handles they reference.
    /// Reserve each distinct imported allocation once before publication.
    pub fn begin_imports(&self) -> Result<Vec<Box<dyn Send + Sync>>, RknpuError> {
        let mut active = BTreeMap::new();
        for buffer in self.pool.values() {
            if let GemBuffer::Imported(owner) = buffer {
                let address = owner.info().dma_addr;
                if let alloc::collections::btree_map::Entry::Vacant(slot) = active.entry(address) {
                    slot.insert(owner.begin_access(&self.dma)?);
                }
            }
        }
        Ok(active.into_values().collect())
    }

    pub fn get_buffer_info(&self, handle: u32) -> Option<GemBufferInfo> {
        self.pool.get(&handle).map(|buffer| match buffer {
            GemBuffer::Owned { data, flags } => GemBufferInfo {
                obj_addr: data.as_ptr().as_ptr() as usize,
                dma_addr: data.dma_addr().as_u64(),
                size: data.len(),
                flags: *flags,
                cache_policy: GemCachePolicy::from_flags(*flags),
            },
            GemBuffer::Imported(buffer) => buffer.info(),
        })
    }

    /// A lifetime retainer for the buffer backing `handle`. Cloning the returned
    /// `Arc` keeps the physical pages alive independent of the pool, so a mapping
    /// (card1 `mmap` / PRIME export) can outlive a `destroy` without dangling.
    pub fn buffer_retainer(&self, handle: u32) -> Option<Arc<dyn Any + Send + Sync>> {
        self.pool.get(&handle).map(|buffer| match buffer {
            GemBuffer::Owned { data, .. } => data.clone() as Arc<dyn Any + Send + Sync>,
            GemBuffer::Imported(buffer) => buffer.clone() as Arc<dyn Any + Send + Sync>,
        })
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

    pub fn sync(&mut self, args: &mut RknpuMemSync) -> Result<(), RknpuError> {
        const RKNPU_MEM_SYNC_TO_DEVICE: u32 = 1 << 0;
        const RKNPU_MEM_SYNC_FROM_DEVICE: u32 = 1 << 1;

        // Locate the buffer whose CPU range covers `args.obj_addr`.
        for buffer in self.pool.values_mut() {
            match buffer {
                GemBuffer::Owned { data, .. } => {
                    let base = data.as_ptr().as_ptr() as u64;
                    let Some(end) = base.checked_add(data.bytes_len() as u64) else {
                        continue;
                    };
                    if args.obj_addr < base || args.obj_addr >= end {
                        continue;
                    }
                    let base_offset = args.obj_addr - base;
                    let offset = usize::try_from(args.offset.saturating_add(base_offset))
                        .map_err(|_| RknpuError::InvalidParameter)?;
                    let requested_size =
                        usize::try_from(args.size).map_err(|_| RknpuError::InvalidParameter)?;
                    let size = if requested_size == 0 {
                        data.bytes_len().saturating_sub(offset)
                    } else {
                        requested_size
                    };

                    if offset > data.bytes_len() || size > data.bytes_len().saturating_sub(offset) {
                        return Err(RknpuError::InvalidParameter);
                    }

                    if args.flags & RKNPU_MEM_SYNC_TO_DEVICE != 0 {
                        data.prepare_for_device(offset..offset + size);
                    }
                    if args.flags & RKNPU_MEM_SYNC_FROM_DEVICE != 0 {
                        data.complete_for_cpu(offset..offset + size);
                    }
                    return Ok(());
                }
                GemBuffer::Imported(buffer) => {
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
            }
        }

        Err(RknpuError::InvalidHandle)
    }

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
    use core::{
        alloc::Layout,
        num::NonZeroUsize,
        ptr::NonNull,
        sync::atomic::{AtomicBool, Ordering},
    };

    use dma_api::{DmaAllocHandle, DmaConstraints, DmaError, DmaMapHandle, DmaOp};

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

    #[derive(Default)]
    struct AllocOp {
        live_bytes: AtomicUsize,
        calls: AtomicUsize,
        fail: AtomicBool,
    }

    impl DmaOp for AllocOp {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _: DmaConstraints,
            layout: Layout,
        ) -> Option<DmaAllocHandle> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail.load(Ordering::Relaxed) {
                return None;
            }
            // SAFETY: layout comes from DeviceDma; this backend owns the new
            // allocation until the matching dealloc_contiguous call. There is
            // no hardware; the CPU allocation is also the test DMA address.
            let ptr = NonNull::new(unsafe { alloc::alloc::alloc_zeroed(layout) })?;
            self.live_bytes.fetch_add(layout.size(), Ordering::Relaxed);
            Some(unsafe { DmaAllocHandle::new(ptr, ptr, (ptr.as_ptr() as u64).into(), layout) })
        }

        unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
            // SAFETY: DeviceDma returns the unique handle produced above,
            // with the same pointer and layout and no remaining buffer users.
            unsafe { alloc::alloc::dealloc(handle.allocation_ptr().as_ptr(), handle.layout()) };
            self.live_bytes.fetch_sub(handle.size(), Ordering::Relaxed);
        }

        unsafe fn alloc_coherent(&self, _: DmaConstraints, _: Layout) -> Option<DmaAllocHandle> {
            panic!("test DMA device is coherent")
        }
        unsafe fn dealloc_coherent(&self, _: DmaAllocHandle) -> Result<(), DmaError> {
            panic!("test DMA device is coherent")
        }
        unsafe fn map_streaming(
            &self,
            _: DmaConstraints,
            _: NonNull<u8>,
            _: NonZeroUsize,
            _: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            panic!("GEM uses contiguous allocations")
        }
        unsafe fn unmap_streaming(&self, _: DmaMapHandle) {
            panic!("GEM uses contiguous allocations")
        }
    }

    fn allocation_pool(bytes: usize, objects: usize) -> (GemPool, &'static AllocOp) {
        let op = alloc::boxed::Box::leak(alloc::boxed::Box::new(AllocOp::default()));
        let mut pool = GemPool::new(DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                DmaConstraints::new(u64::MAX),
            ),
            op,
        ));
        pool.usage = Arc::new(GemUsage::new(bytes, objects));
        (pool, op)
    }

    fn owner(bytes: usize, objects: usize) -> GemOwner {
        GemOwner {
            usage: Arc::new(GemUsage::new(bytes, objects)),
        }
    }

    fn create(pool: &mut GemPool, owner: &GemOwner, size: usize) -> Result<u32, RknpuError> {
        let mut args = RknpuMemCreate {
            size: size as u64,
            ..Default::default()
        };
        pool.create(owner, &mut args)?;
        Ok(args.handle)
    }

    #[test]
    fn allocation_limits_reject_before_dma_and_recover_after_release() {
        let (mut pool, op) = allocation_pool(4 * 4096, 16);
        let first = owner(2 * 4096, 16);
        let second = owner(2 * 4096, 16);
        for size in [0, usize::MAX] {
            assert_eq!(
                create(&mut pool, &first, size),
                Err(RknpuError::InvalidParameter)
            );
        }
        assert_eq!(
            create(&mut pool, &first, MAX_ALLOCATION_BYTES + 1),
            Err(RknpuError::OutOfMemory)
        );
        assert_eq!(op.calls.load(Ordering::Relaxed), 0);
        // A byte past the page boundary consumes the whole second page.
        let a = create(&mut pool, &first, 4097).unwrap();
        let calls = op.calls.load(Ordering::Relaxed);
        assert_eq!(create(&mut pool, &first, 1), Err(RknpuError::OutOfMemory));
        assert_eq!(op.calls.load(Ordering::Relaxed), calls);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 8192);
        create(&mut pool, &second, 8192).unwrap();
        let third = owner(8192, 16);
        assert_eq!(create(&mut pool, &third, 1), Err(RknpuError::OutOfMemory));
        assert_eq!(op.calls.load(Ordering::Relaxed), calls + 1);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 16384);
        pool.destroy(a);
        pool.destroy(a); // Repeated destroy must not return quota twice.
        let recovered = create(&mut pool, &third, 8192).unwrap();
        pool.destroy(recovered);
        create(&mut pool, &first, 8192).unwrap();
        drop(pool);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 0);
        // A failed DMA allocation must return both owner and device quota.
        let (mut pool, op) = allocation_pool(8192, 1);
        op.fail.store(true, Ordering::Relaxed);
        assert_eq!(
            create(&mut pool, &first, 8192),
            Err(RknpuError::OutOfMemory)
        );
        op.fail.store(false, Ordering::Relaxed);
        create(&mut pool, &first, 8192).unwrap();
        drop(pool);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn object_limits_remain_charged_until_the_last_export_drops() {
        let (mut pool, op) = allocation_pool(16 * 4096, 2);
        let first = owner(16 * 4096, 1);
        let second = owner(16 * 4096, 1);
        let a = create(&mut pool, &first, 1).unwrap();
        let anchor = pool.buffer_retainer(a).unwrap();
        let mapping = anchor.clone();
        pool.destroy(a);
        assert_eq!(create(&mut pool, &first, 1), Err(RknpuError::OutOfMemory));
        let b = create(&mut pool, &second, 1).unwrap();
        let third = owner(16 * 4096, 1);
        assert_eq!(create(&mut pool, &third, 1), Err(RknpuError::OutOfMemory));
        assert_eq!(op.calls.load(Ordering::Relaxed), 2);
        drop(anchor);
        assert_eq!(create(&mut pool, &first, 1), Err(RknpuError::OutOfMemory));
        drop(mapping);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 4096);
        create(&mut pool, &first, 1).unwrap();
        let anchor = pool.buffer_retainer(b).unwrap();
        drop(second);
        drop(pool);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 4096);
        drop(anchor);
        assert_eq!(op.live_bytes.load(Ordering::Relaxed), 0);
    }
}
