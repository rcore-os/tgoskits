//! dma-buf storage shared by heap fds, VMA anchors and importers.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
#[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
use core::ffi::c_int;
use core::{borrow::Borrow, ffi::c_void, mem::ManuallyDrop, num::NonZeroUsize, ptr};

use ax_alloc::{PageRequest, Placement, UsageKind};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_mm::{CpuSync, MmError, SharedBuffer};
use axfs_ng_vfs::VfsError;
use axpoll::{IoEvents, Pollable};
use dma_api::{
    ByteRange, CpuMemoryType, DeviceDma, DmaAccessError, DmaDirection, DmaError, DmaMapping,
};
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

#[cfg(feature = "rknpu")]
mod npu;
#[cfg(feature = "rknpu")]
mod quota;

#[cfg(feature = "rknpu")]
pub(crate) use npu::{NpuRegistration, ObjectToken, map_rknpu_error};
#[cfg(feature = "rknpu")]
pub(crate) use quota::GemOwner;

struct DmaBufAlloc {
    buffer: ManuallyDrop<Arc<SharedBuffer>>,
    #[cfg(feature = "rknpu")]
    npu: Mutex<npu::Registration>,
    #[cfg(feature = "rknpu")]
    quota: Option<quota::GemReservation>,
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
            // Do not restore CPU attributes while another reference survives.
            #[cfg(feature = "rknpu")]
            self.keep_quarantined_charge();
            return;
        };
        // SAFETY: same final-owner invariant. ax-mm quarantines failed restores.
        if let Err(error) = unsafe { buffer.release_after_retirement() } {
            error!("dma-buf retirement failed: {error}");
            #[cfg(feature = "rknpu")]
            self.keep_quarantined_charge();
        }
    }
}

#[cfg(feature = "rknpu")]
impl DmaBufAlloc {
    fn keep_quarantined_charge(&mut self) {
        // Quarantined pages are not available to satisfy new allocations.
        if let Some(quota) = self.quota.take() {
            core::mem::forget(quota);
        }
    }
}

pub struct DmaBufFile {
    alloc: Arc<DmaBufAlloc>,
    access: u32,
    /// The mapping keeps `alloc` alive, never this file. The last fd can
    /// release it without waiting for an unrelated decoder submission.
    #[cfg(feature = "jpeg")]
    jpeg: Mutex<Option<(DeviceDma, DmaMapping)>>,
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
        let buffer = SharedBuffer::allocate(request, size, memory_type).map_err(map_alloc_error)?;
        Self::from_buffer(
            buffer,
            access,
            #[cfg(feature = "rknpu")]
            None,
        )
    }

    /// Allocates initialized NPU storage under the file and device quotas.
    #[cfg(feature = "rknpu")]
    pub(crate) fn for_npu(
        owner: &GemOwner,
        dma: &DeviceDma,
        size: usize,
        memory_type: CpuMemoryType,
    ) -> StarryResult<Self> {
        let quota = quota::GemReservation::reserve(owner, size)?;
        let buffer = SharedBuffer::allocate_for_device(dma, quota.bytes(), memory_type)
            .map_err(map_alloc_error)?;
        let actual_type = buffer.cpu_memory_type();
        let file = Self::from_buffer(buffer, linux_raw_sys::general::O_RDWR, Some(quota))?;
        if actual_type != memory_type {
            // Never publish a differently cached alias. The unpublished owner
            // retires the allocation (and quota) through the regular drop path.
            return Err(StarryError::OperationNotSupported);
        }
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

    /// Return the whole-file view for the decoder. A later job can reverse
    /// the direction, so only the individual accesses narrow permissions.
    #[cfg(feature = "jpeg")]
    pub(crate) fn jpeg_mapping(&self, dma: &DeviceDma) -> Result<DmaMapping, DmaAccessError> {
        if self.is_quarantined() {
            return Err(DmaAccessError::Quarantined);
        }
        let mut slot = self.jpeg.lock();
        if let Some((device, mapping)) = slot.as_ref() {
            if !equivalent_dma(device, dma) {
                return Err(DmaAccessError::WrongOwner);
            }
            if mapping.is_quarantined() {
                return Err(DmaAccessError::Quarantined);
            }
            return Ok(mapping.clone());
        }
        let mapping = self.alloc
            .buffer
            .attach_with_owner(dma, DmaDirection::Bidirectional, self.alloc.clone())?;
        *slot = Some((dma.clone(), mapping.clone()));
        Ok(mapping)
    }

    /// Whether the underlying shared storage gate has entered terminal quarantine.
    pub(crate) fn is_quarantined(&self) -> bool {
        self.alloc.buffer.access_gate().is_quarantined()
    }

    /// Size of the allocation in bytes (page-rounded up from the request).
    ///
    /// Accelerator import paths use this to bound-check every imported buffer before
    /// an MMU-off DMA (a plane must not address past its buffer).
    #[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
    pub fn size(&self) -> usize {
        self.alloc.buffer.len().get()
    }

    fn from_buffer(
        buffer: SharedBuffer,
        access: u32,
        #[cfg(feature = "rknpu")] quota: Option<quota::GemReservation>,
    ) -> StarryResult<Self> {
        let alloc = Arc::try_new(DmaBufAlloc {
            buffer: ManuallyDrop::new(Arc::new(buffer)),
            #[cfg(feature = "rknpu")]
            npu: Mutex::new(npu::Registration::default()),
            #[cfg(feature = "rknpu")]
            quota,
        })
        .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            alloc,
            access,
            #[cfg(feature = "jpeg")]
            jpeg: Mutex::new(None),
            export: Mutex::new(None),
        })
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

