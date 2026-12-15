//! `/dev/rga` character device. Routes `RGA_BLIT_SYNC` (0x5017) and the MultiRGA v1.3.1
//! handle-import API to the device-owned blit queue. Real RGA2 hardware execution is board-gated;
//! on QEMU `get_list` returns empty and the ioctl returns `ENODEV`.
//!
//! Lifetime model (mirrors the Linux RGA driver's `file->private_data`): the node object
//! [`RgaDevice`] holds no per-open state; each `open("/dev/rga")` gets its own [`RgaFile`]
//! holding that open's handle/request tables. `dup`/`fork`/`SCM_RIGHTS` share the same
//! `Arc<RgaFile>`, so siblings share the session and it is freed exactly once, when the last
//! reference is dropped (the `release()` analogue) — no pid/tgid keying, no open-count
//! bookkeeping.

use alloc::{borrow::Cow, collections::btree_map::BTreeMap, sync::Arc, vec::Vec};
use core::ffi::c_int;

use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};
use rdif_blit::{BlitDevice, BlitError, ImageMapping, Submission, SubmitError};
use rdif_image::RowPadding;
use rockchip_rga::RockchipRga;

use crate::{
    StarryError, StarryResult,
    compat::rga as librga_abi,
    device::DeviceDriver,
    file::{
        File as KernelFile, FileLike, IoDst, IoSrc, Kstat, StatfsIdentity,
        dmabuf::{DmaBufFile, resolve_contiguous_dmabuf},
    },
    mm::{VmMutPtr, VmPtr},
    sync::RawSpinLock,
    task::UserTaskRef,
};

/// Per-ioctl cap on buffers imported by `RGA_IOC_IMPORT_BUFFER`
/// (`RGA_BUFFER_POOL_SIZE_MAX` in the RGA3 UAPI).
const RGA_BUFFER_POOL_SIZE_MAX: u32 = 40;
/// Cap on tasks in one request for `RGA_IOC_REQUEST_CONFIG`/`SUBMIT`
/// (`RGA_TASK_NUM_MAX` in the RGA3 UAPI).
const RGA_TASK_NUM_MAX: u32 = 256;

/// `/dev/rga` device node. Shared across every open, so it holds **no** per-open state:
/// each open is served by its own [`RgaFile`]. The node only exists so the VFS has a
/// `Device` to route opens through (see [`open_rga_file`]) and so hardware/global state can
/// hang off it in future; today the hardware is reached through the global `rdrive` list.
pub(crate) struct RgaDevice;

impl RgaDevice {
    pub fn new() -> Self {
        Self
    }
}

impl Default for RgaDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceDriver for RgaDevice {
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<crate::device::DeviceOpenAction> {
        open_rga_file(file, flags).map(crate::device::DeviceOpenAction::Session)
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    /// Handle requests require the per-open RGA session.
    fn ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        Err(VfsError::NotATty)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
}

fn blit_error(error: BlitError) -> StarryError {
    match error {
        BlitError::NoMemory => StarryError::NoMemory,
        BlitError::Offline | BlitError::Hardware(_) => StarryError::Io,
        BlitError::Timeout => StarryError::TimedOut,
        _ => StarryError::InvalidInput,
    }
}

fn open_rga_file(file: ax_fs_ng::File, open_flags: u32) -> StarryResult<Arc<dyn FileLike>> {
    Ok(Arc::new(RgaFile::new(KernelFile::open_device(
        file, open_flags,
    )?)))
}

/// One open file description of `/dev/rga`. Owns this open's handle and request tables;
/// shared by `dup`/`fork` via its `Arc` and dropped exactly once at last close, which frees
/// the tables (and the dma-buf `Arc`s they hold) — the `release()` analogue. No pid/tgid.
/// Only ever surfaced as `Arc<dyn FileLike>` (see [`open_rga_file`]).
struct RgaFile {
    /// Backing file: keeps the node alive and serves the trivial `FileLike` methods.
    base: KernelFile,
    /// Handles assigned by `RGA_IOC_IMPORT_BUFFER`, keyed by handle id (this open's namespace).
    handle_table: RawSpinLock<BTreeMap<u32, Arc<DmaBufFile>>>,
    next_handle: RawSpinLock<u32>,
    /// Requests created by `RGA_IOC_REQUEST_CREATE`, keyed by request id. An entry's presence
    /// marks the id as live; the `Vec` holds tasks staged via `RGA_IOC_REQUEST_CONFIG`.
    requests: RawSpinLock<BTreeMap<u32, Vec<librga_abi::RgaReq>>>,
    next_request_id: RawSpinLock<u32>,
}

impl RgaFile {
    fn new(base: KernelFile) -> Self {
        Self {
            base,
            handle_table: RawSpinLock::new(BTreeMap::new()),
            next_handle: RawSpinLock::new(1),
            requests: RawSpinLock::new(BTreeMap::new()),
            next_request_id: RawSpinLock::new(1),
        }
    }

