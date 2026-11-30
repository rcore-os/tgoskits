//! Basic virtual filesystem support

pub(crate) mod cgroup;
pub mod debug;
pub mod dev;
mod device;
mod dyn_debug;
mod mount_types;
mod mqueue;
pub(crate) mod overlay;
pub(crate) mod proc;
pub(crate) mod proc_mountinfo;
mod sysfs;
pub(crate) mod usbfs;

use alloc::sync::Arc;

pub use ax_fs_ng::MemoryFs;
use ax_fs_ng::vfs::{FsContext, current_fs_context};
pub use axfs_ng_vfs::tree::{
    DirMaker, DirSchema, DirectRwFsFileOps, NodeOpsMux, RwFile, SeqObject, SimpleDir, SimpleDirOps,
    SimpleFile, SimpleFileOperation, SimpleFileOps, SimpleFs, SimpleFsNode, SimpleSymlink,
    SpecialFsFile, dummy_stat_fs,
};
use axfs_ng_vfs::{AllowAllPolicy, DirEntry, Filesystem, NodePermission};

pub use self::device::*;
use crate::StarryResult;

pub(crate) fn poll_source(entry: &DirEntry) -> Option<Arc<dyn axpoll::Pollable + Send + Sync>> {
    if let Some(device) = entry.user_data().get::<crate::device::ScopedDriver>() {
        return Some(device);
    }
    if let Ok(overlay) = entry.downcast::<overlay::OverlayFile>() {
        return overlay.opened_poll_source();
    }
    None
}

const DIR_PERMISSION: NodePermission = NodePermission::from_bits_truncate(0o755);

fn mount_at(fs: &FsContext, path: &str, mount_fs: Filesystem) -> StarryResult<()> {
    let initial_resolve = fs.resolve(path);
    if initial_resolve.is_err() {
        fs.create_dir(path, DIR_PERMISSION, 0, 0, &AllowAllPolicy)?;
    }
    let loc = fs.resolve(path)?;
    loc.mount_with_source(&mount_fs, mount_fs.name())?;
    info!("Mounted {} at {}", mount_fs.name(), path);
    Ok(())
}

/// Mount all filesystems
pub fn mount_all() -> StarryResult<()> {
    info!("Initialize pseudofs...");

    let fs_context = current_fs_context();
    let fs = fs_context.lock();
    let usbfs = usbfs::new_usbfs()?;
    let root_mount_device = fs.root_dir().mountpoint().device();
    let devtmpfs = dev::new_devfs(root_mount_device)?;
    mount_at(&fs, "/dev", devtmpfs.clone())?;
    if let Some(dev_usbfs) = usbfs {
        mount_at(&fs, "/dev/bus/usb", dev_usbfs)?;
    }

    mount_at(&fs, "/dev/shm", MemoryFs::new())?;
    mount_at(&fs, "/tmp", MemoryFs::new())?;

    let mqueue = mqueue::new_mqueuefs();
    mount_at(&fs, "/dev/mqueue", mqueue.clone())?;

    mount_at(
        &fs,
        "/proc",
        proc::new_procfs(crate::task::ROOT_PID_NS.clone()),
    )?;

    let sysfs = sysfs::new_sysfs();
    mount_at(&fs, "/sys", sysfs.clone())?;
    if usbfs::has_manager() {
        mount_at(&fs, "/sys/bus/usb", usbfs::new_bus_usb_sysfs())?;
    }

    let debugfs = debug::new_debugfs();
    mount_at(&fs, "/sys/kernel/debug", debugfs.clone())?;

    drop(fs);
    mount_types::register(devtmpfs, sysfs, mqueue, debugfs)?;

    #[cfg(feature = "dev-log")]
    dev::bind_dev_log().expect("Failed to bind /dev/log");

    Ok(())
}
