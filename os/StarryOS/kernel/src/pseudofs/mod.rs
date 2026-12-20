//! Basic virtual filesystem support

pub(crate) mod cgroup;
pub mod debug;
pub mod dev;
#[cfg(feature = "dynamic_debug")]
mod dyn_debug;
pub(crate) mod mount_types;
mod mqueue;
pub(crate) mod proc;
pub(crate) use proc::{ProcTerminal, StarryLinkResolver, starry_link_resolver};
pub(crate) mod proc_mountinfo;
mod static_dir;
mod sysfs;
#[cfg(feature = "usb")]
pub(crate) mod usbfs;

use alloc::sync::Arc;

use ax_fs_ng::vfs::FsContext;
pub use axfs_ng_vfs::tree::{
    DirMaker, DirSchema, DirectRwFsFileOps, NodeOpsMux, RwFile, SeqObject, SimpleDir, SimpleDirOps,
    SimpleFile, SimpleFileOperation, SimpleFileOps, SimpleFs, SimpleFsNode, SimpleSymlink,
    SpecialFsFile,
};
use axfs_ng_vfs::{AllowAllPolicy, DirEntry, Filesystem, NodePermission};

pub(crate) use self::mount_types::mqueue_device;
use crate::StarryResult;

pub(crate) fn poll_source(entry: &DirEntry) -> Option<Arc<dyn axpoll::Pollable + Send + Sync>> {
    if let Some(device) = entry.user_data().get::<crate::device::ScopedDriver>() {
        return Some(device);
    }
    let backing = axfs_backends::overlay::backing_entry(entry)?;
    poll_source(&backing)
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

    let fs = crate::file::fs_snapshot(linux_raw_sys::general::AT_FDCWD)?;
    #[cfg(feature = "usb")]
    usbfs::init();
    let root_mount_device = fs.root_dir().mountpoint().device();
    let devtmpfs = dev::new_devfs(root_mount_device)?;
    mount_at(&fs, "/dev", devtmpfs.clone())?;

    mount_at(&fs, "/dev/shm", axfs_backends::memory::tmpfs())?;
    mount_at(&fs, "/tmp", axfs_backends::memory::tmpfs())?;

    let mqueue = mqueue::new_mqueuefs();
    mount_at(&fs, "/dev/mqueue", mqueue.clone())?;

    mount_at(
        &fs,
        "/proc",
        proc::new_procfs(crate::task::ROOT_PID_NS.clone()),
    )?;

    let sysfs = sysfs::new_sysfs();
    mount_at(&fs, "/sys", sysfs.clone())?;

    let debugfs = debug::new_debugfs();
    mount_at(&fs, "/sys/kernel/debug", debugfs.clone())?;

    mount_types::register(devtmpfs, sysfs, mqueue, debugfs)?;

    #[cfg(feature = "dev-log")]
    dev::bind_dev_log().expect("Failed to bind /dev/log");

    Ok(())
}
