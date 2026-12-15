//! StarryOS VFS adapter for the shared LinuxKPI DRM core.
//!
//! The DRM minor, per-open `drm_file`, ioctl dispatch, event queue and driver
//! callbacks are owned by `kdrm-core` and Starry's DRM compatibility layer. This module only binds that
//! lifecycle to Starry's device nodes, file descriptions, waiters and VMAs.

use alloc::{borrow::Cow, sync::Arc};
use core::{
    cell::UnsafeCell,
    ffi::{c_int, c_void},
    mem, ptr,
    sync::atomic::{AtomicU32, Ordering},
};

use ax_fs_ng::vfs::{OpenOptions, OpenResult};
use axfs_ng_vfs::{DeviceId, NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use drm_kapi::{
    config::EFAULT,
    list::init_list_head,
    types::{WaitQueueEntry, WaitQueueHead},
    wait::{add_wait_queue, remove_wait_queue},
};
use kdrm_core::{
    drm_file_upstream::{OpenFile, drm_poll, drm_read_kernel_to},
    drm_lease_upstream::{LeaseFileOps, LesseeFileSetup, install_lease_file_ops},
};
use linux_raw_sys::general::{O_ACCMODE, O_CLOEXEC, O_NONBLOCK, O_RDONLY, O_WRONLY};

use crate::{
    StarryError, StarryResult,
    compat::drm::{self, errno_from_linux},
    device::DeviceDriver,
    file::{
        File as KernelFile, FileDescriptor, FileDescriptorReservation, FileLike, IoDst, IoSrc,
        Kstat, StatfsIdentity,
    },
    mm::SharedMapping,
    sync::Mutex,
    task::{
        UserTaskRef, current_user_task,
        future::{block_on_user, poll_io},
    },
};

const DRM_MAJOR: u32 = 226;
const DRM_EPOLLIN: u32 = 0x0001;
const DRM_EPOLLOUT: u32 = 0x0004;
const DRM_EPOLLERR: u32 = 0x0008;
const DRM_EPOLLHUP: u32 = 0x0010;
const DRM_EPOLLRDNORM: u32 = 0x0040;
const DRM_EPOLLWRNORM: u32 = 0x0100;

/// The devfs node marker shared by the primary and render-node VFS entries.
pub struct Card0 {
    device: Arc<drm::DeviceOwner>,
}

impl Card0 {
    pub(crate) fn new(device: Arc<drm::DeviceOwner>) -> Self {
        Self { device }
    }
}

fn open_card0_file(
    card: &Card0,
    file: ax_fs_ng::File,
    open_flags: u32,
) -> StarryResult<Arc<dyn FileLike>> {
    let rdev = file.location().metadata()?.rdev;
    let primary = card.device.primary_minor_index();
    let render = card.device.render_minor_index();
    let minor_index = match (primary, render) {
        (Some(index), _) if rdev == DeviceId::new(DRM_MAJOR, index) => index,
        (_, Some(index)) if rdev == DeviceId::new(DRM_MAJOR, index) => index,
        _ => return Err(StarryError::NoSuchDevice),
    };

    let opened = Card0File::open(
        KernelFile::open_device(file, open_flags)?,
        card.device.clone(),
        open_flags,
        minor_index,
    )?;
    Ok(opened)
}

static LEASE_FILE_OPS: LeaseFileOps = LeaseFileOps { open_lessee_fd };

/// Let `DRM_IOCTL_MODE_CREATE_LEASE` hand lessees their own DRM descriptors.
pub(crate) fn init() {
    install_lease_file_ops(&LEASE_FILE_OPS)
        .expect("DRM lease provider already belongs to another kernel");
}

/// # Safety
/// `host_file` must point to a live [`Card0File`]
/// whose ioctl is running; `setup` and `ctx` follow the [`LeaseFileOps`]
/// contract.
unsafe extern "C" fn open_lessee_fd(
    host_file: *const c_void,
    flags: c_int,
    setup: LesseeFileSetup,
    ctx: *mut c_void,
) -> c_int {
    // SAFETY: The ioctl borrows the same pinned owner supplied at open.
    let lessor = unsafe { &*host_file.cast::<Card0File>() };
    // SAFETY: forwarded caller contract for `setup` and `ctx`.
    match unsafe { lessor.open_lessee(flags as u32, setup, ctx) } {
        Ok(fd) => fd,
        Err(error) => -error.linux_errno().into_raw(),
    }
}

impl DeviceDriver for Card0 {
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<crate::device::DeviceOpenAction> {
        open_card0_file(self, file, flags).map(crate::device::DeviceOpenAction::Session)
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::BadFileDescriptor)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::BadFileDescriptor)
    }

    fn ioctl(&self, _current: &UserTaskRef, _cmd: u32, _arg: usize) -> VfsResult<usize> {
        // DRM operations require per-open `drm_file` state and are dispatched
        // by `Card0File`, never through the shared inode-level device object.
        Err(VfsError::NotATty)
    }

    fn shared_mapping(&self, _offset: u64, _length: u64) -> Option<SharedMapping> {
        None
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

struct Card0File {
    base: KernelFile,
    device: Arc<drm::DeviceOwner>,
    session: OpenFile,
    wait: DrmWait,
    open_flags: AtomicU32,
    flags_lock: Mutex<()>,
}

// SAFETY: The pinned file owns one transferable DRM session. The event
// waiter is detached before the session can be released.
unsafe impl Send for Card0File {}
// SAFETY: DRM serializes its client state. The VFS flag mirror is atomic,
// and the intrusive wait entry is changed only at open and final drop.
unsafe impl Sync for Card0File {}

impl Card0File {
    fn open(
        base: KernelFile,
        device: Arc<drm::DeviceOwner>,
        flags: u32,
        index: u32,
    ) -> StarryResult<Arc<Self>> {
        let session = OpenFile::open(index).map_err(errno_from_linux)?;
        let mut opened = Arc::try_new(Self {
            base,
            device,
            session,
            wait: DrmWait::new(),
            open_flags: AtomicU32::new(flags),
            flags_lock: Mutex::new(()),
        })
        .map_err(|_| StarryError::NoMemory)?;
        let host = Arc::as_ptr(&opened).cast();
        let owner = Arc::get_mut(&mut opened).expect("unpublished DRM file");
        let client = owner.session.as_ptr();
        // SAFETY: The Arc pins the owner before the first ioctl. Only a
        // synchronous lease ioctl borrows host_file. Drop removes the
        // waiter while the session still owns its queue.
        unsafe {
            (*client).host_file = host;
            owner.wait.attach(&raw mut (*client).event_wait);
        }
        Ok(opened)
    }

    /// Linux `file_clone_open()` for a lessee: a new open file description of
    /// the same DRM minor that inherits this file's access and status flags.
    ///
    /// # Safety
    /// `setup` and `ctx` must satisfy the [`LeaseFileOps`] contract.
    unsafe fn open_lessee(
        &self,
        flags: u32,
        setup: LesseeFileSetup,
        ctx: *mut c_void,
    ) -> StarryResult<c_int> {
        let reservation = FileDescriptorReservation::new()?;
        // SAFETY: this file's `drm_file` and its minor stay live while its
        // ioctl, which called us, is running.
        let minor_index = unsafe { (*(*self.session.as_ptr()).minor).index };
        let open_flags = self.open_flags() & !O_CLOEXEC;
        let access = open_flags & O_ACCMODE;
        let mut options = OpenOptions::new();
        options.read(access != O_WRONLY).write(access != O_RDONLY);
        let OpenResult::File(file) = options.open_loc(self.base.inner().location().clone())? else {
            return Err(StarryError::NoSuchDevice);
        };

        let opened = Self::open(
            KernelFile::open_device(file, open_flags)?,
            self.device.clone(),
            open_flags,
            minor_index as u32,
        )?;
        if open_flags & O_NONBLOCK != 0 {
            opened.set_nonblocking(true)?;
        }

        // Every fallible step is done: hand the unpublished drm_file to the
        // DRM core, then publish the descriptor.
        // SAFETY: The new session is still private. The caller guarantees
        // the setup callback and its context remain valid.
        unsafe { setup(opened.session.as_ptr(), ctx) };
        let fd = reservation.fd();
        reservation.install(FileDescriptor {
            inner: opened,
            cloexec: flags & O_CLOEXEC != 0,
        });
        Ok(fd)
    }

    fn read_events(&self, dst: &mut IoDst) -> StarryResult<usize> {
        // SAFETY: The session retains the event queue. DRM supplies complete
        // initialized events and commits only after a successful write.
        let result = unsafe {
            drm_read_kernel_to(
                self.session.as_ptr(),
                dst.remaining_mut(),
                |bytes| match dst.write_all(bytes) {
                    Ok(()) => bytes.len() as isize,
                    Err(_) => -(EFAULT as isize),
                },
            )
        };
        if result < 0 {
            Err(errno_from_linux(result as i32))
        } else {
            Ok(result as usize)
        }
    }

    fn poll_events(&self) -> IoEvents {
        // SAFETY: The open file retains its event queue and device.
        linux_poll_events(unsafe { drm_poll(self.session.as_ptr()) })
    }
}

/// One stable subscription per Starry file description, shared by all dup fds.
pub(super) struct DrmWait {
    pub(super) poll: PollSet,
    entry: UnsafeCell<WaitQueueEntry>,
    head: *mut WaitQueueHead,
}

impl DrmWait {
    pub(super) fn new() -> Self {
        Self {
            poll: PollSet::new(),
            // SAFETY: Zero represents an unlinked entry with no callback.
            entry: UnsafeCell::new(unsafe { mem::zeroed() }),
            head: ptr::null_mut(),
        }
    }

    /// # Safety
    /// Attach once before publication. Keep self pinned and the queue alive
    /// until detach has synchronized with any in-progress wakeup.
    pub(super) unsafe fn attach(&mut self, head: *mut WaitQueueHead) {
        assert!(self.head.is_null() && !head.is_null());
        self.head = head;
        let entry = self.entry.get();
        // SAFETY: The entry is exclusive until linked. The owning file
        // retains both the poll set and the queue until detach.
        unsafe {
            (*entry).private = ptr::from_ref(&self.poll).cast_mut().cast();
            (*entry).func = Some(wake_poll_waiters);
            init_list_head(ptr::addr_of_mut!((*entry).entry));
            add_wait_queue(head, entry);
        }
    }

    pub(super) fn detach(&mut self) {
        if !self.head.is_null() {
            // SAFETY: The attach contract keeps the queue and entry live.
            unsafe { remove_wait_queue(self.head, self.entry.get()) };
            self.head = ptr::null_mut();
        }
    }
}

/// # Safety
/// If non-null, `entry` must point to a valid, live `WaitQueueEntry` whose `private` field points to a live `PollSet`.
unsafe extern "C" fn wake_poll_waiters(
    entry: *mut WaitQueueEntry,
    _mode: u32,
    _sync: c_int,
    key: *mut c_void,
) -> c_int {
    if entry.is_null() {
        return 0;
    }
    // SAFETY: Each registered entry stores a live `PollSet` pointer in
    // `private`; the entry is removed from DRM's queue before the PollSet drops.
    let poll = unsafe { (*entry).private.cast::<PollSet>() };
    if !poll.is_null() {
        // the DRM compatibility layer sends RDIF completion and synthetic-vblank notifications
        // from task/deferred context. A future hardware IRQ path must defer
        // before entering the common DRM event-send path.
        // Unkeyed queue notifications are read readiness; keyed wakes also
        // carry terminal ERR/HUP when the shared device is unplugged.
        // SAFETY: The embedded PollSet is pinned until this wait entry is
        // removed, and the DRM compatibility layer invokes DRM event wakeups from task/deferred
        // context.
        let events = if key.is_null() {
            IoEvents::IN | IoEvents::RDNORM
        } else {
            linux_poll_events(key as usize as u32)
        };
        unsafe { (&*poll).wake_all(events) };
    }
    1
}

pub(super) fn linux_poll_events(mask: u32) -> IoEvents {
    let mut events = IoEvents::empty();
    events.set(IoEvents::IN, mask & DRM_EPOLLIN != 0);
    events.set(IoEvents::OUT, mask & DRM_EPOLLOUT != 0);
    events.set(IoEvents::RDNORM, mask & DRM_EPOLLRDNORM != 0);
    events.set(IoEvents::WRNORM, mask & DRM_EPOLLWRNORM != 0);
    events.set(IoEvents::ERR, mask & DRM_EPOLLERR != 0);
    events.set(IoEvents::HUP, mask & DRM_EPOLLHUP != 0);
    events
}

impl Pollable for Card0File {
    fn poll(&self) -> IoEvents {
        self.poll_events()
    }

    /// # Safety
    /// The caller must ensure that `sink` remains valid for registration and that this registration is properly unregistered before destruction.
    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if events.intersects(
            IoEvents::IN
                | IoEvents::RDNORM
                | IoEvents::OUT
                | IoEvents::WRNORM
                | IoEvents::ERR
                | IoEvents::HUP,
        ) {
            // SAFETY: The caller guarantees that 'sink' is valid for registration; '&self.wait.poll' lives as long as 'self'.
            unsafe { sink.register_shared(&self.wait.poll, events) };
        }
    }

    /// # Safety
    /// The caller must ensure that `sink` remains valid for registration and that this registration is properly unregistered before destruction.
    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if events.intersects(
            IoEvents::IN
                | IoEvents::RDNORM
                | IoEvents::OUT
                | IoEvents::WRNORM
                | IoEvents::ERR
                | IoEvents::HUP,
        ) {
            // SAFETY: The caller guarantees that 'sink' is valid for registration; '&self.wait.poll' lives as long as 'self'.
            unsafe { sink.register_exclusive(&self.wait.poll, events) };
        }
    }
}

