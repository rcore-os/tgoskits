use alloc::{boxed::Box, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicUsize, Ordering},
};

use dma_api::{DeviceDma, DmaDomainId};

use crate::{RknpuError, ioctrl::RknpuMemSync};

/// Resolved CPU and device view of one GEM handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GemBufferInfo {
    /// CPU-visible virtual base address of the buffer.
    ///
    /// Used as a lookup key for `task_obj_addr` and `MEM_SYNC`, never as a
    /// device address or arbitrary userspace pointer.
    pub obj_addr: usize,
    /// Device-visible base address (IOVA when translated, bus address when direct).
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

/// A GEM backing already bound to one NPU [`DeviceDma`] capability.
///
/// # Safety
///
/// `info()` must remain immutable for the lifetime of this mapping and describe
/// the same live backing allocation in the `DeviceDma` passed to
/// [`GemImport::map_for_device`]. `owner_key()` must uniquely identify the
/// underlying backing allocation across duplicate imports. `begin_access()`
/// must reserve this exact mapping without reallocating its device address,
/// and release it only on drop after DMA stops.
pub unsafe trait GemMapped: Any + Send + Sync {
    /// Immutable CPU and device view of the mapped buffer.
    fn info(&self) -> GemBufferInfo;
    /// Stable identity of the underlying backing allocation.
    fn owner_key(&self) -> usize;
    /// Reserves this already-mapped buffer for one device execution and returns
    /// a guard that retains the mapping and reservation until drop after stop.
    fn begin_access(&self) -> Result<Box<dyn Send + Sync>, RknpuError>;
    /// Runs cache maintenance for a checked byte range. `end` is `true`
    /// when CPU ownership ends and dirty CPU lines must be cleaned for the
    /// device, and `false` when CPU access resumes and the CPU must observe
    /// what the device wrote.
    fn sync_cpu(&self, end: bool, offset: usize, len: usize) -> Result<(), RknpuError>;
}

/// Storage exported by a dma-buf owner. The same object describes its mmap
/// attributes and establishes a stable device mapping on import.
///
/// # Safety
///
/// `owner_key()` must uniquely and stably identify the underlying backing
/// allocation for the lifetime of this owner. `map_for_device(dma, mapper)` must
/// establish a stable device mapping for that exact `dma` capability before
/// returning, keep the backing owner alive while mapped, and never assume
/// device addresses equal physical addresses on translated or offset-window
/// domains.
pub unsafe trait GemImport<M = ()>: Any + Send + Sync {
    /// Stable identity of the underlying backing allocation used to deduplicate
    /// repeated imports within one device domain.
    fn owner_key(&self) -> usize;
    /// Establishes a stable device mapping for `dma` before returning.
    fn map_for_device(
        &self,
        dma: &DeviceDma,
        mapper: Option<&M>,
    ) -> Result<Arc<dyn GemMapped>, RknpuError>;
}

struct SharedGemEntry {
    mapping: Arc<dyn GemMapped>,
    retainer: Arc<dyn Any + Send + Sync>,
    refs: usize,
}

/// Device-wide registry of owned and imported GEM buffers.
pub struct GemPool {
    dma: DeviceDma,
    pool: BTreeMap<u32, usize>,
    shared: BTreeMap<usize, SharedGemEntry>,
    handle_counter: u32,
    usage: Arc<GemUsage>,
}

impl GemPool {
    /// Creates an empty GEM pool backed by `dma` with per-device quotas.
    pub fn new(dma: DeviceDma) -> Self {
        GemPool {
            dma,
            pool: BTreeMap::new(),
            shared: BTreeMap::new(),
            handle_counter: 1,
            usage: Arc::new(GemUsage::new(MAX_DEVICE_BYTES, MAX_DEVICE_OBJECTS)),
        }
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

    /// Imports `owner` into this device pool and establishes its stable device
    /// mapping before returning.
    ///
    /// Repeated imports sharing the same [`GemImport::owner_key`] reuse the
    /// existing device mapping and reference count it instead of creating
    /// duplicate translations.
    pub fn import<M: 'static>(
        &mut self,
        owner: Arc<dyn GemImport<M>>,
        mapper: Option<&M>,
    ) -> Result<(u32, GemBufferInfo), RknpuError> {
        let owner_key = owner.owner_key();
        let existing_info = if let Some(entry) = self.shared.get(&owner_key) {
            entry.refs.checked_add(1).ok_or(RknpuError::OutOfMemory)?;
            Some(entry.mapping.info())
        } else {
            None
        };
        let new_mapping = if existing_info.is_none() {
            let mapping = owner.map_for_device(&self.dma, mapper)?;
            if mapping.owner_key() != owner_key {
                return Err(RknpuError::InvalidParameter);
            }
            validate_buffer_info(mapping.info(), self.dma.info().domain())?;
            Some(mapping)
        } else {
            None
        };
        let handle = self.next_handle()?;
        let info = if let Some(info) = existing_info {
            let entry = self
                .shared
                .get_mut(&owner_key)
                .expect("shared entry checked above");
            entry.refs += 1;
            info
        } else {
            let mapping = new_mapping.expect("new mapping created above");
            let info = mapping.info();
            self.shared.insert(
                owner_key,
                SharedGemEntry {
                    mapping,
                    retainer: owner,
                    refs: 1,
                },
            );
            info
        };
        self.pool.insert(handle, owner_key);
        Ok((handle, info))
    }