/// Resolve a userspace dma-buf fd to its backing contiguous allocation. Returns
/// `None` if the fd is not one of our shareable contiguous buffers (e.g. a
/// socket, pipe, or regular file) — callers reject with `EINVAL`.
///
/// Resolving a file grants no device address; each importer must attach it.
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
        let flags = crate::mm::UserConstPtr::<u64>::from(arg).read(current)?;
        let CpuSyncRequest {
            phase,
            action,
            fence_direction,
        } = decode_cpu_sync(flags)?;
        check_begin_sync_allowed(phase, self.is_quarantined()).map_err(map_access_error)?;
        // PRIME importers publish fences on this same reservation object.
        // No file or allocator lock is held across an interruptible wait.
        let owner = self.export_buffer()?;
        use crate::compat::drm::buffer::dma_buf::{
            dma_buf_begin_cpu_access, dma_buf_end_cpu_access,
        };
        let sync = |action| -> StarryResult<()> {
            let size = self.alloc.buffer.len().get();
            let range = ByteRange::new(0, size, size).map_err(map_access_error)?;
            self.alloc
                .buffer
                .sync_range(action, range)
                .map_err(map_access_error)?;
            Ok(())
        };
        if let Some(CpuSync::PublishCpuWrites) = action {
            sync(CpuSync::PublishCpuWrites)?;
        }
        // SAFETY: This reference retains the reservation object used by PRIME
        // throughout the wait. Neither the export mutex nor the access gate is held.
        let result = unsafe {
            match phase {
                CpuAccessPhase::Begin => {
                    dma_buf_begin_cpu_access(owner.buffer().as_ptr(), fence_direction)
                }
                CpuAccessPhase::End => {
                    dma_buf_end_cpu_access(owner.buffer().as_ptr(), fence_direction)
                }
            }
        };
        if result == -crate::compat::drm::runtime::config::ERESTARTSYS {
            return Err(StarryError::Interrupted);
        }
        if result < 0 {
            return Err(crate::Errno::new(result.saturating_neg()).into());
        }
        // Recheck after the interruptible fence wait so `START|WRITE` cannot
        // admit CPU access if the backing became quarantined while waiting.
        check_begin_sync_allowed(phase, self.is_quarantined()).map_err(map_access_error)?;
        if let Some(CpuSync::AcquireDeviceWrites) = action {
            sync(CpuSync::AcquireDeviceWrites)?;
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
        if self.is_quarantined() {
            return Err(map_access_error(DmaAccessError::Quarantined).into());
        }
        // Retain the allocation for the lifetime of the mapping so the pages are
        // not freed if userspace closes the fd while it is still mapped.
        Ok(Some(SharedMapping::shared_buffer(
            self.alloc.clone(),
            crate::mm::OffsetMode::Bytes,
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuAccessPhase {
    Begin,
    End,
}

struct CpuSyncRequest {
    phase: CpuAccessPhase,
    action: Option<CpuSync>,
    fence_direction: i32,
}

fn decode_cpu_sync(flags: u64) -> StarryResult<CpuSyncRequest> {
    const READ: u64 = 1;
    const WRITE: u64 = 2;
    const RW: u64 = READ | WRITE;
    const END: u64 = 4;

    if flags & !(RW | END) != 0 {
        return Err(StarryError::InvalidInput);
    }
    let phase = if flags & END == 0 {
        CpuAccessPhase::Begin
    } else {
        CpuAccessPhase::End
    };
    let mode = flags & RW;
    let fence_direction = match mode {
        READ => 2,
        WRITE => 1,
        RW => 0,
        _ => return Err(StarryError::InvalidInput),
    };
    let action = match (phase, mode) {
        (CpuAccessPhase::Begin, READ | RW) => Some(CpuSync::AcquireDeviceWrites),
        (CpuAccessPhase::End, WRITE | RW) => Some(CpuSync::PublishCpuWrites),
        _ => None,
    };
    Ok(CpuSyncRequest {
        phase,
        action,
        fence_direction,
    })
}

#[cfg(any(feature = "jpeg", feature = "rknpu"))]
fn equivalent_dma(cached: &DeviceDma, current: &DeviceDma) -> bool {
    // A narrowed capability has the same scope but a different set of limits.
    cached.same_scope(current) && cached.info().constraints() == current.info().constraints()
}

fn map_alloc_error(error: MmError) -> StarryError {
    match error {
        MmError::NoMemory => StarryError::NoMemory,
        MmError::Unsupported => StarryError::OperationNotSupported,
        MmError::InvalidInput(_) => StarryError::InvalidInput,
        _ => StarryError::BadState,
    }
}

fn check_begin_sync_allowed(
    phase: CpuAccessPhase,
    quarantined: bool,
) -> Result<(), DmaAccessError> {
    if phase == CpuAccessPhase::Begin && quarantined {
        return Err(DmaAccessError::Quarantined);
    }
    Ok(())
}

pub(crate) fn map_access_error(error: DmaAccessError) -> VfsError {
    match error {
        DmaAccessError::Dma(DmaError::NoMemory) => VfsError::NoMemory,
        DmaAccessError::Dma(DmaError::NoIova) => VfsError::StorageFull,
        DmaAccessError::Dma(DmaError::MappingFailed | DmaError::UnmapFailed)
        | DmaAccessError::Closed
        | DmaAccessError::Quarantined
        | DmaAccessError::RetirementFailed => VfsError::Io,
        DmaAccessError::Busy | DmaAccessError::Full => VfsError::ResourceBusy,
        DmaAccessError::IdExhausted => VfsError::StorageFull,
        DmaAccessError::Unsupported(_) | DmaAccessError::CpuAccessUnsupported => {
            VfsError::OperationNotSupported
        }
        _ => VfsError::InvalidInput,
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_ioctl_sync_decodes_fence_and_cache_handoffs() {
        for (flags, fence_direction) in [(1, 2), (3, 0)] {
            let start = decode_cpu_sync(flags).unwrap();
            assert_eq!(start.phase, CpuAccessPhase::Begin);
            assert_eq!(start.fence_direction, fence_direction);
            assert!(matches!(start.action, Some(CpuSync::AcquireDeviceWrites)));
        }
        for (flags, fence_direction) in [(6, 1), (7, 0)] {
            let end = decode_cpu_sync(flags).unwrap();
            assert_eq!(end.phase, CpuAccessPhase::End);
            assert_eq!(end.fence_direction, fence_direction);
            assert!(matches!(end.action, Some(CpuSync::PublishCpuWrites)));
        }
        assert!(decode_cpu_sync(2).unwrap().action.is_none());
        assert!(decode_cpu_sync(5).unwrap().action.is_none());
        assert!(decode_cpu_sync(4).is_err());
        assert!(decode_cpu_sync(9).is_err());
    }

    #[test]
    fn begin_sync_is_rejected_when_quarantined_without_blocking_end() {
        assert!(matches!(
            check_begin_sync_allowed(CpuAccessPhase::Begin, true),
            Err(DmaAccessError::Quarantined)
        ));
        assert!(check_begin_sync_allowed(CpuAccessPhase::Begin, false).is_ok());
        assert!(check_begin_sync_allowed(CpuAccessPhase::End, true).is_ok());
    }
}
