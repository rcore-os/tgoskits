//! Contiguous dma-buf storage shared by heap fds, VMA anchors and importers.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
#[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
use core::ffi::c_int;
#[cfg(feature = "rknpu")]
use core::num::NonZeroU64;
use core::{borrow::Borrow, ffi::c_void, mem::ManuallyDrop, num::NonZeroUsize, ptr};

#[cfg(feature = "rknpu")]
use ax_alloc::PageSegment;
use ax_alloc::{PageRequest, Placement, UsageKind};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_mm::{CpuSyncPhase, MmError, SharedBuffer};
use axpoll::{IoEvents, Pollable};
use dma_api::{CpuMemoryType, DeviceDma, DmaDirection, DmaMapping};
#[cfg(feature = "rknpu")]
use dma_api::{DmaAddr, DmaDomainId, DmaPhysAddr, DmaSegment};
use linux_raw_sys::general::DMA_BUF_MAGIC;

use super::{FileLike, Kstat, StatfsIdentity, dma_buf_seek};
use crate::{
    StarryError, StarryResult,
    compat::drm::{
        buffer::{
            dma_buf::BufferRef,
            prime::{
                DmaBuf, DmaBufAttachment, DmaBufExportInfo, DmaBufOps, attachment_errno,
                unmap_direct,
            },
        },
        session::anon_file::File as AnonymousFile,
    },
    mm::SharedMapping,
    sync::Mutex,
};

struct DmaBufAlloc {
    buffer: ManuallyDrop<Arc<SharedBuffer>>,
    #[cfg(feature = "rknpu")]
    segment: PageSegment,
    #[cfg(feature = "rknpu")]
    _quota: Option<ax_driver::rknpu::GemReservation>,
}

impl Borrow<SharedBuffer> for DmaBufAlloc {
    fn borrow(&self) -> &SharedBuffer {
        &self.buffer
    }
}

impl Drop for DmaBufAlloc {
    fn drop(&mut self) {
        // SAFETY: this private owner is retained by every VMA, PRIME export
        // and accelerator job until its mappings and accesses are retired.
        // Only the final Arc runs Drop, and the field is taken exactly once.
        let buffer = unsafe { ManuallyDrop::take(&mut self.buffer) };
        let Ok(buffer) = Arc::try_unwrap(buffer) else {
            // An unretired attachment still owns this run. Its last drop
            // quarantines NC memory instead of restoring active translations.
            return;
        };
        // SAFETY: same final-owner invariant. ax-mm quarantines failed restores.
        if let Err(error) = unsafe { buffer.release_after_retirement() } {
            error!("dma-buf retirement failed: {error}");
        }
    }
}

pub struct DmaBufFile {
    alloc: Arc<DmaBufAlloc>,
    access: u32,
    /// Repeated imports of this heap file share one DMA-BUF identity.
    /// The exported private owner retains the allocation, never this wrapper,
    /// so the VFS fd and the DMA-BUF file do not form an ownership cycle.
    export: Mutex<Option<BufferRef>>,
}

