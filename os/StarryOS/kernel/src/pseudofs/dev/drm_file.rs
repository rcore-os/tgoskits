//! StarryOS providers for the shared LinuxKPI DRM core.
//!
//! LinuxKPI files use the Starry descriptor table as their only fd namespace.
//! The wrapper owns exactly the anon_file::File reference transferred by the reservation;
//! fget returns a separate LinuxKPI reference.

#[cfg(all(test, axtest))]
mod tests;

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
use core::{
    ffi::{c_char, c_int, c_long, c_void},
    ptr,
    sync::atomic::{AtomicU32, Ordering},
};

use axfs_ng_vfs::DeviceId;
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::general::{ANON_INODE_FS_MAGIC, DMA_BUF_MAGIC, O_CLOEXEC, O_NONBLOCK};

use super::card0::linux_poll_events;
use crate::{
    StarryError, StarryResult,
    compat::drm::{
        runtime::config::{EIO, ENOMEM},
        session::{
            anon_file::{self, File as AnonymousFile},
            descriptor::ReservedFd,
        },
    },
    file::{
        FileDescriptor, FileDescriptorReservation, FileLike, IoDst, IoSrc, Kstat, StatfsIdentity,
        dma_buf_seek, get_file_like,
    },
    mm::SharedMapping,
    task::{UserTaskRef, try_current_user_task},
};

struct PendingFd {
    reservation: FileDescriptorReservation,
    file: Arc<DrmFileDescription>,
    cloexec: bool,
}

/// # Safety
/// `buf`, if non-null, must point to at least 16 writable bytes.
pub(crate) unsafe extern "C" fn copy_current_comm(buf: *mut c_char) {
    const TASK_COMM_LEN: usize = 16;

    if buf.is_null() {
        return;
    }
    // SAFETY: the LinuxKPI callback contract gives this provider a writable
    // TASK_COMM_LEN-byte destination owned by the caller.
    unsafe { ptr::write_bytes(buf, 0, TASK_COMM_LEN) };
    let Ok(Some(task)) = try_current_user_task() else {
        return;
    };
    // `name()` returns an Arc-backed immutable snapshot, so a concurrent
    // PR_SET_NAME cannot invalidate the bytes while this synchronous copy is
    // in progress.
    let name = task.name();
    let destination = buf.cast::<u8>();
    for (index, byte) in name.as_bytes().iter().take(TASK_COMM_LEN - 1).enumerate() {
        if *byte == 0 {
            break;
        }
        // SAFETY: `destination` is valid for TASK_COMM_LEN bytes and `index`
        // is bounded to the first TASK_COMM_LEN - 1 entries.
        unsafe { ptr::write(destination.add(index), *byte) };
    }
}

/// LinuxKPI passes an opaque scheduler identity token, not an axhal task
/// pointer. Only the currently executing Starry user thread can be resolved
/// through Starry's task API; kernel workers and mismatched tokens fail closed.
///
/// # Safety
/// `task` is an opaque scheduler token passed by LinuxKPI task runtime.
pub(crate) unsafe extern "C" fn starry_signal_pending_state(
    state: c_int,
    task: *mut c_void,
) -> bool {
    const TASK_INTERRUPTIBLE: c_int =
        crate::compat::drm::runtime::wait::TASK_INTERRUPTIBLE as c_int;

    if state & TASK_INTERRUPTIBLE == 0 || task.is_null() {
        return false;
    }
    let Some(current_id) = crate::compat::drm::runtime::worker::current_task_id() else {
        return false;
    };
    if current_id != task as usize as u64 {
        return false;
    }
    let Ok(Some(current)) = try_current_user_task() else {
        return false;
    };

    let signals = current.as_thread().signal();
    let mut unblocked = !signals.blocked();
    // Linux never allows SIGKILL or SIGSTOP to be blocked.
    unblocked.add(starry_signal::Signo::SIGKILL);
    unblocked.add(starry_signal::Signo::SIGSTOP);
    let pending = signals.pending() & unblocked;
    if pending.is_empty() {
        return false;
    }

    // A signal whose disposition is ignored (including default-ignore and
    // default-continue) does not interrupt Linux's interruptible waits.
    let actions = signals.process().actions();
    let actions = actions.lock_irqsave();
    (1..=64).any(|number| {
        starry_signal::Signo::from_repr(number)
            .is_some_and(|signo| pending.has(signo) && !actions[signo].is_ignore(signo))
    })
}