    fn next_handle(&mut self) -> Result<u32, RknpuError> {
        for _ in 0..=u32::MAX {
            let handle = self.handle_counter;
            self.handle_counter = self.handle_counter.wrapping_add(1);
            if handle == 0 || self.pool.contains_key(&handle) {
                continue;
            }
            return Ok(handle);
        }
        Err(RknpuError::OutOfMemory)
    }

    /// Raw task descriptors do not enumerate the handles they reference.
    /// Reserve each distinct imported allocation once before publication.
    pub fn begin_imports(&self) -> Result<Vec<Box<dyn Send + Sync>>, RknpuError> {
        let mut active = Vec::with_capacity(self.shared.len());
        for entry in self.shared.values() {
            active.push(entry.mapping.begin_access()?);
        }
        Ok(active)
    }

    /// Looks up `handle` and returns its addresses and size.
    ///
    /// Returns `None` when the handle is not registered or has been destroyed.
    pub fn get_buffer_info(&self, handle: u32) -> Option<GemBufferInfo> {
        let owner_key = self.pool.get(&handle)?;
        self.shared.get(owner_key).map(|entry| entry.mapping.info())
    }

    /// A lifetime retainer for the buffer backing `handle`. Cloning the returned
    /// `Arc` keeps the exporter alive independent of the pool, so a mapping
    /// (`card1` `mmap` / PRIME export) can outlive a `destroy` without dangling.
    ///
    /// Returns `None` when the handle is not registered or has been destroyed.
    pub fn buffer_retainer(&self, handle: u32) -> Option<Arc<dyn Any + Send + Sync>> {
        let owner_key = self.pool.get(&handle)?;
        Some(self.shared.get(owner_key)?.retainer.clone())
    }

    /// Compatibility alias for [`Self::get_dma_addr_and_size`].
    ///
    /// Returns the device-visible DMA address (IOVA on translated domains), not
    /// a CPU physical address.
    pub fn get_phys_addr_and_size(&self, handle: u32) -> Option<(u64, usize)> {
        self.get_dma_addr_and_size(handle)
    }

