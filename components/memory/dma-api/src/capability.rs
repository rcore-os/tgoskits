use alloc::sync::Arc;
use core::{
    num::{NonZeroU64, NonZeroUsize},
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    CoherentArray, CoherentBox, ContiguousArray, ContiguousBox, DirectWindows, DmaAccessError,
    DmaAddr, DmaAllocHandle, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDirection,
    DmaDomainId, DmaError, DmaMapHandle, DmaOp, DmaPhysAddr, DmaPod, SharedBinding, SharedPages,
    StreamingMap, check_dma_align, dma_alignment,
};

/// Visibility guarantees for normal cacheable DMA memory on this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheSupport {
    /// The device participates in CPU cache coherency.
    HardwareCoherent,
    /// The backend supplies explicit cache maintenance operations.
    Explicit,
    /// A cacheable buffer cannot be handed to this device.
    Unavailable,
}

/// Identity of one [`DeviceDma`] capability instance.
///
/// The value is opaque: it cannot be constructed outside this crate and is
/// never read as an integer. It is deliberately independent of
/// [`DmaDomainId`], the DMA address limit and coherency, so two capabilities
/// that share a backend and an identical description stay distinct devices.
/// Every construction reserves its own identifier, which no later construction
/// can receive, whether or not the capability it names is still alive.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DmaDeviceScope(NonZeroUsize);

/// Last issued scope identifier.
///
/// Zero means that no scope was issued yet and is never handed out, so every
/// scope is non-zero.
static NEXT_DEVICE_SCOPE: AtomicUsize = AtomicUsize::new(0);

impl DmaDeviceScope {
    /// Reserves an identifier that no other capability can ever receive.
    ///
    /// Identifiers are handed out monotonically and are never reused, even
    /// after the owning capability is dropped. Running out of identifiers
    /// fails here instead of wrapping and silently aliasing a capability that
    /// already owns one.
    fn reserve() -> Self {
        let mut issued = NEXT_DEVICE_SCOPE.load(Ordering::Relaxed);
        loop {
            let next = issued
                .checked_add(1)
                .expect("DMA device scope identifiers are exhausted");
            match NEXT_DEVICE_SCOPE.compare_exchange_weak(
                issued,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Self(NonZeroUsize::new(next).expect("DMA device scope is non-zero"));
                }
                Err(observed) => issued = observed,
            }
        }
    }
}

#[derive(Clone)]
/// Device-scoped DMA capability that combines immutable device metadata with
/// a backend implementing [`DmaOp`].
///
/// Cloning shares the backend and address domain. All buffers allocated or
/// mapped through the capability are validated against both the device
/// constraints and the backend's reported address domain.
pub struct DeviceDma {
    backend: DmaBackend,
    info: DmaDeviceInfo,
    scope: DmaDeviceScope,
}

#[derive(Clone)]
enum DmaBackend {
    Static(&'static dyn DmaOp),
    Shared(Arc<dyn DmaOp>),
}

impl DeviceDma {
    /// Creates a direct DMA capability backed by a static kernel allocator.
    ///
    /// Translated devices must use `new_shared` so the bound domain remains
    /// alive for all cloned capabilities and outstanding DMA handles.
    pub fn new(info: DmaDeviceInfo, op: &'static dyn DmaOp) -> Self {
        assert!(matches!(info.domain(), DmaDomainId::Direct));
        assert!(matches!(op.domain_id(), DmaDomainId::Direct));
        Self {
            info,
            backend: DmaBackend::Static(op),
            scope: DmaDeviceScope::reserve(),
        }
    }

    /// Creates a device capability owning its backend and IOMMU domain.
    pub fn new_shared(info: DmaDeviceInfo, op: Arc<dyn DmaOp>) -> Result<Self, DmaError> {
        let backend = op.domain_id();
        let requested = info.domain();
        if requested != backend {
            return Err(DmaError::DomainMismatch { requested, backend });
        }
        Ok(Self {
            info,
            backend: DmaBackend::Shared(op),
            scope: DmaDeviceScope::reserve(),
        })
    }

    /// Returns a cloned capability whose allocations and mappings must also
    /// satisfy `constraints`.
    ///
    /// The backend and address domain are shared with this capability. Limits
    /// already present on this capability cannot be relaxed.
    pub fn with_constraints(&self, constraints: DmaConstraints) -> Self {
        Self {
            backend: self.backend.clone(),
            info: self
                .info
                .with_constraints(self.info.constraints().intersect(constraints)),
            scope: self.scope,
        }
    }