impl DmaBufFile {
    pub(crate) fn alloc(
        len: usize,
        placement: Placement,
        memory_type: CpuMemoryType,
        access: u32,
    ) -> StarryResult<Self> {
        let size = len
            .checked_next_multiple_of(PAGE_SIZE_4K)
            .and_then(NonZeroUsize::new)
            .ok_or(StarryError::InvalidInput)?;
        let count =
            NonZeroUsize::new(size.get() / PAGE_SIZE_4K).ok_or(StarryError::InvalidInput)?;
        let mut request = PageRequest::contiguous(count, UsageKind::Dma);
        request.placement = placement;
        let buffer =
            SharedBuffer::allocate(request, size, memory_type).map_err(|error| match error {
                MmError::NoMemory => StarryError::NoMemory,
                MmError::Unsupported => StarryError::OperationNotSupported,
                MmError::InvalidInput(_) => StarryError::InvalidInput,
                _ => StarryError::BadState,
            })?;
        let Some(segment) = buffer.contiguous_segment() else {
            // SAFETY: the rejected allocation was never published.
            unsafe { buffer.release_after_retirement() }.map_err(|_| StarryError::BadState)?;
            return Err(StarryError::BadState);
        };
        #[cfg(not(feature = "rknpu"))]
        let _ = segment;
        let alloc = Arc::try_new(DmaBufAlloc {
            buffer: ManuallyDrop::new(Arc::new(buffer)),
            #[cfg(feature = "rknpu")]
            segment,
            #[cfg(feature = "rknpu")]
            _quota: None,
        })
        .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            alloc,
            access,
            export: Mutex::new(None),
        })
    }

    #[cfg(feature = "rknpu")]
    pub(crate) fn for_npu(
        quota: ax_driver::rknpu::GemReservation,
        memory_type: CpuMemoryType,
        translated: bool,
    ) -> StarryResult<Self> {
        use ax_memory_addr::{PhysAddr, PhysAddrRange};
        let placement = if translated {
            // Translated IOMMU v2 maps 32-bit IOVAs onto 40-bit physical RAM.
            Placement::Anywhere
        } else {
            Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(0),
                PhysAddr::from_usize(1usize << 32),
            ))
        };
        let mut file = Self::alloc(
            quota.bytes(),
            placement,
            memory_type,
            linux_raw_sys::general::O_RDWR,
        )?;
        Arc::get_mut(&mut file.alloc)
            .ok_or(StarryError::BadState)?
            ._quota = Some(quota);
        Ok(file)
    }

    #[cfg(feature = "rknpu")]
    pub(crate) fn gem_mapping(&self) -> SharedMapping {
        SharedMapping::shared_buffer(self.alloc.clone(), crate::mm::OffsetMode::Resolved)
    }

    /// Stable identity of the underlying backing allocation across repeated imports.
    #[cfg(feature = "rknpu")]
    pub(crate) fn owner_key(&self) -> usize {
        Arc::as_ptr(&self.alloc) as usize
    }

    /// Transfer a new reference to the descriptor lookup caller.
    pub(crate) fn get_drm_file(&self) -> *mut AnonymousFile {
        self.export_buffer()
            .map_or(ptr::null_mut(), BufferRef::into_file)
    }

    fn export_buffer(&self) -> StarryResult<BufferRef> {
        let mut cached = self.export.lock();
        if let Some(buffer) = cached.as_ref() {
            return Ok(buffer.clone());
        }
        let owner = Box::try_new(StarryDmaBufExport {
            alloc: self.alloc.clone(),
        })
        .map_err(|_| StarryError::NoMemory)?;
        let owner = Box::into_raw(owner);
        let info = DmaBufExportInfo {
            exp_name: c"starry-dma-heap".as_ptr(),
            owner: ptr::null_mut(),
            ops: &STARRY_DMABUF_OPS,
            size: self.alloc.buffer.mapped_len(),
            flags: 0,
            resv: ptr::null_mut(),
            r#priv: owner.cast::<c_void>(),
        };
        // SAFETY: The static operations retain the allocation through the
        // private owner and support release by the final importing task.
        let buffer = unsafe { BufferRef::export(&info) }.map_err(|error| {
            // SAFETY: Failed export leaves the private owner with the caller.
            unsafe { drop(Box::from_raw(owner)) };
            crate::Errno::new(error.saturating_neg())
        })?;
        *cached = Some(buffer.clone());
        Ok(buffer)
    }

    /// Import into the same device pool that will validate and execute the blit.
    #[cfg(feature = "rga")]
    pub(crate) fn map_for_blit(
        &self,
        device: &mut rockchip_rga::RockchipRga,
        direction: dma_api::DmaDirection,
    ) -> StarryResult<dma_api::DmaMapping> {
        self.alloc
            .buffer
            .attach_with_owner(device.dma(), direction, self.alloc.clone())
            .map_err(|error| match error {
                dma_api::DmaAccessError::Dma(dma_api::DmaError::NoMemory) => StarryError::NoMemory,
                _ => StarryError::InvalidInput,
            })
    }

    /// Physical base address.
    #[cfg(feature = "rknpu")]
    pub fn phys_base(&self) -> usize {
        self.alloc.segment.physical_start.as_usize()
    }

    /// Size of the allocation in bytes (page-rounded up from the request).
    ///
    /// Accelerator import paths use this to bound-check every imported buffer before
    /// an MMU-off DMA (a plane must not address past its buffer).
    #[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
    pub fn size(&self) -> usize {
        self.alloc.buffer.mapped_len()
    }
}

