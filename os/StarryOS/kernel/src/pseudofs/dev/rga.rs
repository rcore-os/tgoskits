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
    mm::{UserConstPtr, UserPtr, VmMutPtr},
    sync::Mutex,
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

/// IDs are scoped to an open file description. Never recycle an ID while
/// another thread may still be copying it to user memory.
struct IdTable<T> {
    last: u32,
    entries: BTreeMap<u32, T>,
}

impl<T> IdTable<T> {
    fn new() -> Self {
        Self {
            last: 0,
            entries: BTreeMap::new(),
        }
    }

    fn insert(&mut self, entry: T) -> StarryResult<u32> {
        let id = self.last.checked_add(1).ok_or(StarryError::NoMemory)?;
        self.entries.insert(id, entry);
        self.last = id;
        Ok(id)
    }
}

/// Duplicated descriptors share these tables until the final close.
struct RgaFile {
    base: KernelFile,
    handles: Mutex<IdTable<Arc<DmaBufFile>>>,
    requests: Mutex<IdTable<Vec<librga_abi::RgaReq>>>,
}

impl RgaFile {
    fn new(base: KernelFile) -> Self {
        Self {
            base,
            handles: Mutex::new(IdTable::new()),
            requests: Mutex::new(IdTable::new()),
        }
    }

    /// Resolve a file or imported handle to owned backing for the duration
    /// of a submission. No userspace-supplied address enters a DMA command.
    fn resolve_buf(&self, raw: u64, handle_flag: bool) -> StarryResult<Arc<DmaBufFile>> {
        let file = if handle_flag {
            let handle = u32::try_from(raw).map_err(|_| StarryError::BadFileDescriptor)?;
            self.handles.lock().entries.get(&handle).cloned()
        } else {
            let fd = c_int::try_from(raw).map_err(|_| StarryError::BadFileDescriptor)?;
            resolve_contiguous_dmabuf(fd)
        };
        file.ok_or(StarryError::BadFileDescriptor)
    }

    fn handle_blit_sync(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let req = UserConstPtr::<librga_abi::RgaReq>::from(arg).read(current)?;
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

    fn read_pool(
        current: &UserTaskRef,
        arg: usize,
    ) -> StarryResult<(
        UserPtr<librga_abi::RgaExternalBuffer>,
        Vec<librga_abi::RgaExternalBuffer>,
    )> {
        let pool = UserConstPtr::<librga_abi::RgaBufferPool>::from(arg).read(current)?;
        if !(1..=RGA_BUFFER_POOL_SIZE_MAX).contains(&pool.size) || pool.buffers_ptr == 0 {
            return Err(StarryError::InvalidInput);
        }
        let addr = usize::try_from(pool.buffers_ptr).map_err(|_| StarryError::InvalidInput)?;
        let buffers = UserConstPtr::from(addr).read_slice(current, pool.size as usize)?;
        Ok((UserPtr::from(addr), buffers))
    }

    fn handle_import_buffer(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let (dst, mut buffers) = Self::read_pool(current, arg)?;
        let mut files = Vec::new();
        files
            .try_reserve_exact(buffers.len())
            .map_err(|_| StarryError::NoMemory)?;
        for entry in &buffers {
            match entry.r#type {
                librga_abi::RGA_DMA_BUFFER => files.push(self.resolve_buf(entry.memory, false)?),
                // Raw addresses carry neither an owner nor allocation bounds.
                librga_abi::RGA_PHYSICAL_ADDRESS => return Err(StarryError::OperationNotPermitted),
                _ => return Err(StarryError::Unsupported),
            }
        }

        {
            let mut table = self.handles.lock();
            table
                .last
                .checked_add(buffers.len() as u32)
                .ok_or(StarryError::NoMemory)?;
            for (entry, file) in buffers.iter_mut().zip(files) {
                entry.handle = table.insert(file)?;
            }
        }
        // No user copy or last buffer release runs under the session lock.
        if let Err(error) = dst.write_slice(current, &buffers) {
            for entry in buffers {
                let removed = self.handles.lock().entries.remove(&entry.handle);
                drop(removed);
            }
            return Err(error);
        }
        Ok(0)
    }

    fn handle_release_buffer(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let (_, buffers) = Self::read_pool(current, arg)?;
        for entry in buffers {
            let removed = self.handles.lock().entries.remove(&entry.handle);
            removed.ok_or(StarryError::NotFound)?;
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
        let id = self.requests.lock().insert(Vec::new())?;
        if let Err(error) = UserPtr::from(arg).write(current, id) {
            self.requests.lock().entries.remove(&id);
            return Err(error);
        }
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
        let addr = usize::try_from(req.task_ptr).map_err(|_| StarryError::InvalidInput)?;
        UserConstPtr::from(addr).read_slice(current, req.task_num as usize)
    }

    /// `RGA_IOC_REQUEST_CONFIG` — stage a created request's tasks without running them.
    /// The request id must already exist (Linux returns `-EINVAL` otherwise).
    fn handle_request_config(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let ureq = UserConstPtr::<librga_abi::RgaUserRequest>::from(arg).read(current)?;
        let tasks = Self::read_request_tasks(current, &ureq)?;
        let mut requests = self.requests.lock();
        // The id must have been created via REQUEST_CREATE.
        let slot = requests
            .entries
            .get_mut(&ureq.id)
            .ok_or(StarryError::InvalidInput)?;
        *slot = tasks;
        Ok(0)
    }

    /// `RGA_IOC_REQUEST_SUBMIT` — run a created request's tasks (carried inline, or previously
    /// staged via CONFIG) and block until each completes. We are always synchronous; async and
    /// fence modes are not implemented and are rejected explicitly.
    fn handle_request_submit(&self, current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
        let ureq = UserConstPtr::<librga_abi::RgaUserRequest>::from(arg).read(current)?;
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
            .entries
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
        let id = UserConstPtr::<u32>::from(arg).read(current)?;
        if self.requests.lock().entries.remove(&id).is_none() {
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

    fn validate_read_access(&self) -> StarryResult {
        self.base.validate_read_access()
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