    /// Returns whether `other` is the same DMA capability instance.
    ///
    /// Clones and [`DeviceDma::with_constraints`] results report `true`. Two
    /// capabilities built from the same backend and an identical
    /// [`DmaDeviceInfo`] report `false`, so device domain, coherency and
    /// address constraints cannot be used to recognise a device.
    pub fn same_scope(&self, other: &Self) -> bool {
        self.scope == other.scope
    }

    /// Cache policy for write-back memory. Coherent allocations and verified
    /// non-cacheable mappings do not require a maintenance provider.
    pub fn cache_support(&self) -> CacheSupport {
        match self.info.coherency() {
            DmaCoherency::Coherent => CacheSupport::HardwareCoherent,
            DmaCoherency::NonCoherent if self.op().cache_ops().is_some() => CacheSupport::Explicit,
            DmaCoherency::NonCoherent => CacheSupport::Unavailable,
        }
    }

    /// Returns the immutable device metadata bound to this capability.
    pub const fn info(&self) -> DmaDeviceInfo {
        self.info
    }

    /// Returns the backend's allocation page size in bytes.
    pub fn page_size(&self) -> usize {
        self.op().page_size()
    }

    /// Reports the effective placement limits of this verified direct binding.
    ///
    /// The returned windows are suitable for planning a physical allocation or
    /// translating already owned pages. They do not grant access to any memory.
    pub fn direct_placement(
        &self,
        size: NonZeroUsize,
    ) -> Result<(&DirectWindows, DmaConstraints), DmaError> {
        let info = self.info();
        if info.domain() != DmaDomainId::Direct {
            return Err(DmaError::DomainMismatch {
                requested: DmaDomainId::Direct,
                backend: info.domain(),
            });
        }
        self.op().direct_placement(size, info.constraints())
    }

    /// Computes the device address of an already owned contiguous physical range.
    ///
    /// Only a verified direct binding can provide this address. The caller
    /// must retain the backing memory and track access with a mapping and
    /// lease before giving the address to hardware.
    pub fn translate_direct_range(
        &self,
        start: DmaPhysAddr,
        len: NonZeroU64,
    ) -> Result<DmaAddr, DmaError> {
        let size = usize::try_from(len.get())
            .ok()
            .and_then(NonZeroUsize::new)
            .ok_or(DmaError::DirectLengthTooLarge { len: len.get() })?;
        let (windows, effective) = self.direct_placement(size)?;
        let addr = windows.map_range(start, len, effective)?;
        let constraints = self.info().constraints();
        let align = dma_alignment(constraints.align, 1)?;
        constraints.validate_range(addr, size.get())?;
        check_dma_align(addr, align)?;
        Ok(addr)
    }

    /// Allocates a zero-initialized coherent array of `len` values of `T`.
    ///
    /// The returned array uses `T`'s natural alignment. Coherent memory is
    /// intended for descriptor rings and other shared control structures;
    /// ordering before device submission remains the driver's responsibility.
    pub fn coherent_array_zero<T: DmaPod>(&self, len: usize) -> Result<CoherentArray<T>, DmaError> {
        CoherentArray::new_zero(self, len)
    }

    /// Allocates a zero-initialized coherent array of `len` values of `T` with
    /// at least `align` bytes of base alignment.
    ///
    /// The effective alignment is the greater of `align` and `align_of::<T>()`.
    /// Returns an error if the layout is invalid, the allocation fails, or the
    /// backend returns an address that violates the device constraints.
    pub fn coherent_array_zero_with_align<T: DmaPod>(
        &self,
        len: usize,
        align: usize,
    ) -> Result<CoherentArray<T>, DmaError> {
        CoherentArray::new_zero_with_align(self, len, align)
    }

    /// Allocates a zero-initialized device-address-contiguous array of `len`
    /// values of `T` for transfers in `direction`.
    ///
    /// The CPU mapping is normal memory, so callers use the explicit
    /// `prepare_for_device` and `complete_for_cpu` operations, or the
    /// higher-level `*_for_device` and `*_from_device` helpers, to transfer
    /// ownership on non-coherent platforms.
    pub fn contiguous_array_zero<T: DmaPod>(
        &self,
        len: usize,
        direction: DmaDirection,
    ) -> Result<ContiguousArray<T>, DmaError> {
        ContiguousArray::new_zero(self, len, direction)
    }

