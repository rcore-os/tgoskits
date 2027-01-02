//! dma-buf storage shared by heap fds, VMA anchors and importers.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
#[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
use core::ffi::c_int;
use core::{borrow::Borrow, ffi::c_void, mem::ManuallyDrop, num::NonZeroUsize, ptr};

use ax_alloc::{PageRequest, Placement, UsageKind};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_mm::{CpuSync, MmError, SharedBuffer};
use axfs_ng_vfs::VfsError;
use axpoll::{IoEvents, Query, Readiness};
use dma_api::{
    ByteRange, CpuMemoryType, DeviceDma, DmaAccessError, DmaCpuAccess, DmaDirection, DmaError,
    DmaMapping,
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

enum CpuAccessState {
    Idle,
    Starting,
    Active {
        direction: core::ffi::c_int,
        guard: DmaCpuAccess,
    },
    Ending,
}

/// Shared underlying dma-buf resources retained by open files, GEM handles,
/// and PRIME imports without pinning any file's CPU access session.
pub(crate) struct DmaBufBacking {
    alloc: Arc<DmaBufAlloc>,
    /// The mapping keeps `alloc` alive, never this backing or any file. A
    /// decoder submission does not pin a file's CPU access session.
    #[cfg(feature = "jpeg")]
    jpeg: Mutex<Option<(DeviceDma, DmaMapping)>>,
    /// Repeated exports of this backing share one DMA-BUF identity and
    /// reservation object. The exported private owner retains `alloc`, never
    /// this wrapper, so the export cache and the DMA-BUF file form no cycle.
    export: Mutex<Option<BufferRef>>,
}

impl DmaBufBacking {
    pub(crate) fn alloc(
        len: usize,
        placement: Placement,
        memory_type: CpuMemoryType,
    ) -> StarryResult<Arc<Self>> {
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
    ) -> StarryResult<Arc<Self>> {
        let quota = quota::GemReservation::reserve(owner, size)?;
        let buffer = SharedBuffer::allocate_for_device(dma, quota.bytes(), memory_type)
            .map_err(map_alloc_error)?;
        let actual_type = buffer.cpu_memory_type();
        let backing = Self::from_buffer(buffer, Some(quota))?;
        if actual_type != memory_type {
            // Never publish a differently cached alias. The unpublished owner
            // retires the allocation (and quota) through the regular drop path.
            return Err(StarryError::OperationNotSupported);
        }
        Ok(backing)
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
            // RGA import has a narrower userspace errno contract than the
            // shared video batch API: do not expose its extra categories.
            .map_err(|error| match error {
                DmaAccessError::Dma(DmaError::NoMemory) => StarryError::NoMemory,
                DmaAccessError::Dma(DmaError::Unsupported(_)) => StarryError::OperationNotSupported,
                _ => StarryError::InvalidInput,
            })
    }

    /// Return the whole-backing view for the decoder. A later job can reverse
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
        let mapping = self.alloc.buffer.attach_with_owner(
            dma,
            DmaDirection::Bidirectional,
            self.alloc.clone(),
        )?;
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
    pub(crate) fn size(&self) -> usize {
        self.alloc.buffer.len().get()
    }

    fn mapped_len(&self) -> usize {
        self.alloc.buffer.mapped_len()
    }

    fn shared_mapping(&self) -> StarryResult<Option<SharedMapping>> {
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

    fn cached_export_buffer(&self) -> Option<BufferRef> {
        self.export.lock().clone()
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

    fn from_buffer(
        buffer: SharedBuffer,
        #[cfg(feature = "rknpu")] quota: Option<quota::GemReservation>,
    ) -> StarryResult<Arc<Self>> {
        let alloc = Arc::try_new(DmaBufAlloc {
            buffer: ManuallyDrop::new(Arc::new(buffer)),
            #[cfg(feature = "rknpu")]
            npu: Mutex::new(npu::Registration::default()),
            #[cfg(feature = "rknpu")]
            quota,
        })
        .map_err(|_| StarryError::NoMemory)?;
        Arc::try_new(Self {
            alloc,
            #[cfg(feature = "jpeg")]
            jpeg: Mutex::new(None),
            export: Mutex::new(None),
        })
        .map_err(|_| StarryError::NoMemory)
    }
}

pub struct DmaBufFile {
    epoll_links: crate::file::EpollLinks,
    backing: Arc<DmaBufBacking>,
    access: u32,
    /// Per-open-file CPU access session pairing `Begin` and `End` across
    /// ioctls, shared by `dup`/`fork`, and finalized only when the last
    /// reference to this file drops (never retained by GEM/PRIME imports).
    cpu_access: Mutex<CpuAccessState>,
}

impl DmaBufFile {
    pub(crate) fn alloc(
        len: usize,
        placement: Placement,
        memory_type: CpuMemoryType,
        access: u32,
    ) -> StarryResult<Self> {
        let backing = DmaBufBacking::alloc(len, placement, memory_type)?;
        Ok(Self::from_backing(backing, access))
    }

    /// Creates a new open file description with its own CPU access session
    /// sharing the given underlying backing.
    pub(crate) fn from_backing(backing: Arc<DmaBufBacking>, access: u32) -> Self {
        Self {
            epoll_links: crate::file::EpollLinks::new(),
            backing,
            access,
            cpu_access: Mutex::new(CpuAccessState::Idle),
        }
    }

    /// Returns a shared reference to the underlying backing without retaining
    /// this file's CPU access session.
    #[cfg(feature = "rknpu")]
    pub(crate) fn backing(&self) -> Arc<DmaBufBacking> {
        self.backing.clone()
    }

    /// Transfer a new reference to the descriptor lookup caller.
    pub(crate) fn get_drm_file(&self) -> *mut AnonymousFile {
        self.backing.get_drm_file()
    }

    /// Import into the same device pool that will validate and execute the blit.
    #[cfg(feature = "rga")]
    pub(crate) fn map_for_blit(
        &self,
        device: &mut rockchip_rga::RockchipRga,
        direction: dma_api::DmaDirection,
    ) -> StarryResult<dma_api::DmaMapping> {
        self.backing.map_for_blit(device, direction)
    }

    /// Return the whole-file view for the decoder. A later job can reverse
    /// the direction, so only the individual accesses narrow permissions.
    #[cfg(feature = "jpeg")]
    pub(crate) fn jpeg_mapping(&self, dma: &DeviceDma) -> Result<DmaMapping, DmaAccessError> {
        self.backing.jpeg_mapping(dma)
    }

    /// Size of the allocation in bytes (page-rounded up from the request).
    ///
    /// Accelerator import paths use this to bound-check every imported buffer before
    /// an MMU-off DMA (a plane must not address past its buffer).
    #[cfg(any(feature = "jpeg", feature = "rga"))]
    pub fn size(&self) -> usize {
        self.backing.size()
    }
}

impl Drop for DmaBufFile {
    fn drop(&mut self) {
        finalize_cpu_access(
            self.cpu_access.get_mut(),
            || self.backing.is_quarantined(),
            |guard| {
                let size = self.backing.alloc.buffer.len().get();
                if let Ok(range) = ByteRange::new(0, size, size) {
                    let _ = self.backing.alloc.buffer.sync_range_with_access(
                        guard,
                        CpuSync::PublishCpuWrites,
                        range,
                    );
                }
            },
            |direction| {
                // `Begin` can only succeed after `export_buffer` populates the
                // shared cache, so never allocate a new export inside `Drop`.
                if let Some(owner) = self.backing.cached_export_buffer() {
                    // SAFETY: paired with the active `Begin` recorded in this
                    // file; `owner` retains the reservation object across cleanup.
                    let _ = unsafe {
                        crate::compat::drm::buffer::dma_buf::dma_buf_end_cpu_access(
                            owner.buffer().as_ptr(),
                            direction,
                        )
                    };
                }
            },
        );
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

impl Readiness for DmaBufFile {
    fn poll_ready(&self, _q: &mut Query<'_>) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }
}

impl FileLike for DmaBufFile {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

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
        let request = decode_cpu_sync(flags)?;
        // PRIME importers publish fences on this same reservation object.
        // Neither the export mutex nor `cpu_access` is held across waits.
        let owner = self.backing.export_buffer()?;
        let size = self.backing.alloc.buffer.len().get();
        let range = ByteRange::new(0, size, size).map_err(map_access_error)?;
        use crate::compat::drm::buffer::dma_buf::{
            dma_buf_begin_cpu_access, dma_buf_end_cpu_access,
        };
        run_cpu_sync_session(
            &self.cpu_access,
            &request,
            || self.backing.is_quarantined(),
            || {
                self.backing
                    .alloc
                    .buffer
                    .try_cpu_access()
                    .map_err(map_access_error)
            },
            |guard, action| {
                self.backing
                    .alloc
                    .buffer
                    .sync_range_with_access(guard, action, range)
                    .map_err(map_access_error)
            },
            |direction| {
                // SAFETY: `owner` keeps the reservation object alive; neither
                // the export mutex nor the session mutex is held during wait.
                let result =
                    unsafe { dma_buf_begin_cpu_access(owner.buffer().as_ptr(), direction) };
                map_dma_buf_wait_result(result)
            },
            |direction| {
                // SAFETY: paired with a prior successful `Begin` of the exact
                // same `direction`, while `owner` remains retained.
                let result = unsafe { dma_buf_end_cpu_access(owner.buffer().as_ptr(), direction) };
                map_dma_buf_wait_result(result)
            },
        )?;
        Ok(0)
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(DMA_BUF_MAGIC))
    }

    fn seek(&self, pos: ax_io::SeekFrom) -> StarryResult<u64> {
        dma_buf_seek(self.backing.mapped_len() as u64, pos)
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat {
            size: self.backing.mapped_len() as u64,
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
        self.backing.shared_mapping()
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
        MmError::AlreadyExists => StarryError::AlreadyExists,
        MmError::TlbShootdown(error) => {
            log::warn!("dma-buf allocation blocked by TLB shootdown: {error}");
            StarryError::Io
        }
        // Allocation paths take no userspace pointer; never disguise internal
        // MM state or addressing failures as EFAULT (`Bad address`).
        MmError::BadAddress | MmError::BadState(_) => {
            log::warn!("dma-buf allocation failed: {error}");
            StarryError::Io
        }
    }
}

trait CpuAccessLock {
    fn with_state<R>(&self, f: impl FnOnce(&mut CpuAccessState) -> R) -> R;
}

impl CpuAccessLock for Mutex<CpuAccessState> {
    fn with_state<R>(&self, f: impl FnOnce(&mut CpuAccessState) -> R) -> R {
        let mut state = self.lock();
        f(&mut state)
    }
}

fn run_cpu_sync_session(
    state_lock: &impl CpuAccessLock,
    request: &CpuSyncRequest,
    is_quarantined: impl Fn() -> bool,
    acquire_guard: impl FnOnce() -> Result<DmaCpuAccess, VfsError>,
    sync_with_guard: impl FnOnce(&DmaCpuAccess, CpuSync) -> Result<(), VfsError>,
    begin_wait: impl FnOnce(core::ffi::c_int) -> StarryResult<()>,
    end_wait: impl FnOnce(core::ffi::c_int) -> StarryResult<()>,
) -> StarryResult<()> {
    match request.phase {
        CpuAccessPhase::Begin => {
            let guard = state_lock.with_state(|state| {
                if !matches!(*state, CpuAccessState::Idle) {
                    return Err(StarryError::ResourceBusy);
                }
                check_begin_sync_allowed(CpuAccessPhase::Begin, is_quarantined())
                    .map_err(map_access_error)?;
                let guard = acquire_guard()?;
                *state = CpuAccessState::Starting;
                Ok(guard)
            })?;
            // State lock is released before waiting on fences.
            if let Err(error) = begin_wait(request.fence_direction) {
                state_lock.with_state(|state| *state = CpuAccessState::Idle);
                drop(guard);
                return Err(error);
            }
            // Begin succeeded; any subsequent failure must compensate with one
            // matching End before resetting back to Idle.
            let post_begin = check_begin_sync_allowed(CpuAccessPhase::Begin, is_quarantined())
                .map_err(map_access_error)
                .and_then(|()| match request.action {
                    Some(CpuSync::AcquireDeviceWrites) => {
                        sync_with_guard(&guard, CpuSync::AcquireDeviceWrites)
                    }
                    _ => Ok(()),
                });
            if let Err(error) = post_begin {
                let _ = end_wait(request.fence_direction);
                state_lock.with_state(|state| *state = CpuAccessState::Idle);
                drop(guard);
                return Err(error.into());
            }
            state_lock.with_state(|state| {
                *state = CpuAccessState::Active {
                    direction: request.fence_direction,
                    guard,
                };
            });
            Ok(())
        }
        CpuAccessPhase::End => {
            let guard = state_lock.with_state(|state| {
                match &*state {
                    CpuAccessState::Idle => return Err(StarryError::InvalidInput),
                    CpuAccessState::Starting | CpuAccessState::Ending => {
                        return Err(StarryError::ResourceBusy);
                    }
                    CpuAccessState::Active { direction, .. }
                        if *direction != request.fence_direction =>
                    {
                        return Err(StarryError::InvalidInput);
                    }
                    CpuAccessState::Active { .. } => {}
                }
                match core::mem::replace(state, CpuAccessState::Ending) {
                    CpuAccessState::Active { guard, .. } => Ok(guard),
                    _ => unreachable!(),
                }
            })?;
            // Always pair End even when quarantined or when maintenance fails.
            let sync_result = match request.action {
                Some(CpuSync::PublishCpuWrites) => {
                    sync_with_guard(&guard, CpuSync::PublishCpuWrites)
                }
                _ => Ok(()),
            };
            let wait_result = end_wait(request.fence_direction);
            state_lock.with_state(|state| *state = CpuAccessState::Idle);
            drop(guard);
            sync_result?;
            wait_result
        }
    }
}

fn finalize_cpu_access(
    state: &mut CpuAccessState,
    is_quarantined: impl FnOnce() -> bool,
    flush_cpu_writes: impl FnOnce(&DmaCpuAccess),
    end_wait: impl FnOnce(core::ffi::c_int),
) {
    let CpuAccessState::Active { direction, guard } =
        core::mem::replace(state, CpuAccessState::Idle)
    else {
        return;
    };
    // Only the final reference to an open file description runs Drop; flush
    // dirty CPU bytes when not quarantined, then emit one paired End before
    // releasing the access-gate guard.
    if !is_quarantined() && (direction == 0 || direction == 1) {
        flush_cpu_writes(&guard);
    }
    end_wait(direction);
    drop(guard);
}

fn map_dma_buf_wait_result(result: core::ffi::c_int) -> StarryResult<()> {
    if result == -crate::compat::drm::runtime::config::ERESTARTSYS {
        return Err(StarryError::Interrupted);
    }
    if result < 0 {
        return Err(crate::Errno::new(result.saturating_neg()).into());
    }
    Ok(())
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
    map_access_error_ref(&error)
}

pub(crate) fn map_access_error_ref(error: &DmaAccessError) -> VfsError {
    match error {
        DmaAccessError::Dma(DmaError::NoMemory) => VfsError::NoMemory,
        DmaAccessError::Dma(DmaError::NoIova) | DmaAccessError::IdExhausted => {
            VfsError::StorageFull
        }
        DmaAccessError::Dma(DmaError::MappingFailed | DmaError::UnmapFailed)
        | DmaAccessError::Closed
        | DmaAccessError::Quarantined
        | DmaAccessError::RetirementFailed => VfsError::Io,
        DmaAccessError::Busy | DmaAccessError::Full => VfsError::ResourceBusy,
        DmaAccessError::Unsupported(_)
        | DmaAccessError::Dma(DmaError::Unsupported(_))
        | DmaAccessError::CpuAccessUnsupported => VfsError::OperationNotSupported,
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

    impl CpuAccessLock for std::sync::Mutex<CpuAccessState> {
        fn with_state<R>(&self, f: impl FnOnce(&mut CpuAccessState) -> R) -> R {
            let mut state = self.lock().unwrap();
            f(&mut state)
        }
    }

    #[test]
    fn cpu_sync_session_pairs_begin_end_and_releases_lock_across_waits() {
        let gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let state = std::sync::Mutex::new(CpuAccessState::Idle);
        let begin_count = core::sync::atomic::AtomicUsize::new(0);
        let end_count = core::sync::atomic::AtomicUsize::new(0);

        // Unmatched END fails with EINVAL and never calls underlying End.
        let end_write = decode_cpu_sync(6).unwrap();
        assert!(matches!(
            run_cpu_sync_session(
                &state,
                &end_write,
                || false,
                || gate.try_cpu_access().map_err(map_access_error),
                |_, _| Ok(()),
                |_| unreachable!(),
                |_| {
                    end_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            ),
            Err(StarryError::InvalidInput)
        ));
        assert_eq!(end_count.load(core::sync::atomic::Ordering::SeqCst), 0);

        // START|WRITE acquires the access gate even though cache action is None,
        // releases the state lock during fence wait, and blocks device readers.
        let start_write = decode_cpu_sync(2).unwrap();
        let locked_during_wait = core::sync::atomic::AtomicBool::new(true);
        assert!(
            run_cpu_sync_session(
                &state,
                &start_write,
                || false,
                || gate.try_cpu_access().map_err(map_access_error),
                |_, _| unreachable!("START|WRITE has no cache action"),
                |dir| {
                    assert_eq!(dir, 1);
                    locked_during_wait.store(
                        state.try_lock().is_err(),
                        core::sync::atomic::Ordering::SeqCst,
                    );
                    begin_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                |_| unreachable!(),
            )
            .is_ok()
        );
        assert!(!locked_during_wait.load(core::sync::atomic::Ordering::SeqCst));
        assert!(gate.try_cpu_access().is_err(), "active write holds gate");

        // Duplicate START returns EBUSY.
        assert!(matches!(
            run_cpu_sync_session(
                &state,
                &start_write,
                || false,
                || gate.try_cpu_access().map_err(map_access_error),
                |_, _| Ok(()),
                |_| unreachable!(),
                |_| unreachable!(),
            ),
            Err(StarryError::ResourceBusy)
        ));

        // Mismatched END direction returns EINVAL without dropping the session.
        let end_read = decode_cpu_sync(5).unwrap();
        assert!(matches!(
            run_cpu_sync_session(
                &state,
                &end_read,
                || false,
                || unreachable!(),
                |_, _| Ok(()),
                |_| unreachable!(),
                |_| unreachable!(),
            ),
            Err(StarryError::InvalidInput)
        ));
        assert!(gate.try_cpu_access().is_err(), "session stayed active");

        // Matching END works even when quarantined and does not clear quarantine.
        assert!(matches!(
            run_cpu_sync_session(
                &state,
                &end_write,
                || true,
                || unreachable!(),
                |_, _| Err(VfsError::Io),
                |_| unreachable!(),
                |dir| {
                    assert_eq!(dir, 1);
                    end_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            ),
            Err(StarryError::Vfs(VfsError::Io))
        ));
        assert_eq!(end_count.load(core::sync::atomic::Ordering::SeqCst), 1);
        assert!(gate.try_cpu_access().is_ok(), "guard released after END");

        // Begin success followed by AcquireDeviceWrites failure compensates with End.
        let start_read = decode_cpu_sync(1).unwrap();
        assert!(matches!(
            run_cpu_sync_session(
                &state,
                &start_read,
                || false,
                || gate.try_cpu_access().map_err(map_access_error),
                |_, _| Err(VfsError::Io),
                |_| {
                    begin_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                |dir| {
                    assert_eq!(dir, 2);
                    end_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            ),
            Err(StarryError::Vfs(VfsError::Io))
        ));
        assert_eq!(begin_count.load(core::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(end_count.load(core::sync::atomic::Ordering::SeqCst), 2);
        assert!(matches!(*state.lock().unwrap(), CpuAccessState::Idle));
    }

    #[test]
    fn map_alloc_error_does_not_disguise_internal_failures_as_efault() {
        assert!(matches!(
            map_alloc_error(MmError::NoMemory),
            StarryError::NoMemory
        ));
        assert!(matches!(
            map_alloc_error(MmError::Unsupported),
            StarryError::OperationNotSupported
        ));
        assert!(matches!(
            map_alloc_error(MmError::InvalidInput("size")),
            StarryError::InvalidInput
        ));
        assert!(matches!(
            map_alloc_error(MmError::BadState(
                "direct-map run is not covered by whole live leaves"
            )),
            StarryError::Io
        ));
        assert!(matches!(
            map_alloc_error(MmError::BadAddress),
            StarryError::Io
        ));
    }

    struct TestBacking {
        gate: Arc<dma_api::DmaMemoryAccess>,
        quarantined: core::sync::atomic::AtomicBool,
        flushes: core::sync::atomic::AtomicUsize,
        begins: core::sync::atomic::AtomicUsize,
        ends: core::sync::atomic::AtomicUsize,
        last_end_direction: core::sync::atomic::AtomicI32,
    }

    impl Default for TestBacking {
        fn default() -> Self {
            Self {
                gate: Arc::new(dma_api::DmaMemoryAccess::default()),
                quarantined: core::sync::atomic::AtomicBool::new(false),
                flushes: core::sync::atomic::AtomicUsize::new(0),
                begins: core::sync::atomic::AtomicUsize::new(0),
                ends: core::sync::atomic::AtomicUsize::new(0),
                last_end_direction: core::sync::atomic::AtomicI32::new(-1),
            }
        }
    }

    struct TestOpenFile {
        backing: Arc<TestBacking>,
        state: std::sync::Mutex<CpuAccessState>,
    }

    impl TestOpenFile {
        fn new(backing: Arc<TestBacking>) -> Arc<Self> {
            Arc::new(Self {
                backing,
                state: std::sync::Mutex::new(CpuAccessState::Idle),
            })
        }

        fn sync(&self, flags: u64) -> StarryResult<()> {
            use core::sync::atomic::Ordering;
            let request = decode_cpu_sync(flags)?;
            run_cpu_sync_session(
                &self.state,
                &request,
                || self.backing.quarantined.load(Ordering::SeqCst),
                || self.backing.gate.try_cpu_access().map_err(map_access_error),
                |_, action| {
                    if matches!(action, CpuSync::PublishCpuWrites) {
                        self.backing.flushes.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                },
                |_| {
                    self.backing.begins.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                |dir| {
                    self.backing.last_end_direction.store(dir, Ordering::SeqCst);
                    self.backing.ends.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
        }
    }

    impl Drop for TestOpenFile {
        fn drop(&mut self) {
            use core::sync::atomic::Ordering;
            finalize_cpu_access(
                self.state.get_mut().unwrap(),
                || self.backing.quarantined.load(Ordering::SeqCst),
                |_| {
                    self.backing.flushes.fetch_add(1, Ordering::SeqCst);
                },
                |dir| {
                    self.backing.last_end_direction.store(dir, Ordering::SeqCst);
                    self.backing.ends.fetch_add(1, Ordering::SeqCst);
                },
            );
        }
    }

    #[test]
    fn cpu_session_ends_only_on_last_open_file_ref_not_gem_backing_or_sibling_fd() {
        use core::sync::atomic::Ordering;

        let backing = Arc::new(TestBacking::default());
        let gem_backing_ref = backing.clone();

        // Simulate dup/fork sharing the same open file description.
        let fd1 = TestOpenFile::new(backing.clone());
        let fd1_dup = fd1.clone();
        fd1.sync(2).unwrap(); // START | WRITE
        assert_eq!(backing.begins.load(Ordering::SeqCst), 1);
        assert!(backing.gate.try_cpu_access().is_err());

        // Closing one dup'd fd keeps the session active.
        drop(fd1);
        assert_eq!(backing.ends.load(Ordering::SeqCst), 0);
        assert_eq!(backing.flushes.load(Ordering::SeqCst), 0);
        assert!(backing.gate.try_cpu_access().is_err());

        // A separate open file description (e.g. PRIME_HANDLE_TO_FD) sharing
        // the same backing cannot start or end the first file's session.
        let fd2 = TestOpenFile::new(gem_backing_ref.clone());
        assert!(matches!(
            fd2.sync(2),
            Err(StarryError::Vfs(VfsError::ResourceBusy))
        ));
        assert!(matches!(fd2.sync(6), Err(StarryError::InvalidInput)));
        assert_eq!(backing.ends.load(Ordering::SeqCst), 0);

        // Dropping the last reference to fd1_dup finalizes its session even
        // while the GEM backing reference and fd2 stay alive.
        drop(fd1_dup);
        assert_eq!(backing.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(backing.ends.load(Ordering::SeqCst), 1);
        assert_eq!(backing.last_end_direction.load(Ordering::SeqCst), 1);
        assert!(backing.gate.try_cpu_access().is_ok());

        // Subsequent open/use on fd2 and a newly created fd3 works cleanly.
        fd2.sync(1).unwrap(); // START | READ
        assert!(backing.gate.try_cpu_access().is_err());
        drop(fd2); // Read-only final close emits End without flush.
        assert_eq!(backing.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(backing.ends.load(Ordering::SeqCst), 2);
        assert_eq!(backing.last_end_direction.load(Ordering::SeqCst), 2);
        assert!(backing.gate.try_cpu_access().is_ok());

        let fd3 = TestOpenFile::new(gem_backing_ref);
        fd3.sync(3).unwrap(); // START | RW
        backing.quarantined.store(true, Ordering::SeqCst);
        drop(fd3); // Quarantined final close skips flush but still emits End.
        assert_eq!(backing.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(backing.ends.load(Ordering::SeqCst), 3);
        assert_eq!(backing.last_end_direction.load(Ordering::SeqCst), 0);
        assert!(backing.gate.try_cpu_access().is_ok());

        let fd4 = TestOpenFile::new(backing);
        assert!(matches!(fd4.sync(2), Err(StarryError::Vfs(VfsError::Io))));
    }

    #[test]
    fn access_error_mapping_preserves_errno_categories_by_value_and_ref() {
        let cases = [
            (DmaAccessError::Dma(DmaError::NoMemory), VfsError::NoMemory),
            (DmaAccessError::Dma(DmaError::NoIova), VfsError::StorageFull),
            (DmaAccessError::IdExhausted, VfsError::StorageFull),
            (DmaAccessError::Dma(DmaError::MappingFailed), VfsError::Io),
            (DmaAccessError::Dma(DmaError::UnmapFailed), VfsError::Io),
            (DmaAccessError::Closed, VfsError::Io),
            (DmaAccessError::Quarantined, VfsError::Io),
            (DmaAccessError::RetirementFailed, VfsError::Io),
            (DmaAccessError::Busy, VfsError::ResourceBusy),
            (DmaAccessError::Full, VfsError::ResourceBusy),
            (
                DmaAccessError::Unsupported("test"),
                VfsError::OperationNotSupported,
            ),
            (
                DmaAccessError::Dma(DmaError::Unsupported("test")),
                VfsError::OperationNotSupported,
            ),
            (
                DmaAccessError::CpuAccessUnsupported,
                VfsError::OperationNotSupported,
            ),
            (DmaAccessError::WrongOwner, VfsError::InvalidInput),
        ];
        for (error, expected) in cases {
            assert_eq!(map_access_error_ref(&error), expected);
            assert_eq!(map_access_error(error), expected);
        }
    }
}