impl FileLike for Card0File {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        self.base.statfs_identity()
    }

    fn validate_write_access(&self) -> StarryResult {
        self.base.validate_write_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        if dst.remaining_mut() == 0 {
            return Ok(0);
        }
        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(self, IoEvents::IN, self.nonblocking(), || {
                self.read_events(dst)
            }),
        )
        .into_result()?
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        Err(StarryError::BadFileDescriptor)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.base.stat()
    }

    fn path(&self) -> Cow<'_, str> {
        self.base.path()
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        // SAFETY: The open file owns its DRM session until Drop, and the VFS
        // supplies the currently executing user task for this syscall.
        unsafe { drm::ioctl(current, self.session.as_ptr(), cmd, arg) }
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        // SAFETY: The borrowed session pins the client throughout lookup.
        let lease = unsafe { drm::mmap(self.session.as_ptr(), offset, length) }
            .map_err(errno_from_linux)?;
        let range = lease.physical();
        let cached = lease.cached();
        let retainer = Some(Arc::new(lease) as Arc<dyn core::any::Any + Send + Sync>);
        Ok(if cached {
            Some(SharedMapping::linear(
                range,
                retainer,
                crate::mm::OffsetMode::Resolved,
                false,
            ))
        } else {
            Some(SharedMapping::linear(
                range,
                retainer,
                crate::mm::OffsetMode::Resolved,
                true,
            ))
        })
    }

    fn open_flags(&self) -> u32 {
        self.open_flags.load(Ordering::Acquire)
    }

    fn nonblocking(&self) -> bool {
        self.open_flags() & O_NONBLOCK != 0
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        let _guard = self.flags_lock.lock();
        self.base.set_nonblocking(nonblocking)?;
        let flags = if nonblocking {
            self.open_flags() | O_NONBLOCK
        } else {
            self.open_flags() & !O_NONBLOCK
        };
        self.open_flags.store(flags, Ordering::Release);
        Ok(())
    }
}

impl Drop for Card0File {
    fn drop(&mut self) {
        self.wait.detach();
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn restart_sys_is_deferred_to_signal_return_policy() {
        let error = errno_from_linux(-drm_kapi::config::ERESTARTSYS);
        assert!(matches!(error, StarryError::Interrupted));
        assert_eq!(error.linux_errno(), crate::Errno::EINTR);
    }
}