    /// Allocates a zero-initialized contiguous array with at least `align`
    /// bytes of base alignment for transfers in `direction`.
    ///
    /// The effective alignment is the greater of `align` and `align_of::<T>()`.
    pub fn contiguous_array_zero_with_align<T: DmaPod>(
        &self,
        len: usize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<ContiguousArray<T>, DmaError> {
        ContiguousArray::new_zero_with_align(self, len, align, direction)
    }

    /// Allocates a zero-initialized coherent value of `T` using its natural
    /// alignment.
    pub fn coherent_box_zero<T: DmaPod>(&self) -> Result<CoherentBox<T>, DmaError> {
        CoherentBox::new_zero(self)
    }

    /// Allocates a zero-initialized coherent value of `T` with at least
    /// `align` bytes of base alignment.
    pub fn coherent_box_zero_with_align<T: DmaPod>(
        &self,
        align: usize,
    ) -> Result<CoherentBox<T>, DmaError> {
        CoherentBox::new_zero_with_align(self, align)
    }

    /// Allocates one zero-initialized contiguous value of `T` for transfers in
    /// `direction`, using `T`'s natural alignment.
    pub fn contiguous_box_zero<T: DmaPod>(
        &self,
        direction: DmaDirection,
    ) -> Result<ContiguousBox<T>, DmaError> {
        ContiguousBox::new_zero(self, direction)
    }

    /// Allocates one zero-initialized contiguous value of `T` with at least
    /// `align` bytes of base alignment for transfers in `direction`.
    pub fn contiguous_box_zero_with_align<T: DmaPod>(
        &self,
        align: usize,
        direction: DmaDirection,
    ) -> Result<ContiguousBox<T>, DmaError> {
        ContiguousBox::new_zero_with_align(self, align, direction)
    }

    /// Maps a borrowed slice for streaming DMA without preparing its contents
    /// for device access.
    ///
    /// The returned mapping holds the exclusive borrow until it is unmapped or
    /// dropped. Call [`StreamingMap::prepare_for_device`] or use
    /// [`Self::map_streaming_slice_for_device`] before submitting the buffer.
    pub fn map_streaming_slice<'a, T: DmaPod>(
        &self,
        buff: &'a mut [T],
        align: usize,
        direction: DmaDirection,
    ) -> Result<StreamingMap<'a, T>, DmaError> {
        StreamingMap::map(self, buff, align, direction)
    }