#[cfg(feature = "jpeg")]
pub(crate) use access::DmaBufAccess;

#[cfg(feature = "jpeg")]
mod access {
    use alloc::vec::Vec;

    use dma_api::{DmaAccessError, DmaAccessId, DmaAccessPool};

    use super::*;

    /// One hardware submission. The controller retains this object until
    /// completion or a confirmed reset, including after the waiting fd closes.
    pub(crate) struct DmaBufAccess {
        dma: DeviceDma,
        pool: DmaAccessPool,
        owners: Vec<(Arc<DmaBufAlloc>, DmaAccessId)>,
    }

    impl DmaBufAccess {
        pub(crate) fn new(dma: &DeviceDma, capacity: usize) -> StarryResult<Self> {
            let capacity = NonZeroUsize::new(capacity).ok_or(StarryError::InvalidInput)?;
            let pool =
                DmaAccessPool::new(dma.clone(), capacity).map_err(|_| StarryError::NoMemory)?;
            let mut owners = Vec::new();
            owners
                .try_reserve_exact(capacity.get())
                .map_err(|_| StarryError::NoMemory)?;
            Ok(Self {
                dma: dma.clone(),
                pool,
                owners,
            })
        }

        /// Multiple planes or registers may name the same backing. Reserve
        /// it once for the whole command, including in-place operations.
        pub(crate) fn attach(&mut self, file: &DmaBufFile) -> StarryResult<u64> {
            let id = if let Some((_, id)) = self
                .owners
                .iter()
                .find(|(owner, _)| Arc::ptr_eq(owner, &file.alloc))
            {
                id
            } else {
                let direction = DmaDirection::Bidirectional;
                let mapping = file
                    .alloc
                    .buffer
                    .attach_with_owner(&self.dma, direction, file.alloc.clone())
                    .map_err(access_error)?;
                let id = self
                    .pool
                    .begin_access(&mapping, direction)
                    .map_err(access_error)?;
                self.owners.push((file.alloc.clone(), id));
                &self.owners.last().expect("just reserved access").1
            };
            let [segment] = self.pool.segments(id).map_err(access_error)? else {
                return Err(StarryError::InvalidInput);
            };
            if segment.len.get() != file.size() {
                return Err(StarryError::InvalidInput);
            }
            Ok(segment.addr.as_u64())
        }
    }

    fn access_error(error: DmaAccessError) -> StarryError {
        match error {
            DmaAccessError::Busy | DmaAccessError::Full => StarryError::ResourceBusy,
            DmaAccessError::Dma(dma_api::DmaError::NoMemory) => StarryError::NoMemory,
            _ => StarryError::InvalidInput,
        }
    }

    impl Drop for DmaBufAccess {
        fn drop(&mut self) {
            for (_, id) in &self.owners {
                // SAFETY: before publication the device cannot see these
                // addresses. After publication the controller owns the batch
                // until hardware completion or a verified stop.
                if let Err(error) = unsafe { self.pool.retire_after_stop(id) } {
                    error!("dma-buf access retirement failed: {error}");
                }
            }
        }
    }
}