/// # Safety
/// `capability` is a Linux capability value.
pub(crate) unsafe extern "C" fn capable(capability: c_int) -> bool {
    capability >= 0
        && try_current_user_task()
            .ok()
            .flatten()
            .is_some_and(|task| task.as_thread().cred().has_cap(capability as u32))
}

/// # Safety
/// Must be called in a valid task execution context.
pub(crate) fn reserve_fd(flags: c_int) -> Result<Box<dyn ReservedFd>, c_int> {
    let reservation = FileDescriptorReservation::new().map_err(|e| -e.linux_errno().into_raw())?;
    let file = Arc::try_new(DrmFileDescription::pending()).map_err(|_| -ENOMEM)?;
    let pending = PendingFd {
        reservation,
        file,
        cloexec: flags as u32 & O_CLOEXEC != 0,
    };
    Ok(Box::try_new(pending).map_err(|_| -ENOMEM)?)
}

impl ReservedFd for PendingFd {
    fn fd(&self) -> c_int {
        self.reservation.fd()
    }

    unsafe fn install(self: Box<Self>, raw: *mut AnonymousFile) {
        let Self {
            reservation,
            mut file,
            cloexec,
        } = *self;
        // SAFETY: The reservation exclusively owns the pinned wrapper.
        // The transferred file reference retains the payload.
        unsafe {
            Arc::get_mut(&mut file)
                .expect("unpublished DRM file")
                .install(raw)
        };
        reservation.install(FileDescriptor {
            inner: file,
            cloexec,
        });
    }
}

/// # Safety
/// `name` must be a valid NUL-terminated C string. `fops` must point to a live `FileOperations`
/// table. `private_data` must remain valid for the lifetime of the returned file.
pub(crate) unsafe extern "C" fn fget(fd: c_int) -> *mut AnonymousFile {
    let Ok(file) = get_file_like(fd) else {
        return ptr::null_mut();
    };
    if let Some(kapi) = file.downcast_ref::<DrmFileDescription>() {
        let raw = kapi.raw;
        if raw.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `raw` is verified non-null and points to a live `AnonymousFile` owned by `kapi`.
        return unsafe { anon_file::get_file_file(raw) };
    }
    if let Some(dma_buf) = file.downcast_ref::<crate::file::dmabuf::DmaBufFile>() {
        return dma_buf.get_drm_file();
    }
    ptr::null_mut()
}

struct DrmFileDescription {
    raw: *mut AnonymousFile,
    flags: AtomicU32,
}

// SAFETY: The file reference is transferable and released exactly once.
unsafe impl Send for DrmFileDescription {}
// SAFETY: The pointer is immutable after publication. File callbacks and
// the payload synchronize their state, and flags are atomic.
unsafe impl Sync for DrmFileDescription {}

impl DrmFileDescription {
    fn pending() -> Self {
        Self {
            raw: ptr::null_mut(),
            flags: AtomicU32::new(0),
        }
    }

    /// # Safety
    /// Transfer one live file reference into this unpublished, pinned wrapper.
    unsafe fn install(&mut self, raw: *mut AnonymousFile) {
        self.raw = raw;
        // SAFETY: The caller transferred one live reference.
        *self.flags.get_mut() = unsafe { (*raw).f_flags };
    }