    /// Allocate a unique non-zero handle for this open and insert the entry in one critical
    /// section.
    fn alloc_handle(&self, entry: Arc<DmaBufFile>) -> StarryResult<u32> {
        let mut table = self.handle_table.lock();
        let mut next = self.next_handle.lock();
        for _ in 0..=u32::MAX {
            let h = *next;
            *next = h.wrapping_add(1);
            if h == 0 || table.contains_key(&h) {
                continue;
            }
            table.insert(h, entry);
            return Ok(h);
        }
        Err(StarryError::NoMemory)
    }

    /// Resolve a file or imported handle to owned backing for the duration
    /// of a submission. No userspace-supplied address enters a DMA command.
    fn resolve_buf(&self, raw: u64, handle_flag: bool) -> StarryResult<Arc<DmaBufFile>> {
        let file = if handle_flag {
            let handle = u32::try_from(raw).map_err(|_| StarryError::BadFileDescriptor)?;
            self.handle_table.lock().get(&handle).cloned()
        } else {
            let fd = c_int::try_from(raw).map_err(|_| StarryError::BadFileDescriptor)?;
            resolve_contiguous_dmabuf(fd)
        };
        file.ok_or(StarryError::BadFileDescriptor)
    }

    fn handle_blit_sync(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        // SAFETY: `arg` is a userspace pointer to a `RgaReq` (#[repr(C)]);
        // `vm_read_uninit` faults safely on a bad address.
        let req: librga_abi::RgaReq = unsafe {
            (arg as *const librga_abi::RgaReq)
                .vm_read_uninit(current)?
                .assume_init()
        };
        self.execute_blit(&req)
    }

    /// Submit one already-read `RgaReq` to the engine and block until completion.
    /// Shared by the legacy `RGA_BLIT_SYNC` path and the `RGA_IOC_REQUEST_SUBMIT` task path.
    fn execute_blit(&self, req: &librga_abi::RgaReq) -> StarryResult<usize> {
        let parsed = librga_abi::parse(req).map_err(|_| StarryError::InvalidInput)?;
        let resolve = |id| self.resolve_buf(id, req.handle_flag != 0);
        // Resolve every file and validate lengths before taking the hardware
        // lock. No file table lookup or user copy can block a running blit.
        let images = parsed.resolve_images(|image, direction| {
            let layout = image.layout();
            let first = resolve(image.addr)?;
            let second = (layout.planes.get(1).is_some_and(|p| p.memory_index == 1))
                .then(|| resolve(image.uv_addr))
                .transpose()?;
            let lengths = [
                first.size() as u64,
                second.as_ref().map_or(0, |file| file.size() as u64),
            ];
            layout
                .validate_linear(&lengths, RowPadding::FullStride)
                .map_err(|_| StarryError::InvalidInput)?;
            Ok::<_, StarryError>((layout, first, second, direction))
        })?;

        let devices = rdrive::get_list::<RockchipRga>();
        let mut device = devices
            .iter()
            .filter_map(|d| d.lock().ok())
            .find(|rga| rga.capabilities().copy)
            .ok_or(StarryError::NoSuchDevice)?;
        let op = images.try_map_images(|(layout, first, second, direction)| {
            let mut memories = alloc::vec![first.map_for_blit(&mut device, direction)?];
            if let Some(file) = second {
                memories.push(file.map_for_blit(&mut device, direction)?);
            }
            Arc::try_new(ImageMapping { layout, memories }).map_err(|_| StarryError::NoMemory)
        })?;
        let id = match device.submit(op) {
            Ok(Submission::Complete(())) => return Ok(0),
            Ok(Submission::Pending(id)) => id,
            Err(SubmitError::Busy(_)) => return Err(StarryError::ResourceBusy),
            Err(SubmitError::Rejected { error, .. }) => return Err(blit_error(error)),
        };
        // The device guard serializes this single-command engine. A timeout
        // ends the ioctl, while the device retains any unconfirmed DMA.
        for _ in 0..500 {
            let mut result = None;
            device.service(&mut |completion| {
                if completion.operation == id {
                    result = Some(completion.result);
                }
            });
            if let Some(result) = result {
                return result.map(|()| 0).map_err(blit_error);
            }
            ax_runtime::hal::time::busy_wait(core::time::Duration::from_micros(100));
        }
        device
            .timeout_blit(id)
            .ok_or(StarryError::Io)?
            .result
            .map(|()| 0)
            .map_err(blit_error)
    }