    /// Maps a borrowed slice for streaming DMA and immediately prepares its
    /// full byte range for device access.
    ///
    /// The returned mapping owns the exclusive borrow and performs cache and
    /// bounce maintenance according to `T`, `align`, `direction`, and the
    /// device coherency property.
    pub fn map_streaming_slice_for_device<'a, T: DmaPod>(
        &self,
        buff: &'a mut [T],
        align: usize,
        direction: DmaDirection,
    ) -> Result<StreamingMap<'a, T>, DmaError> {
        let map = self.map_streaming_slice(buff, align, direction)?;
        map.prepare_for_device(0..map.bytes_len());
        Ok(map)
    }

    /// Maps a caller-owned buffer whose lifetime is managed outside Rust's
    /// borrow checker, such as an asynchronous request stored by a bus driver.
    ///
    /// # Safety
    ///
    /// `ptr` must be aligned and valid for `len` initialized `T` values,
    /// with exclusive CPU ownership for the mapping lifetime. The allocation
    /// must remain live and at a stable address until the returned map is
    /// dropped, including cancellation and error paths. The device must stop
    /// accessing the buffer before that drop. A translated backend must not
    /// retain access to these borrowed physical pages after unmap failure;
    /// use backend-owned bounce pages when invalidation can fail.
    pub unsafe fn map_streaming_raw<T: DmaPod>(
        &self,
        ptr: NonNull<T>,
        len: usize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<StreamingMap<'static, T>, DmaError> {
        unsafe { StreamingMap::map_raw(self, ptr, len, align, direction) }
    }

    pub(crate) unsafe fn alloc_contiguous(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let mut constraints = self.info.constraints();
        constraints.align = dma_alignment(constraints.align, layout.align())?;
        self.require_write_back_support()?;
        // SAFETY: The owning wrapper initializes the allocation and retains this backend.
        let res = unsafe { self.op().alloc_contiguous(constraints, layout) }?;
        if let Err(err) = self.check_alloc_handle(&res, constraints) {
            // SAFETY: `res` was just returned by `alloc_contiguous`, has not been
            // published, and is handed back once to the matching deallocator.
            if let Err(release_err) = unsafe { self.dealloc_contiguous(res) } {
                log::error!(
                    "failed to release invalid DMA allocation ({err}); allocation quarantined: \
                     {release_err}"
                );
                return Err(release_err);
            }
            return Err(err);
        }
        Ok(res)
    }

    pub(crate) unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.op().dealloc_contiguous(handle) }
    }

    pub(crate) unsafe fn alloc_coherent(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let mut constraints = self.info.constraints();
        constraints.align = dma_alignment(constraints.align, layout.align())?;
        let res = match self.info.coherency() {
            // SAFETY: The owning wrapper initializes the allocation and retains this backend.
            DmaCoherency::Coherent => unsafe { self.op().alloc_contiguous(constraints, layout) },
            // SAFETY: The owning wrapper initializes the allocation and retains this backend.
            DmaCoherency::NonCoherent => unsafe { self.op().alloc_coherent(constraints, layout) },
        }?;
        if let Err(err) = self.check_alloc_handle(&res, constraints) {
            // SAFETY: `res` was just returned by the matching allocation branch above, has not
            // been published, and is handed back once through `dealloc_coherent`.
            if let Err(release_err) = unsafe { self.dealloc_coherent(res) } {
                log::error!(
                    "failed to release invalid coherent DMA allocation ({err}); allocation \
                     quarantined: {release_err}"
                );
                return Err(release_err);
            }
            return Err(err);
        }
        Ok(res)
    }

    pub(crate) unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        match self.info.coherency() {
            DmaCoherency::Coherent => unsafe { self.op().dealloc_contiguous(handle) },
            DmaCoherency::NonCoherent => unsafe { self.op().dealloc_coherent(handle) },
        }
    }

    pub(crate) unsafe fn map_streaming(
        &self,
        addr: NonNull<u8>,
        size: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        let mut constraints = self.info.constraints();
        constraints.align = dma_alignment(constraints.align, align)?;
        self.require_write_back_support()?;
        // SAFETY: The exclusive source borrow outlives the mapping and its teardown.
        let res = unsafe { self.op().map_streaming(constraints, addr, size, direction) }?;
        if let Err(err) = self.check_map_handle(&res, constraints) {
            // SAFETY: `res` was just returned by `map_streaming`, has not been
            // published, and is unmapped once through `unmap_streaming`.
            if let Err(release_err) = unsafe { self.unmap_streaming(res) } {
                log::error!(
                    "failed to release invalid DMA mapping ({err}); mapping quarantined: \
                     {release_err}"
                );
                return Err(release_err);
            }
            return Err(err);
        }
        Ok(res)
    }

    pub(crate) unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        unsafe { self.op().unmap_streaming(handle) }
    }

    pub(crate) fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if self.info.coherency() == DmaCoherency::NonCoherent {
            // SAFETY: The checked range is CPU-owned and has not yet been published.
            unsafe {
                self.op()
                    .sync_alloc_for_device(handle, offset, size, direction)
            };
        }
    }

    pub(crate) fn sync_alloc_for_cpu(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if self.info.coherency() == DmaCoherency::NonCoherent {
            // SAFETY: The owner has completed device access to this checked range.
            unsafe {
                self.op()
                    .sync_alloc_for_cpu(handle, offset, size, direction)
            };
        }
    }

    pub(crate) fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        // SAFETY: The checked range is CPU-owned and has not yet been published.
        unsafe {
            self.op()
                .sync_map_for_device(handle, offset, size, direction, self.info.coherency())
        };
    }

    pub(crate) fn sync_map_for_cpu(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        // SAFETY: The owner has completed device access to this checked range.
        unsafe {
            self.op()
                .sync_map_for_cpu(handle, offset, size, direction, self.info.coherency())
        };
    }

    pub(crate) fn map_shared_translated(
        &self,
        pages: SharedPages,
        direction: DmaDirection,
    ) -> Result<SharedBinding, DmaAccessError> {
        match &self.backend {
            DmaBackend::Shared(op) => {
                Arc::clone(op).map_shared(pages, direction, self.info.constraints())
            }
            DmaBackend::Static(_) => Err(DmaAccessError::Unsupported("shared translation")),
        }
    }

    pub(crate) fn op(&self) -> &dyn DmaOp {
        match &self.backend {
            DmaBackend::Static(op) => *op,
            DmaBackend::Shared(op) => op.as_ref(),
        }
    }

    fn require_write_back_support(&self) -> Result<(), DmaError> {
        if self.cache_support() == CacheSupport::Unavailable {
            return Err(DmaError::Unsupported("write-back DMA cache maintenance"));
        }
        Ok(())
    }

    fn check_alloc_handle(
        &self,
        handle: &DmaAllocHandle,
        constraints: DmaConstraints,
    ) -> Result<(), DmaError> {
        constraints.validate_range(handle.dma_addr(), handle.size())?;
        check_dma_align(handle.dma_addr(), handle.align().max(constraints.align))?;
        Ok(())
    }

    fn check_map_handle(
        &self,
        handle: &DmaMapHandle,
        constraints: DmaConstraints,
    ) -> Result<(), DmaError> {
        constraints.validate_range(handle.dma_addr(), handle.size())?;
        check_dma_align(handle.dma_addr(), handle.align().max(constraints.align))?;
        Ok(())
    }
}