    fn events(&self) -> Option<&crate::compat::drm::runtime::events::EventSource> {
        // SAFETY: The wrapper retains the file, its operations and its payload.
        unsafe {
            let file = self.raw.as_ref()?;
            let poll = file.f_op.as_ref()?.poll.as_ref()?;
            Some((poll.events)(file))
        }
    }
}

impl Drop for DrmFileDescription {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: Only the final wrapper owner releases this reference.
            unsafe { anon_file::fput_file(self.raw) };
        }
    }
}

impl FileLike for DrmFileDescription {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        let raw = self.raw;
        if raw.is_null() {
            return None;
        }
        // SAFETY: DrmFileDescription owns the installed AnonymousFile reference until drop.
        let is_dma_buf =
            unsafe { crate::compat::drm::buffer::dma_buf::drm_dma_buf_from_file(raw) }.is_some();
        Some(StatfsIdentity::Pseudo(if is_dma_buf {
            DMA_BUF_MAGIC
        } else {
            ANON_INODE_FS_MAGIC
        }))
    }

    fn seek(&self, pos: ax_io::SeekFrom) -> StarryResult<u64> {
        let raw = self.raw;
        if raw.is_null() {
            return Err(StarryError::BadFileDescriptor);
        }
        // Only DMA-BUF anon files support Linux's size-probe seeks; other
        // LinuxKPI anon inodes such as sync_file remain non-seekable.
        // SAFETY: `raw` is checked non-null and points to a valid live `AnonymousFile`.
        let Some(dmabuf) =
            (unsafe { crate::compat::drm::buffer::dma_buf::drm_dma_buf_from_file(raw) })
        else {
            return Err(StarryError::from(crate::Errno::ESPIPE));
        };
        // SAFETY: `dmabuf` is verified non-null and live from `drm_dma_buf_from_file`.
        dma_buf_seek(unsafe { (*dmabuf).size as u64 }, pos)
    }

    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn read(&self, _dst: &mut IoDst) -> StarryResult<usize> {
        Err(StarryError::InvalidInput)
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        Err(StarryError::InvalidInput)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        // Linux anon_inode/dma-buf stats expose permissions without an inode
        // type; dma_buf_export additionally sets i_size to the exported size.
        let mut stat = Kstat {
            mode: 0o600,
            rdev: DeviceId::default(),
            ..Kstat::default()
        };
        let raw = self.raw;
        if !raw.is_null()
            // SAFETY: `raw` is non-null and points to a valid live `AnonymousFile`.
            && let Some(dmabuf) =
                (unsafe { crate::compat::drm::buffer::dma_buf::drm_dma_buf_from_file(raw) })
        {
            // SAFETY: `dmabuf` is non-null and valid for inspection.
            stat.size = unsafe { (*dmabuf).size as u64 };
        }
        Ok(stat)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:drm-kapi".into()
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        let raw = self.raw;
        if raw.is_null() {
            return Err(StarryError::BadFileDescriptor);
        }
        // SAFETY: `raw` is checked non-null and points to a valid `AnonymousFile`.
        let fops = unsafe { (*raw).f_op };
        if fops.is_null() {
            return Err(StarryError::NotATty);
        }
        // SAFETY: `fops` is non-null and points to valid `FileOperations`.
        let Some(ioctl) = (unsafe { (*fops).unlocked_ioctl }) else {
            return Err(StarryError::NotATty);
        };
        // SAFETY: Calls the driver's ioctl function with valid parameters.
        let result: c_long = unsafe { ioctl(raw, cmd, arg) };
        if result < 0 {
            let errno = c_int::try_from(result.saturating_neg()).unwrap_or(EIO);
            if errno == crate::compat::drm::runtime::config::ERESTARTSYS {
                // Preserve the internal restart class until Starry's signal
                // return path applies EINTR/SA_RESTART policy.
                Err(StarryError::Interrupted)
            } else {
                Err(StarryError::from(crate::Errno::new(errno)))
            }
        } else {
            let _ = current;
            Ok(result as usize)
        }
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        let raw = self.raw;
        if raw.is_null() {
            return Err(StarryError::BadFileDescriptor);
        }
        // The DRM core owns the exact DMA_BUF_FOPS discriminator. Do not
        // inspect `_private_data` until it confirms this is a DMA-BUF file;
        // other anon-inode fds (notably sync_file) store different objects.
        // SAFETY: `raw` is checked non-null and points to a valid `AnonymousFile`.
        let Some(dmabuf) =
            (unsafe { crate::compat::drm::buffer::dma_buf::drm_dma_buf_from_file(raw) })
        else {
            return Ok(None);
        };
        let Some(device) = crate::compat::drm::device() else {
            return Ok(None);
        };
        // SAFETY: `device.raw()` and `dmabuf` are non-null and valid for query.
        if !unsafe {
            crate::compat::drm::buffer::prime::drm_gem_is_prime_exported_dma_buf(
                device.raw(),
                dmabuf,
            )
        } {
            return Ok(None);
        }
        // The DMA-BUF file reference pins `dmabuf` and its GEM object for the
        // synchronous lease creation; the lease takes its own GEM reference.
        // SAFETY: `dmabuf` is verified to be a PRIME DMA-BUF whose `r#priv` holds the `DrmGemObject`.
        let obj = unsafe {
            (*dmabuf)
                .r#priv
                .cast::<crate::compat::drm::buffer::gem_types::DrmGemObject>()
        };
        // SAFETY: the verified DRM PRIME DMA-BUF file pins this exported GEM
        // object for the synchronous lease creation; mmap_gem_object takes a
        // separate GEM reference for the returned lease.
        let lease = unsafe { crate::compat::drm::mmap_gem_object(obj, offset, length) }.map_err(
            |error| {
                let errno = error.saturating_neg();
                StarryError::from(crate::Errno::new(errno))
            },
        )?;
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
        self.flags.load(Ordering::Acquire)
    }

    fn nonblocking(&self) -> bool {
        self.open_flags() & O_NONBLOCK != 0
    }

    fn set_nonblocking(&self, nonblocking: bool) -> StarryResult {
        if nonblocking {
            self.flags.fetch_or(O_NONBLOCK, Ordering::AcqRel);
        } else {
            self.flags.fetch_and(!O_NONBLOCK, Ordering::AcqRel);
        }
        Ok(())
    }
}