    /// Returns the device-visible DMA address (IOVA when translated) and size.
    pub fn get_dma_addr_and_size(&self, handle: u32) -> Option<(u64, usize)> {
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
    /// writes for CPU access; cache maintenance is delegated to the buffer's
    /// real memory attributes (write-back maintains caches, non-cacheable is a
    /// no-op). Returns [`RknpuError::InvalidHandle`] when no buffer contains
    /// `args.obj_addr`, or [`RknpuError::InvalidParameter`] when the resolved
    /// range is out of bounds.
    pub fn sync(&mut self, args: &mut RknpuMemSync) -> Result<(), RknpuError> {
        // Locate the buffer whose CPU range covers `args.obj_addr`.
        for entry in self.shared.values() {
            let info = entry.mapping.info();
            let Some(relative) = args.obj_addr.checked_sub(info.obj_addr as u64) else {
                continue;
            };
            if relative >= info.size as u64 {
                continue;
            }
            return sync_buffer_range(entry.mapping.as_ref(), info, relative, args);
        }
        Err(RknpuError::InvalidHandle)
    }

    /// Synchronizes a byte range of the GEM buffer identified by `handle`.
    pub fn sync_handle(&mut self, handle: u32, args: &mut RknpuMemSync) -> Result<(), RknpuError> {
        let owner_key = self.pool.get(&handle).ok_or(RknpuError::InvalidHandle)?;
        let entry = self
            .shared
            .get(owner_key)
            .ok_or(RknpuError::InvalidHandle)?;
        let info = entry.mapping.info();
        let relative = args
            .obj_addr
            .checked_sub(info.obj_addr as u64)
            .ok_or(RknpuError::InvalidParameter)?;
        if relative >= info.size as u64 {
            return Err(RknpuError::InvalidParameter);
        }
        sync_buffer_range(entry.mapping.as_ref(), info, relative, args)
    }

    /// Removes `handle` from the pool and drops the shared mapping when the
    /// last handle referencing its backing is destroyed.
    ///
    /// Unknown handles are a no-op. Backings remain alive while an in-flight
    /// access guard, CPU mapping, or exporter reference still pins them.
    pub fn destroy(&mut self, handle: u32) {
        let _ = self.destroy_taking_mapping(handle);
    }

    /// Removes `handle` and returns the shared mapping if this was its last
    /// reference, allowing callers to unmap and drop it outside a device lock.
    pub fn destroy_taking_mapping(&mut self, handle: u32) -> Option<Arc<dyn GemMapped>> {
        let owner_key = self.pool.remove(&handle)?;
        let entry = self.shared.get_mut(&owner_key)?;
        entry.refs = entry.refs.saturating_sub(1);
        if entry.refs == 0 {
            return self.shared.remove(&owner_key).map(|entry| entry.mapping);
        }
        None
    }
}

fn sync_buffer_range(
    mapping: &dyn GemMapped,
    info: GemBufferInfo,
    relative: u64,
    args: &RknpuMemSync,
) -> Result<(), RknpuError> {
    const RKNPU_MEM_SYNC_TO_DEVICE: u32 = 1 << 0;
    const RKNPU_MEM_SYNC_FROM_DEVICE: u32 = 1 << 1;

    let offset = relative
        .checked_add(args.offset)
        .ok_or(RknpuError::InvalidParameter)?;
    if offset > info.size as u64 || args.size > info.size as u64 - offset {
        return Err(RknpuError::InvalidParameter);
    }
    let offset = offset as usize;
    let len = if args.size == 0 {
        info.size - offset
    } else {
        args.size as usize
    };
    if len == 0 {
        return Ok(());
    }
    if args.flags & RKNPU_MEM_SYNC_TO_DEVICE != 0 {
        mapping.sync_cpu(true, offset, len)?;
    }
    if args.flags & RKNPU_MEM_SYNC_FROM_DEVICE != 0 {
        mapping.sync_cpu(false, offset, len)?;
    }
    Ok(())
}

fn validate_buffer_info(info: GemBufferInfo, domain: DmaDomainId) -> Result<(), RknpuError> {
    if info.size == 0 || info.obj_addr == 0 || info.dma_addr == 0 {
        return Err(RknpuError::InvalidParameter);
    }
    info.obj_addr
        .checked_add(info.size)
        .ok_or(RknpuError::InvalidParameter)?;
    let dma_end = info
        .dma_addr
        .checked_add(info.size as u64)
        .ok_or(RknpuError::InvalidParameter)?;
    if dma_end - 1 > u32::MAX as u64 {
        return Err(match domain {
            DmaDomainId::Translated(_) => RknpuError::IommuError,
            DmaDomainId::Direct => RknpuError::DmaError,
        });
    }
    Ok(())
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
        num::{NonZeroU64, NonZeroUsize},
        ptr::NonNull,
    };

    use dma_api::{
        DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaError,
        DmaMapHandle, DmaOp,
    };

    use super::*;

    struct MockTranslatedOp;

    impl DmaOp for MockTranslatedOp {
        fn page_size(&self) -> usize {
            4096
        }

        fn domain_id(&self) -> DmaDomainId {
            DmaDomainId::Translated(NonZeroU64::new(1).expect("nonzero domain id"))
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Option<DmaAllocHandle> {
            None
        }

        unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) {}

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Option<DmaAllocHandle> {
            None
        }

        unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    struct MockState {
        maps: AtomicUsize,
        unmaps: AtomicUsize,
        active_guards: AtomicUsize,
        begin_calls: AtomicUsize,
        sync_offset: AtomicUsize,
        sync_len: AtomicUsize,
        sync_to_device: AtomicUsize,
        sync_from_device: AtomicUsize,
        fail_begin: bool,
    }

    struct MockGuard(Arc<MockState>);

    impl Drop for MockGuard {
        fn drop(&mut self) {
            self.0.active_guards.fetch_sub(1, Ordering::Relaxed);
        }
    }