    /// Retain imported dma-buf files in this open session's handle table.
    fn handle_import_buffer(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let pool: librga_abi::RgaBufferPool = unsafe {
            (arg as *const librga_abi::RgaBufferPool)
                .vm_read_uninit(current)?
                .assume_init()
        };

        if pool.size == 0 || pool.size > RGA_BUFFER_POOL_SIZE_MAX || pool.buffers_ptr == 0 {
            return Err(StarryError::InvalidInput);
        }

        let elem_size = core::mem::size_of::<librga_abi::RgaExternalBuffer>(); // 288
        let base = pool.buffers_ptr as usize;

        // For each element: insert the handle, then write it back to userspace and roll the
        // insertion back if that write faults, so a bad user pointer can't strand an unreachable
        // handle in the table for the fd's lifetime.
        for i in 0..pool.size as usize {
            let ptr = base + i * elem_size;
            let mut ext: librga_abi::RgaExternalBuffer = unsafe {
                (ptr as *const librga_abi::RgaExternalBuffer)
                    .vm_read_uninit(current)?
                    .assume_init()
            };

            let entry = match ext.r#type {
                librga_abi::RGA_DMA_BUFFER => {
                    let fd =
                        c_int::try_from(ext.memory).map_err(|_| StarryError::BadFileDescriptor)?;
                    resolve_contiguous_dmabuf(fd).ok_or(StarryError::BadFileDescriptor)?
                }
                // CAP_SYS_RAWIO does not establish an allocation owner,
                // bounds, or a lifetime for a raw address.
                librga_abi::RGA_PHYSICAL_ADDRESS => {
                    return Err(StarryError::OperationNotPermitted);
                }
                _ => return Err(StarryError::Unsupported),
            };

            let handle = self.alloc_handle(entry)?;
            ext.handle = handle;

            // Write-back must succeed for userspace to learn (and later release) the handle. A
            // fault here returns EFAULT and the process keeps running, so a stranded entry would
            // leak for the fd's lifetime — roll the just-inserted handle back before propagating.
            let res = (ptr as *mut librga_abi::RgaExternalBuffer).vm_write(current, ext);
            if res.is_err() {
                self.handle_table.lock().remove(&handle);
            }
            res?;
        }
        Ok(0)
    }

    /// Handle `RGA_IOC_RELEASE_BUFFER`: remove handles from the table, freeing the backing
    /// dma-buf references. An unknown handle fails with `ENOENT` (matching the Linux driver's
    /// `rga_mm_release_buffer`).
    fn handle_release_buffer(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let pool: librga_abi::RgaBufferPool = unsafe {
            (arg as *const librga_abi::RgaBufferPool)
                .vm_read_uninit(current)?
                .assume_init()
        };

        if pool.size == 0 || pool.size > RGA_BUFFER_POOL_SIZE_MAX || pool.buffers_ptr == 0 {
            return Err(StarryError::InvalidInput);
        }

        let elem_size = core::mem::size_of::<librga_abi::RgaExternalBuffer>();
        let base = pool.buffers_ptr as usize;
        let mut handles = Vec::new();
        handles
            .try_reserve(pool.size as usize)
            .map_err(|_| StarryError::NoMemory)?;
        for i in 0..pool.size as usize {
            let ptr = base + i * elem_size;
            let ext: librga_abi::RgaExternalBuffer = unsafe {
                (ptr as *const librga_abi::RgaExternalBuffer)
                    .vm_read_uninit(current)?
                    .assume_init()
            };
            handles.push(ext.handle);
        }

        let mut table = self.handle_table.lock();
        for handle in handles {
            if table.remove(&handle).is_none() {
                return Err(StarryError::NotFound);
            }
        }
        Ok(0)
    }