impl Pollable for DrmFileDescription {
    fn poll(&self) -> IoEvents {
        let raw = self.raw;
        if raw.is_null() {
            return IoEvents::ERR | IoEvents::HUP;
        }
        // SAFETY: `raw` is checked non-null and points to a valid `AnonymousFile`.
        let fops = unsafe { (*raw).f_op };
        if fops.is_null() {
            return IoEvents::IN | IoEvents::OUT;
        }
        // SAFETY: The wrapper retains the immutable operations and payload.
        let Some(poll) = (unsafe { &(*fops).poll }) else {
            return IoEvents::IN | IoEvents::OUT;
        };
        // SAFETY: The wrapper retains the payload until the final release.
        linux_poll_events(unsafe { (poll.readiness)(raw) })
    }

    /// # Safety
    /// Must be called in task or deferred context. The caller must guarantee `&self`
    /// remains valid for the duration of the registration on `sink`.
    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        let Some(source) = self.events() else { return };
        // SAFETY: Registration runs in task context and the file retains the source.
        unsafe { sink.register_shared(super::drm_poll::subscribe(source), events) };
    }

    /// # Safety
    /// Must be called in task or deferred context. The caller must guarantee `&self`
    /// remains valid for the duration of the registration on `sink`.
    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        let Some(source) = self.events() else { return };
        // SAFETY: Registration runs in task context and the file retains the source.
        unsafe { sink.register_exclusive(super::drm_poll::subscribe(source), events) };
    }
}