struct StarryDmaBufExport {
    alloc: Arc<DmaBufAlloc>,
}

static STARRY_DMABUF_OPS: DmaBufOps = DmaBufOps {
    attach: None,
    detach: None,
    pin: None,
    unpin: None,
    map_dma_buf: Some(starry_dmabuf_map),
    unmap_dma_buf: Some(unmap_direct),
    release: Some(starry_dmabuf_release),
    begin_cpu_access: None,
    end_cpu_access: None,
};

/// # Safety
/// If non-null, `attachment` must point to a live `DmaBufAttachment` initialized by the DMA-BUF subsystem.
unsafe fn starry_dmabuf_map(
    attachment: *mut DmaBufAttachment,
    dma: &DeviceDma,
    direction: DmaDirection,
) -> Result<DmaMapping, i32> {
    if attachment.is_null() {
        return Err(-crate::compat::drm::runtime::config::EINVAL);
    }
    // SAFETY: dma_buf_map_attachment invokes this callback with a live
    // DmaBufAttachment owned by the DMA-BUF core.
    let dma_buf = unsafe { (*attachment).dmabuf };
    // SAFETY: `dma_buf` is non-null and valid, accessing `r#priv` field.
    if dma_buf.is_null() || unsafe { (*dma_buf).r#priv.is_null() } {
        return Err(-crate::compat::drm::runtime::config::EINVAL);
    }
    // SAFETY: `r#priv` was verified non-null and points to the live `StarryDmaBufExport` installed during export.
    let owner = unsafe { &*(*dma_buf).r#priv.cast::<StarryDmaBufExport>() };
    owner
        .alloc
        .buffer
        .attach_with_owner(dma, direction, owner.alloc.clone())
        .map_err(attachment_errno)
}

/// # Safety
/// If non-null, `dma_buf` must point to a live `DmaBuf` whose exporter is `STARRY_DMABUF_OPS`.
unsafe extern "C" fn starry_dmabuf_release(dma_buf: *mut DmaBuf) {
    // SAFETY: `dma_buf` is verified non-null before dereferencing `r#priv`.
    if dma_buf.is_null() || unsafe { (*dma_buf).r#priv.is_null() } {
        return;
    }
    // SAFETY: `r#priv` is non-null and was created via `Box::into_raw` during `dma_buf_export`.
    let owner = unsafe { Box::from_raw((*dma_buf).r#priv.cast::<StarryDmaBufExport>()) };
    // SAFETY: `dma_buf` is valid; clears private pointer to prevent double-free.
    unsafe { (*dma_buf).r#priv = ptr::null_mut() };
    drop(owner);
}

#[cfg(feature = "rknpu")]
mod rknpu_gem {
    use ax_driver::rknpu::{self, GemBufferInfo, GemImport, GemMapped, RknpuError};
    use dma_api::{DmaAccessError, DmaAccessId, DmaAccessPool};

    use super::*;

    /// Per-submission lease keeping the pre-mapped `DmaMapping` alive and
    /// synchronized until hardware completion or confirmed pre-submit rollback.
    struct DmaBufJobGuard {
        pool: ManuallyDrop<DmaAccessPool>,
        id: DmaAccessId,
        // Held until `retire_after_stop` confirms retirement so a failed retire
        // keeps the mapping and its exporter pin quarantined.
        _mapping: ManuallyDrop<DmaMapping>,
    }

    impl Drop for DmaBufJobGuard {
        fn drop(&mut self) {
            // SAFETY: the NPU driver drops this guard only after confirming
            // completion or rolling back before publication. On error both the
            // pool and mapping stay quarantined inside `ManuallyDrop`.
            match unsafe { self.pool.retire_after_stop(&self.id) } {
                Ok(()) => unsafe {
                    ManuallyDrop::drop(&mut self._mapping);
                    ManuallyDrop::drop(&mut self.pool);
                },
                Err(error) => {
                    error!(
                        "rknpu: dma-buf access retirement failed; quarantining mapping: {error}"
                    );
                }
            }
        }
    }

    struct DmaBufGemMapping {
        alloc: Arc<DmaBufAlloc>,
        dma: DeviceDma,
        mapping: DmaMapping,
        info: GemBufferInfo,
        owner_key: usize,
        is_translated: bool,
    }

    // SAFETY: `info` is immutable and produced by mapping `alloc`'s live pages
    // into `dma` before construction. `owner_key` uniquely identifies `alloc`.
    // `begin_access` leases the same `mapping` without reallocating its device
    // address, and `DmaBufJobGuard` quarantines it if retirement fails.
    unsafe impl GemMapped for DmaBufGemMapping {
        fn info(&self) -> GemBufferInfo {
            self.info
        }

        fn owner_key(&self) -> usize {
            self.owner_key
        }

        fn begin_access(&self) -> Result<Box<dyn Send + Sync>, RknpuError> {
            let mut pool = DmaAccessPool::new(self.dma.clone(), NonZeroUsize::MIN)
                .map_err(|_| RknpuError::OutOfMemory)?;
            let id = pool
                .begin_access(&self.mapping, DmaDirection::Bidirectional)
                .map_err(|error| match error {
                    DmaAccessError::Busy | DmaAccessError::Full => RknpuError::DeviceBusy,
                    DmaAccessError::Dma(dma_api::DmaError::NoMemory) => RknpuError::OutOfMemory,
                    _ => RknpuError::DmaError,
                })?;
            // Construct the guard immediately so every subsequent error retires
            // the lease instead of leaking the reservation.
            let guard = DmaBufJobGuard {
                pool: ManuallyDrop::new(pool),
                id,
                _mapping: ManuallyDrop::new(self.mapping.clone()),
            };
            let segments = guard
                .pool
                .segments(&guard.id)
                .map_err(|_| RknpuError::DmaError)?;
            let [segment] = segments else {
                return Err(RknpuError::DmaError);
            };
            if segment.addr.as_u64() != self.info.dma_addr || segment.len.get() != self.info.size {
                return Err(if self.is_translated {
                    RknpuError::IommuError
                } else {
                    RknpuError::DmaError
                });
            }
            Ok(Box::try_new(guard).map_err(|_| RknpuError::OutOfMemory)?)
        }

        fn sync_cpu(&self, end: bool, offset: usize, len: usize) -> Result<(), RknpuError> {
            let _access = self
                .alloc
                .buffer
                .access_gate()
                .try_cpu_access()
                .map_err(map_attach_error)?;
            if self.alloc.buffer.cpu_memory_type() == CpuMemoryType::WriteBack && len != 0 {
                // This import has one contiguous, page-aligned backing. GEM
                // checked offset and length against that allocation, not IOVA.
                let start = self.info.obj_addr + offset;
                sync_cache_range(start, len, end);
            }
            Ok(())
        }
    }

    fn sync_cache_range(start: usize, len: usize, to_device: bool) {
        use ax_plat::mem::{DCacheOp, dcache_range};
        if to_device {
            dcache_range(DCacheOp::Clean, start.into(), len);
            return;
        }
        // Preserve dirty neighbours at unaligned edges. As with Linux DMA,
        // simultaneous writers must never share a cache line with a device.
        #[cfg(target_arch = "aarch64")]
        {
            let line = ax_cpu::cache::dcache_line_size_from_ctr();
            let end = start + len;
            let first = start.next_multiple_of(line);
            let last = end & !(line - 1);
            if first > start {
                dcache_range(
                    DCacheOp::CleanInvalidate,
                    start.into(),
                    first.min(end) - start,
                );
            }
            if last > first {
                dcache_range(DCacheOp::Invalidate, first.into(), last - first);
            }
            if end > last && last >= first {
                dcache_range(DCacheOp::CleanInvalidate, last.into(), end - last);
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        dcache_range(DCacheOp::Invalidate, start.into(), len);
    }

    // SAFETY: `owner_key` identifies the backing `Arc<DmaBufAlloc>`.
    // `map_for_device` establishes a stable device address before returning:
    // Direct translates through `dma.translate_direct_range` (never assuming
    // phys == dma), and Translated maps backing pages into the NPU's bound
    // IOMMU domain while keeping `alloc` retained until confirmed unmap.
    unsafe impl GemImport<rknpu::GemMapper> for DmaBufFile {
        fn owner_key(&self) -> usize {
            self.owner_key()
        }

        fn map_for_device(
            &self,
            dma: &DeviceDma,
            mapper: Option<&rknpu::GemMapper>,
        ) -> Result<Arc<dyn GemMapped>, RknpuError> {
            let size = self.size();
            let obj_addr = self.alloc.segment.virtual_start.as_usize();
            let pa = self.phys_base() as u64;
            let (mapping, dma_addr, is_translated) = match dma.info().domain() {
                DmaDomainId::Direct => self.map_direct(dma, pa, size)?,
                DmaDomainId::Translated(_) => {
                    self.map_translated(dma, mapper.ok_or(RknpuError::IommuError)?, pa, size)?
                }
            };
            let mapped = Arc::try_new(DmaBufGemMapping {
                alloc: self.alloc.clone(),
                dma: dma.clone(),
                mapping,
                info: GemBufferInfo {
                    obj_addr,
                    dma_addr,
                    size,
                },
                owner_key: self.owner_key(),
                is_translated,
            })
            .map_err(|_| RknpuError::OutOfMemory)?;
            Ok(mapped)
        }
    }

    impl DmaBufFile {
        fn map_direct(
            &self,
            dma: &DeviceDma,
            pa: u64,
            size: usize,
        ) -> Result<(DmaMapping, u64, bool), RknpuError> {
            let len_u64 = NonZeroU64::new(size as u64).ok_or(RknpuError::InvalidParameter)?;
            let dma_addr = dma
                .translate_direct_range(DmaPhysAddr::new(pa), len_u64)
                .map_err(|_| RknpuError::DmaError)?
                .as_u64();
            if !device_addr_fits_u32(dma_addr, size) {
                return Err(RknpuError::DmaError);
            }
            let mapping = self
                .alloc
                .buffer
                .attach_with_owner(dma, DmaDirection::Bidirectional, self.alloc.clone())
                .map_err(map_attach_error)?;
            Ok((mapping, dma_addr, false))
        }

        fn map_translated(
            &self,
            dma: &DeviceDma,
            mapper: &rknpu::GemMapper,
            pa: u64,
            size: usize,
        ) -> Result<(DmaMapping, u64, bool), RknpuError> {
            // SAFETY: the exporter pins this initialized contiguous allocation.
            // The lease is owned by the shared attachment, whose access pool
            // retains it until the last confirmed stop, including on timeout.
            let owner = unsafe { mapper.map(pa, size, self.alloc.clone()) }?;
            let iova = owner.dma_addr();
            if !device_addr_fits_u32(iova, size) || iova == pa {
                return Err(RknpuError::IommuError);
            }
            let len = NonZeroUsize::new(size).ok_or(RknpuError::InvalidParameter)?;
            let segments = Box::try_new([DmaSegment::new(DmaAddr::from(iova), len)])
                .map_err(|_| RknpuError::OutOfMemory)?;
            // SAFETY: `owner` maps `self.alloc`'s live physical pages into
            // `dma`'s bound IOMMU domain with compatible cache attributes.
            // `owner` keeps `self.alloc` alive until unmap + IOTLB invalidation
            // succeed, and quarantines it if unmap fails.
            let mapping = unsafe {
                self.alloc.buffer.attach_translated_with_owner(
                    dma,
                    DmaDirection::Bidirectional,
                    segments,
                    owner,
                )
            }
            .map_err(map_attach_error)?;
            Ok((mapping, iova, true))
        }
    }

    pub(super) fn device_addr_fits_u32(addr: u64, size: usize) -> bool {
        if addr == 0 || size == 0 {
            return false;
        }
        addr.checked_add(size as u64)
            .is_some_and(|end| end - 1 <= u32::MAX as u64)
    }

    fn map_attach_error(error: DmaAccessError) -> RknpuError {
        match error {
            DmaAccessError::Busy | DmaAccessError::Full => RknpuError::DeviceBusy,
            DmaAccessError::Dma(dma_api::DmaError::NoMemory) => RknpuError::OutOfMemory,
            DmaAccessError::Dma(dma_api::DmaError::DomainMismatch { .. }) => RknpuError::IommuError,
            _ => RknpuError::DmaError,
        }
    }
}

fn sync_phase_for_dmabuf_ioctl(end: bool, direction: DmaDirection) -> Option<CpuSyncPhase> {
    // In SharedBuffer::sync_cpu_mapping:
    // - Start cleans CPU dirty lines before device access (DMA_BUF_SYNC_END + write).
    // - End invalidates stale CPU lines after device writes (DMA_BUF_SYNC_START + read).
    if end {
        matches!(
            direction,
            DmaDirection::ToDevice | DmaDirection::Bidirectional
        )
        .then_some(CpuSyncPhase::Start)
    } else {
        matches!(
            direction,
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        )
        .then_some(CpuSyncPhase::End)
    }
}

/// Resolve a userspace dma-buf fd to its backing contiguous allocation. Returns
/// `None` if the fd is not one of our shareable contiguous buffers (e.g. a
/// socket, pipe, or regular file) — callers reject with `EINVAL`.
///
/// This is the single seam every accelerator node uses to turn an fd into a
/// physical address, so JPU / RGA / NPU all resolve shared buffers identically.
#[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
pub fn resolve_contiguous_dmabuf(fd: c_int) -> Option<Arc<DmaBufFile>> {
    let file = super::get_file_like(fd).ok()?;
    file.downcast_arc::<DmaBufFile>().ok()
}

impl Pollable for DmaBufFile {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    /// # Safety
    /// Implementation is a no-op; caller must provide a valid sink reference.
    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }
}

impl FileLike for DmaBufFile {
    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> StarryResult<usize> {
        if cmd != linux_raw_sys::ioctl::DMA_BUF_IOCTL_SYNC {
            return Err(StarryError::NotATty);
        }
        const READ: u64 = 1;
        const WRITE: u64 = 2;
        const RW: u64 = READ | WRITE;
        const END: u64 = 4;
        let flags = crate::mm::UserConstPtr::<u64>::from(arg).read(current)?;
        if flags & !(RW | END) != 0 {
            return Err(StarryError::InvalidInput);
        }
        let (direction, dma_direction) = match flags & RW {
            READ => (2, dma_api::DmaDirection::FromDevice),
            WRITE => (1, dma_api::DmaDirection::ToDevice),
            RW => (0, dma_api::DmaDirection::Bidirectional),
            _ => return Err(StarryError::InvalidInput),
        };
        let end = flags & END != 0;
        // PRIME importers publish fences on this same reservation object.
        // No file or allocator lock is held across an interruptible wait.
        let owner = self.export_buffer()?;
        use crate::compat::drm::buffer::dma_buf::{
            dma_buf_begin_cpu_access, dma_buf_end_cpu_access,
        };
        // The NPU uses synchronous submissions rather than implicit PRIME
        // fences. A late job may still own these pages after a timeout.
        // Exclude device access for the cache operation, not the fence wait.
        let synchronize = |phase| -> StarryResult<()> {
            let _access = self
                .alloc
                .buffer
                .access_gate()
                .try_cpu_access()
                .map_err(|_| StarryError::ResourceBusy)?;
            self.alloc.buffer.sync_cpu_mapping(phase, dma_direction);
            Ok(())
        };
        // SAFETY: This reference retains the same export used by PRIME
        // throughout the wait, with the cache mutex already released.
        let result = unsafe {
            if end {
                if let Some(phase) = sync_phase_for_dmabuf_ioctl(true, dma_direction) {
                    synchronize(phase)?;
                }
                dma_buf_end_cpu_access(owner.buffer().as_ptr(), direction)
            } else {
                dma_buf_begin_cpu_access(owner.buffer().as_ptr(), direction)
            }
        };
        if result == -crate::compat::drm::runtime::config::ERESTARTSYS {
            return Err(StarryError::Interrupted);
        }
        if result < 0 {
            return Err(crate::Errno::new(result.saturating_neg()).into());
        }
        if !end && let Some(phase) = sync_phase_for_dmabuf_ioctl(false, dma_direction) {
            synchronize(phase)?;
        }
        Ok(0)
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(DMA_BUF_MAGIC))
    }

    fn seek(&self, pos: ax_io::SeekFrom) -> StarryResult<u64> {
        dma_buf_seek(self.alloc.buffer.mapped_len() as u64, pos)
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat {
            size: self.alloc.buffer.mapped_len() as u64,
            ..Default::default()
        })
    }

    fn path(&self) -> Cow<'_, str> {
        Cow::Borrowed("/dev/dma_heap_buffer")
    }

    /// The buffer is read-write: `librockchip_mpp` gates `mmap` `PROT_WRITE` on
    /// `fcntl(fd, F_GETFL) & O_RDWR`, and it writes the stream and table buffers
    /// through the mapping, so the dma-buf fd must report read-write access.
    fn open_flags(&self) -> u32 {
        self.access
    }

    fn shared_mapping(&self, _offset: u64, _length: u64) -> StarryResult<Option<SharedMapping>> {
        // Retain the allocation for the lifetime of the mapping so the pages are
        // not freed if userspace closes the fd while it is still mapped.
        Ok(Some(SharedMapping::shared_buffer(
            self.alloc.clone(),
            crate::mm::OffsetMode::Bytes,
        )))
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_ioctl_sync_maps_start_and_end_to_matching_cache_phases() {
        assert_eq!(
            sync_phase_for_dmabuf_ioctl(true, DmaDirection::ToDevice),
            Some(CpuSyncPhase::Start)
        );
        assert_eq!(
            sync_phase_for_dmabuf_ioctl(true, DmaDirection::Bidirectional),
            Some(CpuSyncPhase::Start)
        );
        assert_eq!(
            sync_phase_for_dmabuf_ioctl(true, DmaDirection::FromDevice),
            None
        );
        assert_eq!(
            sync_phase_for_dmabuf_ioctl(false, DmaDirection::FromDevice),
            Some(CpuSyncPhase::End)
        );
        assert_eq!(
            sync_phase_for_dmabuf_ioctl(false, DmaDirection::Bidirectional),
            Some(CpuSyncPhase::End)
        );
        assert_eq!(
            sync_phase_for_dmabuf_ioctl(false, DmaDirection::ToDevice),
            None
        );
    }

    #[cfg(feature = "rknpu")]
    #[test]
    fn npu_device_addr_validation_enforces_nonzero_u32_range() {
        assert!(rknpu_gem::device_addr_fits_u32(0x1000, 0x1000));
        assert!(rknpu_gem::device_addr_fits_u32(0xFFFF_F000, 0x1000));
        assert!(!rknpu_gem::device_addr_fits_u32(0, 0x1000));
        assert!(!rknpu_gem::device_addr_fits_u32(0x1000, 0));
        assert!(!rknpu_gem::device_addr_fits_u32(0xFFFF_F000, 0x1001));
        assert!(!rknpu_gem::device_addr_fits_u32(0x1_0000_0000, 0x1000));
    }
}