    /// `RGA_IOC_GET_DRVIER_VERSION` — librga reads this at init to pick the ABI. Report the
    /// MultiRGA v1.3.1 driver version we mirror, so librga uses the matching `rga_req` layout.
    fn handle_get_driver_version(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let mut v = librga_abi::RgaVersionT {
            major: 1,
            minor: 3,
            revision: 1,
            string: [0; 16],
        };
        v.string[..5].copy_from_slice(b"1.3.1");
        (arg as *mut librga_abi::RgaVersionT).vm_write(current, v)?;
        Ok(0)
    }

    /// `RGA_IOC_GET_HW_VERSION` — librga enumerates scheduler cores and classifies each by
    /// (major, minor, revision). The RK3588 RGA2 core's key is (3, 2, 0x63318) — librga's
    /// `rga_get_info()` maps exactly this to `RGA_2_ENHANCE` and grants YUYV_422 input + the
    /// CSC features (`im2d_impl.cpp`). Reporting revision 0 hit librga's `default:` branch
    /// (TRY_TO_COMPATIBLE) and aborted with "rga2 get info failed", rejecting every op.
    fn handle_get_hw_version(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let mut v0 = librga_abi::RgaVersionT {
            major: 3,
            minor: 2,
            revision: 0x63318,
            string: [0; 16],
        };
        v0.string[..8].copy_from_slice(b"3.2.0e63");
        let mut hw = librga_abi::RgaHwVersions {
            size: 1,
            ..Default::default()
        };
        hw.version[0] = v0;
        (arg as *mut librga_abi::RgaHwVersions).vm_write(current, hw)?;
        Ok(0)
    }

    /// `RGA_IOC_REQUEST_CREATE` — allocate a request id (written back to userspace). The
    /// created id must exist for CONFIG/SUBMIT/CANCEL to accept it.
    fn handle_request_create(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let mut next = self.next_request_id.lock();
        let mut requests = self.requests.lock();
        // Pick a non-zero id not already live for this open.
        let id = loop {
            let id = *next;
            *next = id.wrapping_add(1);
            if id != 0 && !requests.contains_key(&id) {
                break id;
            }
        };
        requests.insert(id, Vec::new());
        drop(requests);
        drop(next);
        // Roll the inserted id back if the write-back faults: a bad user pointer returns EFAULT
        // (the process keeps running) and must not strand a request the user never learns the id of.
        let res = (arg as *mut u32).vm_write(current, id);
        if res.is_err() {
            self.requests.lock().remove(&id);
        }
        res?;
        Ok(0)
    }

    /// Read the `task_num` `RgaReq` array a request points at (bounded by `RGA_TASK_NUM_MAX`).
    fn read_request_tasks(
        current: &UserTaskRef,
        req: &librga_abi::RgaUserRequest,
    ) -> StarryResult<Vec<librga_abi::RgaReq>> {
        if req.task_num == 0 || req.task_num > RGA_TASK_NUM_MAX || req.task_ptr == 0 {
            return Err(StarryError::InvalidInput);
        }
        let elem = core::mem::size_of::<librga_abi::RgaReq>();
        let base = req.task_ptr as usize;
        let mut tasks = Vec::with_capacity(req.task_num as usize);
        for i in 0..req.task_num as usize {
            let p = base + i * elem;
            let t: librga_abi::RgaReq = unsafe {
                (p as *const librga_abi::RgaReq)
                    .vm_read_uninit(current)?
                    .assume_init()
            };
            tasks.push(t);
        }
        Ok(tasks)
    }

    /// `RGA_IOC_REQUEST_CONFIG` — stage a created request's tasks without running them.
    /// The request id must already exist (Linux returns `-EINVAL` otherwise).
    fn handle_request_config(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let ureq: librga_abi::RgaUserRequest = unsafe {
            (arg as *const librga_abi::RgaUserRequest)
                .vm_read_uninit(current)?
                .assume_init()
        };
        let tasks = Self::read_request_tasks(current, &ureq)?;
        let mut requests = self.requests.lock();
        // The id must have been created via REQUEST_CREATE.
        let slot = requests
            .get_mut(&ureq.id)
            .ok_or(StarryError::InvalidInput)?;
        *slot = tasks;
        Ok(0)
    }

