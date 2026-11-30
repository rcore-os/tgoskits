//! Basic virtual filesystem support

pub(crate) mod cgroup;
pub mod debug;
pub mod dev;
mod device;
mod dir;
mod dyn_debug;
mod file;
mod fs;
mod mount_types;
mod mqueue;
pub(crate) mod overlay;
pub(crate) mod proc;
mod proc_mountinfo;
mod sysfs;
pub(crate) mod usbfs;

use alloc::{boxed::Box, sync::Arc};

pub use ax_fs_ng::MemoryFs;
use ax_fs_ng::vfs::{FsContext, current_fs_context};
use ax_lazyinit::LazyInit;
use axfs_ng_vfs::{
    DirEntry, DirNodeOps, FileNodeOps, Filesystem, MutationCredentials, NodePermission,
    WeakDirEntry,
};

pub use self::{device::*, dir::*, file::*, fs::*};
use crate::StarryResult;

pub(crate) fn poll_source(entry: &DirEntry) -> Option<Arc<dyn axpoll::Pollable + Send + Sync>> {
    if let Ok(device) = entry.downcast::<Device>() {
        return Some(device);
    }
    if let Ok(overlay) = entry.downcast::<overlay::OverlayFile>() {
        return overlay.opened_poll_source();
    }
    None
}

/// A callback that builds a `Arc<dyn DirNodeOps>` for a given
/// `WeakDirEntry`.
pub type DirMaker = Arc<dyn Fn(WeakDirEntry) -> Arc<dyn DirNodeOps> + Send + Sync>;

/// An enum containing either a directory ([`DirMaker`]) or a file (`Arc<dyn
/// FileNodeOps>`).
#[derive(Clone)]
pub enum NodeOpsMux {
    /// A directory node.
    Dir(DirMaker),
    /// A file node.
    File(Arc<dyn FileNodeOps>),
}

enum NodeOpsMuxTy {
    Static(NodeOpsMux),
    Dynamic(Box<dyn Fn() -> NodeOpsMux + Send + Sync>),
}

impl From<DirMaker> for NodeOpsMux {
    fn from(maker: DirMaker) -> Self {
        Self::Dir(maker)
    }
}

impl<T: FileNodeOps> From<Arc<T>> for NodeOpsMux {
    fn from(ops: Arc<T>) -> Self {
        Self::File(ops)
    }
}

const DIR_PERMISSION: NodePermission = NodePermission::from_bits_truncate(0o755);

static SHM_TMPFS: LazyInit<Arc<MemoryFs>> = LazyInit::new();
static TMP_TMPFS: LazyInit<Arc<MemoryFs>> = LazyInit::new();

pub fn shm_tmpfs() -> Option<Arc<MemoryFs>> {
    SHM_TMPFS.get().map(Arc::clone)
}

pub fn tmp_tmpfs() -> Option<Arc<MemoryFs>> {
    TMP_TMPFS.get().map(Arc::clone)
}

fn mount_at(fs: &FsContext, path: &str, mount_fs: Filesystem) -> StarryResult<()> {
    let initial_resolve = fs.resolve(path);
    if initial_resolve.is_err() {
        fs.create_dir(path, DIR_PERMISSION, 0, 0, &MutationCredentials::root())?;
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

    let (shm_fs, shm_handle) = MemoryFs::new_with_handle();
    mount_at(&fs, "/dev/shm", shm_fs)?;
    SHM_TMPFS.init_once(shm_handle);

    let (tmp_fs, tmp_handle) = MemoryFs::new_with_handle();
    mount_at(&fs, "/tmp", tmp_fs)?;
    TMP_TMPFS.init_once(tmp_handle);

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
