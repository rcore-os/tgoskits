//! Contiguous dma-buf storage shared by heap fds, VMA anchors and importers.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
#[cfg(any(feature = "jpeg", feature = "rknpu", feature = "rga"))]
use core::ffi::c_int;
use core::{
    borrow::Borrow,
    ffi::c_void,
    mem::{ManuallyDrop, size_of},
    num::NonZeroUsize,
    ptr,
};

use ax_alloc::{PageRequest, PageSegment, Placement, UsageKind};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_mm::{MmError, SharedBuffer};
use axpoll::{IoEvents, Pollable};
use dma_api::CpuMemoryType;
use drm_kapi::{
    anon_file::{self, File as LinuxKpiFile},
    config::{GFP_KERNEL, err_ptr, is_err},
    memory::{kfree, kmalloc},
    types::{Scatterlist, SgTable},
};
use kdrm_core::{
    drm_dma_buf_upstream::dma_buf_export,
    drm_prime_upstream::{DmaBuf, DmaBufAttachment, DmaBufExportInfo, DmaBufOps},
};
use linux_raw_sys::general::DMA_BUF_MAGIC;

use super::{FileLike, Kstat, StatfsIdentity, dma_buf_seek};
use crate::{StarryError, StarryResult, mm::SharedMapping, sync::Mutex};