    struct MockMapped {
        info: GemBufferInfo,
        owner_key: usize,
        state: Arc<MockState>,
    }

    impl Drop for MockMapped {
        fn drop(&mut self) {
            self.state.unmaps.fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe impl GemMapped for MockMapped {
        fn info(&self) -> GemBufferInfo {
            self.info
        }

        fn owner_key(&self) -> usize {
            self.owner_key
        }

        fn begin_access(&self) -> Result<Box<dyn Send + Sync>, RknpuError> {
            self.state.begin_calls.fetch_add(1, Ordering::Relaxed);
            if self.state.fail_begin {
                return Err(RknpuError::DeviceBusy);
            }
            self.state.active_guards.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(MockGuard(self.state.clone())))
        }

        fn sync_cpu(&self, end: bool, offset: usize, len: usize) -> Result<(), RknpuError> {
            self.state.sync_offset.store(offset, Ordering::Relaxed);
            self.state.sync_len.store(len, Ordering::Relaxed);
            if end {
                self.state.sync_to_device.fetch_add(1, Ordering::Relaxed);
            } else {
                self.state.sync_from_device.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    struct MockImport {
        info: GemBufferInfo,
        owner_key: usize,
        reported_key: usize,
        state: Arc<MockState>,
    }

    unsafe impl GemImport for MockImport {
        fn owner_key(&self) -> usize {
            self.owner_key
        }

        fn map_for_device(
            &self,
            _dma: &DeviceDma,
            _: Option<&()>,
        ) -> Result<Arc<dyn GemMapped>, RknpuError> {
            self.state.maps.fetch_add(1, Ordering::Relaxed);
            Ok(Arc::new(MockMapped {
                info: self.info,
                owner_key: self.reported_key,
                state: self.state.clone(),
            }))
        }
    }

    fn mock_state(fail_begin: bool) -> Arc<MockState> {
        Arc::new(MockState {
            maps: AtomicUsize::new(0),
            unmaps: AtomicUsize::new(0),
            active_guards: AtomicUsize::new(0),
            begin_calls: AtomicUsize::new(0),
            sync_offset: AtomicUsize::new(0),
            sync_len: AtomicUsize::new(0),
            sync_to_device: AtomicUsize::new(0),
            sync_from_device: AtomicUsize::new(0),
            fail_begin,
        })
    }

    fn translated_dma() -> DeviceDma {
        DeviceDma::new_shared(
            DmaDeviceInfo::new(
                DmaDomainId::Translated(NonZeroU64::new(1).expect("nonzero domain id")),
                DmaCoherency::NonCoherent,
                DmaConstraints::new(u32::MAX as u64),
            ),
            Arc::new(MockTranslatedOp),
        )
        .expect("translated test DMA")
    }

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

    #[test]
    fn gem_pool_deduplicates_duplicate_imports_and_refcounts_destroy() {
        let mut pool = GemPool::new(translated_dma());
        let state = mock_state(false);
        let info = GemBufferInfo {
            obj_addr: 0xFFFF_0000_4000_0000,
            dma_addr: 0x1000_0000,
            size: 0x2000,
        };
        let first = Arc::new(MockImport {
            info,
            owner_key: 42,
            reported_key: 42,
            state: state.clone(),
        });
        let second = Arc::new(MockImport {
            info: GemBufferInfo {
                dma_addr: 0x9999_0000,
                ..info
            },
            owner_key: 42,
            reported_key: 42,
            state: state.clone(),
        });

        let (h1, i1) = pool.import(first, None).expect("first import");
        let (h2, i2) = pool.import(second, None).expect("duplicate import");
        assert_ne!(h1, h2);
        assert_eq!(i1, info);
        assert_eq!(i2, info);
        assert_eq!(state.maps.load(Ordering::Relaxed), 1);

        let guards = pool.begin_imports().expect("reserve once");
        assert_eq!(state.begin_calls.load(Ordering::Relaxed), 1);
        assert_eq!(state.active_guards.load(Ordering::Relaxed), 1);

        pool.destroy(h1);
        assert_eq!(pool.get_buffer_info(h1), None);
        assert_eq!(pool.get_dma_addr_and_size(h2), Some((0x1000_0000, 0x2000)));
        assert_eq!(state.unmaps.load(Ordering::Relaxed), 0);

        pool.destroy(h2);
        assert_eq!(state.unmaps.load(Ordering::Relaxed), 1);
        drop(guards);
        assert_eq!(state.active_guards.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn gem_pool_import_rejects_invalid_and_above_u32_iova() {
        let mut pool = GemPool::new(translated_dma());
        let cases = [
            (
                1,
                1,
                GemBufferInfo {
                    obj_addr: 0x1000,
                    dma_addr: 0,
                    size: 0x1000,
                },
                RknpuError::InvalidParameter,
            ),
            (
                2,
                2,
                GemBufferInfo {
                    obj_addr: 0,
                    dma_addr: 0x1000,
                    size: 0x1000,
                },
                RknpuError::InvalidParameter,
            ),
            (
                3,
                3,
                GemBufferInfo {
                    obj_addr: 0x1000,
                    dma_addr: 0x1000,
                    size: 0,
                },
                RknpuError::InvalidParameter,
            ),
            (
                4,
                4,
                GemBufferInfo {
                    obj_addr: 0x1000,
                    dma_addr: 0x1_0000_0000,
                    size: 0x1000,
                },
                RknpuError::IommuError,
            ),
            (
                5,
                5,
                GemBufferInfo {
                    obj_addr: 0x1000,
                    dma_addr: 0xFFFF_F800,
                    size: 0x1000,
                },
                RknpuError::IommuError,
            ),
            (
                6,
                7,
                GemBufferInfo {
                    obj_addr: 0x1000,
                    dma_addr: 0x2000,
                    size: 0x1000,
                },
                RknpuError::InvalidParameter,
            ),
        ];
        for (owner_key, reported_key, info, expected) in cases {
            let state = mock_state(false);
            let res = pool.import(
                Arc::new(MockImport {
                    info,
                    owner_key,
                    reported_key,
                    state,
                }),
                None,
            );
            assert_eq!(res, Err(expected));
        }
        assert!(pool.pool.is_empty());
        assert!(pool.shared.is_empty());
    }

    #[test]
    fn gem_pool_begin_imports_rolls_back_and_sync_dispatches_directions() {
        let mut pool = GemPool::new(translated_dma());
        let ok_state = mock_state(false);
        let fail_state = mock_state(true);
        let (h1, _) = pool
            .import(
                Arc::new(MockImport {
                    info: GemBufferInfo {
                        obj_addr: 0x4000_0000,
                        dma_addr: 0x1000_0000,
                        size: 0x2000,
                    },
                    owner_key: 1,
                    reported_key: 1,
                    state: ok_state.clone(),
                }),
                None,
            )
            .expect("import first");
        let (h2, _) = pool
            .import(
                Arc::new(MockImport {
                    info: GemBufferInfo {
                        obj_addr: 0x4000_4000,
                        dma_addr: 0x1000_4000,
                        size: 0x2000,
                    },
                    owner_key: 2,
                    reported_key: 2,
                    state: fail_state,
                }),
                None,
            )
            .expect("import second");

        assert!(matches!(pool.begin_imports(), Err(RknpuError::DeviceBusy)));
        assert_eq!(ok_state.active_guards.load(Ordering::Relaxed), 0);

        let mut sync_args = RknpuMemSync {
            flags: 1 << 0,
            reserved: 0,
            obj_addr: 0x4000_0000,
            offset: 0,
            size: 0x1000,
        };
        assert_eq!(pool.sync_handle(h1, &mut sync_args), Ok(()));
        assert_eq!(ok_state.sync_to_device.load(Ordering::Relaxed), 1);
        assert_eq!(ok_state.sync_from_device.load(Ordering::Relaxed), 0);

        // A subrange may start at an interior object address plus an offset.
        sync_args.obj_addr += 0x40;
        sync_args.offset = 0x80;
        sync_args.flags = 1 << 1;
        assert_eq!(pool.sync(&mut sync_args), Ok(()));
        assert_eq!(ok_state.sync_from_device.load(Ordering::Relaxed), 1);

        assert_eq!(ok_state.sync_offset.load(Ordering::Relaxed), 0xc0);
        assert_eq!(ok_state.sync_len.load(Ordering::Relaxed), 0x1000);
        sync_args.size = 0;
        assert_eq!(pool.sync(&mut sync_args), Ok(()));
        assert_eq!(ok_state.sync_len.load(Ordering::Relaxed), 0x2000 - 0xc0);
        sync_args.offset = 0x2000;
        assert_eq!(pool.sync(&mut sync_args), Err(RknpuError::InvalidParameter));
        sync_args.obj_addr = 0x9000_0000;
        assert_eq!(pool.sync(&mut sync_args), Err(RknpuError::InvalidHandle));

        pool.destroy(h1);
        pool.destroy(h2);
    }
}
