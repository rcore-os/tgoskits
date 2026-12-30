//! Portable DMA ownership, allocation, and mapping primitives for device
//! drivers.
//!
//! The crate separates coherent descriptor memory, device-address-contiguous
//! owned buffers, and temporary streaming mappings so drivers can express CPU
//! and device ownership transfers without depending on an OS-specific DMA
//! implementation.

#![cfg_attr(target_os = "none", no_std)]
#![doc = include_str!("../README.md")]

extern crate alloc;

use alloc::sync::Arc;
use core::{
    alloc::Layout,
    num::{NonZeroU64, NonZeroUsize},
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

mod op;

mod access;
mod address;
mod array;
mod common;
mod dbox;
mod def;
mod mapping;
mod owned;
mod pool;
mod shared;
mod streaming;

pub use access::{
    DmaAccessError, DmaAccessId, DmaAccessPool, DmaAccessRecord, DmaAccessState, PreparedBatch,
    PublishedBatch,
};
pub use address::*;
pub use array::*;
pub use dbox::*;
pub use def::*;
pub use mapping::{
    BackingQuarantine, CpuAccessModel, CpuMemoryType, DmaCpuAccess, DmaMapping, DmaMappingBacking,
    DmaMemoryAccess,
};
pub use op::DmaOp;
pub use owned::*;
pub use pool::*;
pub use shared::{ByteRange, DmaPhysRun, SharedBinding, SharedBindingProof, SharedPages};
pub use streaming::*;

/// Identity of one [`DeviceDma`] capability instance.
///
/// The value is opaque: it cannot be constructed outside this crate and is
/// never read as an integer. It is deliberately independent of
/// [`DmaDomainId`], the DMA address mask and coherency, so two capabilities
/// that share a backend and an identical description stay distinct devices.
/// Every construction reserves its own identifier, which no later construction
/// can receive, whether or not the capability it names is still alive.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DmaDeviceScope(NonZeroUsize);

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
                .with_constraints(narrow_constraints(self.info.constraints(), constraints)),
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
        check_dma_range(addr, size.get(), constraints)?;
        check_dma_align(addr, constraints.align)?;
        Ok(addr)
    }

    pub(crate) unsafe fn alloc_contiguous(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let mut constraints = self.info.constraints();
        constraints.align = dma_alignment(constraints.align, layout.align())?;
        let res = unsafe { self.op().try_alloc_contiguous(constraints, layout) }?;
        match self.check_alloc_handle(&res, constraints) {
            Ok(()) => Ok(res),
            Err(e) => {
                if let Err(release_err) = unsafe { self.op().try_dealloc_contiguous(res) } {
                    log::error!(
                        "failed to release invalid DMA allocation; allocation quarantined: \
                         {release_err}"
                    );
                }
                Err(e)
            }
        }
    }

    pub(crate) unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        unsafe { self.op().try_dealloc_contiguous(handle) }
    }

    pub(crate) unsafe fn alloc_coherent(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<DmaAllocHandle, DmaError> {
        let mut constraints = self.info.constraints();
        constraints.align = dma_alignment(constraints.align, layout.align())?;
        let res = match self.info.coherency() {
            DmaCoherency::Coherent => unsafe {
                self.op().try_alloc_contiguous(constraints, layout)
            },
            DmaCoherency::NonCoherent => unsafe {
                self.op().try_alloc_coherent(constraints, layout)
            },
        }?;
        match self.check_alloc_handle(&res, constraints) {
            Ok(()) => Ok(res),
            Err(e) => {
                match self.info.coherency() {
                    DmaCoherency::Coherent => {
                        if let Err(release_err) = unsafe { self.op().try_dealloc_contiguous(res) } {
                            log::error!(
                                "failed to release invalid DMA allocation; allocation \
                                 quarantined: {release_err}"
                            );
                        }
                    }
                    DmaCoherency::NonCoherent => {
                        if let Err(release_err) = unsafe { self.op().dealloc_coherent(res) } {
                            log::error!(
                                "failed to release invalid coherent DMA allocation; allocation \
                                 quarantined: {release_err}"
                            );
                        }
                    }
                }
                Err(e)
            }
        }
    }

    pub(crate) unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        match self.info.coherency() {
            DmaCoherency::Coherent => unsafe { self.op().try_dealloc_contiguous(handle) },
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
        let res = unsafe { self.op().map_streaming(constraints, addr, size, direction) }?;
        match self.check_map_handle(&res, constraints) {
            Ok(()) => Ok(res),
            Err(e) => {
                if let Err(release_err) = unsafe { self.op().try_unmap_streaming(res) } {
                    log::error!(
                        "failed to release invalid DMA mapping; mapping quarantined: {release_err}"
                    );
                }
                Err(e)
            }
        }
    }

    pub(crate) unsafe fn unmap_streaming(&self, handle: DmaMapHandle) -> Result<(), DmaError> {
        unsafe { self.op().try_unmap_streaming(handle) }
    }

    pub(crate) fn sync_alloc_for_device(
        &self,
        handle: &DmaAllocHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        if self.info.coherency() == DmaCoherency::NonCoherent {
            self.op()
                .sync_alloc_for_device(handle, offset, size, direction);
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
            self.op()
                .sync_alloc_for_cpu(handle, offset, size, direction);
        }
    }

    pub(crate) fn sync_map_for_device(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        self.op()
            .sync_map_for_device(handle, offset, size, direction, self.info.coherency());
    }

    pub(crate) fn sync_map_for_cpu(
        &self,
        handle: &DmaMapHandle,
        offset: usize,
        size: usize,
        direction: DmaDirection,
    ) {
        self.op()
            .sync_map_for_cpu(handle, offset, size, direction, self.info.coherency());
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

    #[cfg(feature = "pool")]
    /// Creates a pool that recycles contiguous byte buffers matching `layout`,
    /// `direction`, and the device constraints.
    ///
    /// Up to `cap` buffers are preallocated; allocation failures during
    /// preallocation are ignored so the pool can still serve later requests.
    pub fn contiguous_buffer_pool(
        &self,
        layout: core::alloc::Layout,
        direction: DmaDirection,
        cap: usize,
    ) -> ContiguousBufferPool {
        let config = ContiguousBufferConfig {
            size: layout.size(),
            align: layout.align(),
            direction,
        };
        ContiguousBufferPool::with_capacity(self.clone(), config, cap)
    }

    fn op(&self) -> &dyn DmaOp {
        match &self.backend {
            DmaBackend::Static(op) => *op,
            DmaBackend::Shared(op) => op.as_ref(),
        }
    }

    fn map_shared_translated(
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

    fn check_alloc_handle(
        &self,
        handle: &DmaAllocHandle,
        constraints: DmaConstraints,
    ) -> Result<(), DmaError> {
        check_dma_range(handle.dma_addr(), handle.size(), constraints)?;
        check_dma_align(handle.dma_addr(), handle.align().max(constraints.align))?;
        Ok(())
    }

    fn check_map_handle(
        &self,
        handle: &DmaMapHandle,
        constraints: DmaConstraints,
    ) -> Result<(), DmaError> {
        check_dma_range(handle.dma_addr(), handle.size(), constraints)?;
        check_dma_align(handle.dma_addr(), handle.align().max(constraints.align))?;
        Ok(())
    }
}

fn narrow_constraints(base: DmaConstraints, requested: DmaConstraints) -> DmaConstraints {
    let align = if !base.align.max(1).is_power_of_two() {
        base.align
    } else if !requested.align.max(1).is_power_of_two() {
        requested.align
    } else {
        base.align.max(requested.align).max(1)
    };
    let boundary = match (base.boundary, requested.boundary) {
        (Some(base), Some(requested)) => Some(common_boundary(base.max(1), requested.max(1))),
        (base, requested) => base.or(requested),
    };
    DmaConstraints {
        addr_mask: base.addr_mask.min(requested.addr_mask),
        align,
        boundary,
        max_segment_size: narrower_limit(base.max_segment_size, requested.max_segment_size),
        max_segments: narrower_limit(base.max_segments, requested.max_segments),
    }
}

fn common_boundary(mut a: usize, mut b: usize) -> usize {
    // A divisor of both periods cannot allow a segment to cross either
    // original boundary. For nested periods this is the shorter one.
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn narrower_limit<T: Ord>(base: Option<T>, requested: Option<T>) -> Option<T> {
    match (base, requested) {
        (Some(base), Some(requested)) => Some(base.min(requested)),
        (base, requested) => base.or(requested),
    }
}

/// Validates both alignments before taking the stricter one.
///
/// Taking the numerical maximum alone could turn an invalid alignment into a
/// legal one that is not a multiple of the original. Zero adds no constraint.
fn dma_alignment(base: usize, requested: usize) -> Result<usize, DmaError> {
    let base = Layout::from_size_align(0, base.max(1))?.align();
    let requested = Layout::from_size_align(0, requested.max(1))?.align();
    Ok(base.max(requested))
}

fn check_dma_range(
    addr: DmaAddr,
    size: usize,
    constraints: DmaConstraints,
) -> Result<(), DmaError> {
    let start = addr.as_u64();
    let in_mask = if size == 0 {
        start <= constraints.addr_mask
    } else {
        start
            .checked_add(size.saturating_sub(1) as u64)
            .map(|end| end <= constraints.addr_mask)
            .unwrap_or(false)
    };

    if !in_mask {
        return Err(DmaError::DmaMaskNotMatch {
            addr,
            mask: constraints.addr_mask,
        });
    }

    if let Some(max) = constraints.max_segment_size
        && size > max
    {
        return Err(DmaError::SegmentTooLarge { size, max });
    }

    if let Some(boundary) = constraints.boundary
        && size > 0
    {
        let boundary = boundary.max(1) as u64;
        let end = start + size.saturating_sub(1) as u64;
        if start / boundary != end / boundary {
            return Err(DmaError::BoundaryCross {
                addr,
                size,
                boundary: boundary as usize,
            });
        }
    }

    Ok(())
}

fn check_dma_align(addr: DmaAddr, align: usize) -> Result<(), DmaError> {
    let align = align.max(1);
    if !addr.as_u64().is_multiple_of(align as u64) {
        return Err(DmaError::AlignMismatch {
            required: align,
            address: addr,
        });
    }
    Ok(())
}
