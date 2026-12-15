//! An exported descriptor keeps the object alive independently of DRM handles.

use alloc::{borrow::Cow, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use axpoll::{IoEvents, Pollable, SharedRegistrationSink};
use drm_kapi::config::{EINVAL, ENOMEM};
use kdrm_core::drm_syncobj_upstream::{
    DrmSyncobj, export_sync_file, import_sync_file, insert_syncobj,
};
use linux_drm_uapi::{
    uapi_drm_consts::{
        DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE, DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE,
        DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE, DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE,
    },
    uapi_drm_types::DrmSyncobjHandle,
};
use linux_raw_sys::general::{ANON_INODE_FS_MAGIC, O_NONBLOCK};

use super::Session;
use crate::{
    Errno, StarryError, StarryResult,
    file::{
        FileDescriptor, FileDescriptorReservation, FileLike, Kstat, StatfsIdentity, get_file_like,
    },
};

struct SyncobjFile {
    object: Arc<DrmSyncobj>,
    nonblocking: AtomicBool,
}

impl Pollable for SyncobjFile {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    unsafe fn register_shared(&self, _sink: &mut dyn SharedRegistrationSink, _events: IoEvents) {
        // Only sync_file descriptors expose changes in fence readiness.
    }
}

impl FileLike for SyncobjFile {
    fn supports_epoll(&self) -> bool {
        false
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::from(Errno::EBADF))
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(ANON_INODE_FS_MAGIC))
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat {
            mode: 0o600,
            ..Default::default()
        })
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:syncobj_file".into()
    }

    fn open_flags(&self) -> u32 {
        if self.nonblocking() { O_NONBLOCK } else { 0 }
    }

    fn nonblocking(&self) -> bool {
        self.nonblocking.load(Ordering::Relaxed)
    }

    fn set_nonblocking(&self, value: bool) -> StarryResult {
        self.nonblocking.store(value, Ordering::Relaxed);
        Ok(())
    }
}

impl Session<'_> {
    pub(super) fn export(&self, args: &mut DrmSyncobjHandle) -> Result<(), i32> {
        const SYNC_FILE: u32 = DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE;
        const TIMELINE: u32 = DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE;
        let point = validate(args, SYNC_FILE, TIMELINE)?;
        if args.flags & SYNC_FILE != 0 {
            // SAFETY: The ioctl keeps this DRM session live through export.
            args.fd = unsafe { export_sync_file(self.file, args.handle, point) }?;
            return Ok(());
        }
        let object = self.lookup(args.handle).map_err(|_| -EINVAL)?;
        let slot = FileDescriptorReservation::new().map_err(|e| -e.linux_errno().into_raw())?;
        let inner = Arc::try_new(SyncobjFile {
            object,
            nonblocking: AtomicBool::new(false),
        })
        .map_err(|_| -ENOMEM)?;
        args.fd = slot.fd();
        slot.install(FileDescriptor {
            inner,
            cloexec: true,
        });
        Ok(())
    }

    pub(super) fn import(&self, args: &mut DrmSyncobjHandle) -> Result<(), i32> {
        const SYNC_FILE: u32 = DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE;
        const TIMELINE: u32 = DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE;
        let point = validate(args, SYNC_FILE, TIMELINE)?;
        if args.flags & SYNC_FILE != 0 {
            // SAFETY: The ioctl keeps this DRM session live through import.
            return unsafe { import_sync_file(self.file, args.handle, args.fd, point) };
        }
        let file = get_file_like(args.fd).map_err(|_| -EINVAL)?;
        let source = file.downcast_arc::<SyncobjFile>().map_err(|_| -EINVAL)?;
        // SAFETY: The ioctl retains the session until the table owns the new reference.
        args.handle = unsafe { insert_syncobj(self.file, source.object.clone()) }?;
        Ok(())
    }
}

fn validate(args: &DrmSyncobjHandle, sync_file: u32, timeline: u32) -> Result<u64, i32> {
    if args.pad != 0
        || args.flags & !(sync_file | timeline) != 0
        || (args.flags & sync_file == 0 && args.point != 0)
    {
        return Err(-EINVAL);
    }
    Ok(if args.flags & timeline != 0 {
        args.point
    } else {
        0
    })
}