    /// `RGA_IOC_REQUEST_SUBMIT` — run a created request's tasks (carried inline, or previously
    /// staged via CONFIG) and block until each completes. We are always synchronous; async and
    /// fence modes are not implemented and are rejected explicitly.
    fn handle_request_submit(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let ureq: librga_abi::RgaUserRequest = unsafe {
            (arg as *const librga_abi::RgaUserRequest)
                .vm_read_uninit(current)?
                .assume_init()
        };
        // Only synchronous submission is implemented. `sync_mode == RGA_BLIT_ASYNC` is the
        // unambiguous async request (it is what carries the acquire/release fences); reject it
        // explicitly rather than silently running it synchronously. The fence fd fields are not
        // inspected directly: librga leaves them at 0 or -1 ("none") on a sync request, so
        // gating on them would wrongly reject valid sync blits.
        if ureq.sync_mode == librga_abi::RGA_BLIT_ASYNC {
            return Err(StarryError::Unsupported);
        }
        // Read inline tasks (if any) before claiming the request, so a faulting `task_ptr`
        // returns EFAULT without consuming the request id.
        let inline = if ureq.task_num > 0 {
            Some(Self::read_request_tasks(current, &ureq)?)
        } else {
            None
        };
        // Claim the request in one critical section: it must have been created, and a request
        // runs once. Removing under the lock serialises concurrent submits of the same id — a
        // losing racer sees `None` and gets EINVAL instead of running the tasks a second time.
        let staged = self
            .requests
            .lock()
            .remove(&ureq.id)
            .ok_or(StarryError::InvalidInput)?;
        // Inline tasks (common im2d single-blit) take precedence over a prior CONFIG's tasks.
        let tasks = inline.unwrap_or(staged);
        for task in &tasks {
            self.execute_blit(task)?;
        }
        Ok(0)
    }

    /// `RGA_IOC_REQUEST_CANCEL` — drop a created request. Cancelling an id that does not exist
    /// fails with `-EINVAL` (matching Linux), rather than silently succeeding.
    fn handle_request_cancel(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let id: u32 = unsafe { (arg as *const u32).vm_read_uninit(current)?.assume_init() };
        if self.requests.lock().remove(&id).is_none() {
            return Err(StarryError::InvalidInput);
        }
        Ok(0)
    }
}

impl FileLike for RgaFile {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        self.base.statfs_identity()
    }

    fn validate_write_access(&self) -> StarryResult {
        self.base.validate_write_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.base.read(dst)
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.base.write(src)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.base.stat()
    }

    fn path(&self) -> Cow<'_, str> {
        self.base.path()
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        if arg == 0 {
            return Err(StarryError::InvalidInput);
        }
        match cmd {
            librga_abi::RGA_BLIT_SYNC => self.handle_blit_sync(current, arg),
            librga_abi::RGA_BLIT_ASYNC => Err(StarryError::Unsupported),
            librga_abi::RGA_GET_VERSION => {
                // librga passes a 16-byte buffer (Linux writes back a char[16]).
                let mut version = [0u8; 16];
                version[..4].copy_from_slice(b"3.02");
                (arg as *mut [u8; 16]).vm_write(current, version)?;
                Ok(0)
            }
            librga_abi::RGA_IOC_GET_DRVIER_VERSION => self.handle_get_driver_version(current, arg),
            librga_abi::RGA_IOC_GET_HW_VERSION => self.handle_get_hw_version(current, arg),
            librga_abi::RGA_IOC_IMPORT_BUFFER => self.handle_import_buffer(current, arg),
            librga_abi::RGA_IOC_RELEASE_BUFFER => self.handle_release_buffer(current, arg),
            librga_abi::RGA_IOC_REQUEST_CREATE => self.handle_request_create(current, arg),
            librga_abi::RGA_IOC_REQUEST_CONFIG => self.handle_request_config(current, arg),
            librga_abi::RGA_IOC_REQUEST_SUBMIT => self.handle_request_submit(current, arg),
            librga_abi::RGA_IOC_REQUEST_CANCEL => self.handle_request_cancel(current, arg),
            _ => Err(StarryError::NotATty),
        }
    }

    fn open_flags(&self) -> u32 {
        self.base.open_flags()
    }

    fn nonblocking(&self) -> bool {
        self.base.nonblocking()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        self.base.set_nonblocking(nonblocking)
    }
}

impl Pollable for RgaFile {
    /// The engine is driven synchronously inside `ioctl`, so the fd is always ready and never
    /// blocks.
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }
}