struct DmaBufAlloc {
    buffer: ManuallyDrop<Arc<SharedBuffer>>,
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
    /// Root LinuxKPI file reference for the common DRM DMA-BUF identity.
    /// The exported private owner retains the allocation, never this wrapper,
    /// so the VFS fd and the DMA-BUF file do not form an ownership cycle.
    drm_file: Mutex<usize>,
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
        let alloc = Arc::try_new(DmaBufAlloc {
            buffer: ManuallyDrop::new(Arc::new(buffer)),
            segment,
            #[cfg(feature = "rknpu")]
            _quota: None,
        })
        .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            alloc,
            access,
            drm_file: Mutex::new(0),
        })
    }

    #[cfg(feature = "rknpu")]
    pub(crate) fn for_npu(
        quota: ax_driver::rknpu::GemReservation,
        memory_type: CpuMemoryType,
    ) -> StarryResult<Self> {
        use ax_memory_addr::{PhysAddr, PhysAddrRange};
        let placement = Placement::Within(PhysAddrRange::new(
            PhysAddr::from_usize(0),
            PhysAddr::from_usize(1usize << 32),
        ));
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

    /// Returns a new reference to the shared LinuxKPI DMA-BUF file.
    ///
    /// The cached reference is one per Starry DmaBufFile object, so repeated
    /// PRIME imports of the same heap fd see the same dma_buf identity.
    pub(crate) fn get_drm_file(&self) -> *mut LinuxKpiFile {
        let mut cached = self.drm_file.lock();
        if *cached == 0 {
            let Ok(owner) = Box::try_new(StarryDmaBufExport {
                alloc: self.alloc.clone(),
            }) else {
                return ptr::null_mut();
            };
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
            // SAFETY: `info` points to a stack-allocated `DmaBufExportInfo` whose fields and ops are initialized and live.
            let dma_buf = unsafe { dma_buf_export(&info) };
            if dma_buf.is_null() || is_err(dma_buf) {
                // Export did not take ownership unless it returned a live
                // dma_buf; its release callback therefore has not run.
                // SAFETY: `dma_buf_export` failed and did not take ownership; restoring `Box` frees the allocated owner.
                unsafe { drop(Box::from_raw(owner)) };
                return ptr::null_mut();
            }
            // SAFETY: `dma_buf` is a valid, live `DmaBuf` pointer returned by `dma_buf_export`.
            let file = unsafe { (*dma_buf).file.cast::<LinuxKpiFile>() };
            if file.is_null() || is_err(file) {
                // SAFETY: `dma_buf` is valid; drops our reference since `file` extraction failed.
                unsafe { kdrm_core::drm_dma_buf_upstream::dma_buf_put(dma_buf) };
                return ptr::null_mut();
            }
            *cached = file as usize;
        }
        // SAFETY: `cached` stores a valid, non-null pointer to a live `LinuxKpiFile`; increments file reference count.
        unsafe { anon_file::get_file_file(*cached as *mut LinuxKpiFile) }
    }

    /// Import into the same device pool that will validate and execute the blit.
    #[cfg(feature = "rga")]
    pub(crate) fn map_for_blit(
        &self,
        device: &mut rockchip_rga::RockchipRga,
        direction: dma_api::DmaDirection,
    ) -> StarryResult<dma_api::DmaMapping> {
        let backing = self
            .alloc
            .buffer
            .direct_attachment_with_owner(device.dma(), direction, self.alloc.clone())
            .map_err(|_| StarryError::InvalidInput)?;
        // SAFETY: ax-mm derived the segments and cache policy for this exact
        // device. All attachments use the same buffer's access gate and
        // the exporter is retained even if the job is quarantined.
        unsafe { device.import_shared_blit_mapping(backing) }.map_err(|err| match err {
            rdif_blit::BlitError::NoMemory => StarryError::NoMemory,
            rdif_blit::BlitError::Offline => StarryError::Io,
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

#[cfg(any(feature = "jpeg", feature = "rknpu"))]
pub(crate) use access::DmaBufAccess;

#[cfg(any(feature = "jpeg", feature = "rknpu"))]
mod access {
    use alloc::vec::Vec;

    use dma_api::{DeviceDma, DmaAccessError, DmaAccessId, DmaAccessPool, DmaDirection};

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
                let backing = file
                    .alloc
                    .buffer
                    .direct_attachment(&self.dma, direction)
                    .map_err(access_error)?;
                // SAFETY: ax-mm translated the real owner for this device.
                // The same gate covers every import. Nothing has started yet.
                let mapping =
                    unsafe { self.pool.import_shared_mapping(backing) }.map_err(access_error)?;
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
    unmap_dma_buf: Some(starry_dmabuf_unmap),
    release: Some(starry_dmabuf_release),
    begin_cpu_access: None,
    end_cpu_access: None,
    mmap: None,
    vmap: None,
    vunmap: None,
};

/// # Safety
/// If non-null, `attachment` must point to a live `DmaBufAttachment` initialized by the DMA-BUF subsystem.
unsafe extern "C" fn starry_dmabuf_map(
    attachment: *mut DmaBufAttachment,
    _direction: i32,
) -> *mut SgTable {
    if attachment.is_null() {
        return err_ptr(-drm_kapi::config::EINVAL);
    }
    // SAFETY: dma_buf_map_attachment invokes this callback with a live
    // DmaBufAttachment owned by the DMA-BUF core.
    let dma_buf = unsafe { (*attachment).dmabuf };
    // SAFETY: `dma_buf` is non-null and valid, accessing `r#priv` field.
    if dma_buf.is_null() || unsafe { (*dma_buf).r#priv.is_null() } {
        return err_ptr(-drm_kapi::config::EINVAL);
    }
    // SAFETY: `r#priv` was verified non-null and points to the live `StarryDmaBufExport` installed during export.
    let owner = unsafe { &*(*dma_buf).r#priv.cast::<StarryDmaBufExport>() };
    let Ok(length) = u32::try_from(owner.alloc.buffer.mapped_len()) else {
        return err_ptr(-drm_kapi::config::EOPNOTSUPP);
    };
    // SAFETY: The attachment remains live throughout the map callback.
    let device = unsafe { (*attachment).dev };
    let physical = owner.alloc.segment.physical_start.as_usize() as u64;
    let dma_address = match crate::compat::drm::prime_dma_address(device, physical, length as usize)
    {
        Ok(address) => address,
        Err(error) => return err_ptr(error),
    };
    let Some(total) = size_of::<SgTable>().checked_add(size_of::<Scatterlist>()) else {
        return err_ptr(-drm_kapi::config::ENOMEM);
    };
    let allocation = kmalloc(total, GFP_KERNEL);
    if allocation.is_null() {
        return err_ptr(-drm_kapi::config::ENOMEM);
    }
    let table = allocation.cast::<SgTable>();
    // SAFETY: `allocation` was checked non-null with size >= size_of::<SgTable>() + size_of::<Scatterlist>();
    // pointer arithmetic stays strictly within the allocated bounds.
    let scatterlist = unsafe {
        allocation
            .cast::<u8>()
            .add(size_of::<SgTable>())
            .cast::<Scatterlist>()
    };
    // SAFETY: `table` and `scatterlist` point to properly aligned, non-overlapping allocated memory within `allocation`.
    unsafe {
        table.write(SgTable {
            sgl: scatterlist,
            nents: 1,
            orig_nents: 1,
        });
        scatterlist.write(Scatterlist {
            // This exporter is one physically-contiguous DMA segment.
            // Importers must consume DMA-address semantics, not page_link.
            page_link: 0,
            offset: 0,
            length,
            dma_address,
            dma_length: length,
            _dma_flags_or_padding: 0,
        });
    }
    table
}

/// # Safety
/// If non-null, `table` must point to an `SgTable` previously returned by `starry_dmabuf_map`.
unsafe extern "C" fn starry_dmabuf_unmap(
    _attachment: *mut kdrm_core::drm_prime_upstream::DmaBufAttachment,
    table: *mut SgTable,
    _direction: i32,
) {
    if !table.is_null() && !is_err(table) {
        // SAFETY: `table` was allocated via `kmalloc` in `starry_dmabuf_map` and has not been freed.
        unsafe { kfree(table.cast::<c_void>()) };
    }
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

impl Drop for DmaBufFile {
    fn drop(&mut self) {
        // Drop already has exclusive access, so do not acquire the sleepable
        // mutex here. A buffer that was never PRIME-exported may be destroyed
        // before the task runtime (and its mutex provider) is initialized.
        let raw = core::mem::replace(self.drm_file.get_mut(), 0);
        if raw != 0 {
            // SAFETY: `raw` was stored from a valid `LinuxKpiFile` reference and is dropped here.
            unsafe { anon_file::fput_file(raw as *mut LinuxKpiFile) };
        }
    }
}

#[cfg(feature = "rknpu")]
// SAFETY: both addresses and the mapping policy come from the retained
// shared owner. Access revalidates the actual NPU scope and bypass address.
unsafe impl ax_driver::rknpu::GemImport for DmaBufFile {
    fn info(&self) -> ax_driver::rknpu::GemBufferInfo {
        ax_driver::rknpu::GemBufferInfo {
            obj_addr: self.alloc.segment.virtual_start.as_usize(),
            dma_addr: self.phys_base() as u64,
            size: self.size(),
        }
    }

    fn begin_access(
        &self,
        dma: &dma_api::DeviceDma,
    ) -> Result<Box<dyn Send + Sync>, ax_driver::rknpu::RknpuError> {
        use ax_driver::rknpu::RknpuError;
        let mut access = DmaBufAccess::new(dma, 1).map_err(|_| RknpuError::OutOfMemory)?;
        let address = access.attach(self).map_err(|error| match error {
            StarryError::ResourceBusy => RknpuError::DeviceBusy,
            _ => RknpuError::DmaError,
        })?;
        if address != self.phys_base() as u64 {
            return Err(RknpuError::IommuError);
        }
        Ok(Box::try_new(access).map_err(|_| RknpuError::OutOfMemory)?)
    }

    fn sync_cpu(&self, end: bool) {
        self.alloc.buffer.sync_cpu_mapping(end);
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
        let direction = match flags & RW {
            READ => 2,  // DMA_FROM_DEVICE
            WRITE => 1, // DMA_TO_DEVICE
            RW => 0,    // DMA_BIDIRECTIONAL
            _ => return Err(StarryError::InvalidInput),
        };
        let end = flags & END != 0;
        // PRIME importers publish fences on this same reservation object.
        // No file or allocator lock is held across an interruptible wait.
        let file = self.get_drm_file();
        if file.is_null() {
            return Err(StarryError::NoMemory);
        }
        use kdrm_core::drm_dma_buf_upstream::{
            dma_buf_begin_cpu_access, dma_buf_end_cpu_access, drm_dma_buf_from_file,
        };
        // SAFETY: get_drm_file acquired a live file reference. The checked
        // dma-buf remains pinned until we release that reference below.
        let result = unsafe {
            let result = drm_dma_buf_from_file(file).map(|buffer| {
                if end {
                    self.alloc.buffer.sync_cpu_mapping(true);
                    dma_buf_end_cpu_access(buffer, direction)
                } else {
                    dma_buf_begin_cpu_access(buffer, direction)
                }
            });
            anon_file::fput_file(file);
            result
        }
        .ok_or(StarryError::BadState)?;
        if result == -drm_kapi::config::ERESTARTSYS {
            return Err(StarryError::Interrupted);
        }
        if result < 0 {
            return Err(crate::Errno::new(result.saturating_neg()).into());
        }
        if !end {
            self.alloc.buffer.sync_cpu_mapping(false);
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
