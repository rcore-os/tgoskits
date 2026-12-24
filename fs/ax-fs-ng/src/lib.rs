//! ArceOS filesystem module.
//!
//! Provides high-level filesystem operations built on top of the VFS layer,
//! including file I/O with page caching, directory traversal, and
//! `std::fs`-like APIs.

#![cfg_attr(all(not(test), not(doc)), no_std)]
#![feature(core_io)]
#![feature(core_io_borrowed_buf)]
#![allow(clippy::new_ret_no_self)]

extern crate alloc;
#[cfg(test)]
extern crate ax_runtime;
#[cfg(all(not(test), feature = "host-test"))]
extern crate std;

#[macro_use]
extern crate log;

use alloc::sync::Arc;

use ax_lazyinit::OnceLock;
pub use axfs_ng_vfs::{FileTime, TimeUpdate, VfsError, VfsResult};
use axfs_ng_vfs::{Location, VfsDomain};

pub mod api;
pub(crate) mod block;
pub mod block_filesystem;
pub use block_filesystem::BlockFilesystemType;
pub mod bootargs;
pub mod bundle;
mod error;
pub mod file;
pub mod fops;
mod fs;
mod fs_core;
mod highlevel;
pub mod initramfs;
pub mod migration;
mod mounts;
pub mod os;
pub mod root;
#[cfg(test)]
mod test_memory;
pub(crate) mod volume;

pub(crate) use block::{
    BlockRegion,
    runtime::{BlockIoStats, DeviceRef},
};
pub use error::block_error_to_vfs_error;
pub(crate) use error::{BlockError, BlockResult, io_error_to_vfs_error, vfs_error_to_io_error};
#[cfg(feature = "vfs")]
pub use highlevel::*;
pub(crate) use mounts::register_mounted_filesystem;
/// Filesystem construction and high-level VFS entry points.
///
/// This module is available only with the `vfs` feature.
#[cfg(feature = "vfs")]
pub mod vfs {
    /// Create a filesystem from an owned file source.
    #[cfg(feature = "native-block")]
    pub use crate::fs::new_from_file as new_filesystem_from_file;
    /// Create a filesystem from a native block runtime handle.
    #[cfg(feature = "native-block")]
    pub use crate::fs::new_from_handle as new_filesystem_from_handle;
    pub use crate::highlevel::*;
}

fn finish_filesystem_init(fs: axfs_ng_vfs::Filesystem, source: &str) -> Location {
    info!("  filesystem type: {:?}", fs.name());

    // Keep an immutable namespace anchor; the actual root mount can then be
    // pivoted and detached without invalidating the namespace itself.
    use axfs_ng_vfs::tree::{DirSchema, SimpleDir, SimpleFs};

    let anchor_fs = SimpleFs::new_with(filesystem_domain(), "nullfs".into(), 0, |fs| {
        SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
    });
    let anchor = axfs_ng_vfs::Mountpoint::new_root_with_source(&anchor_fs, "nullfs");
    anchor
        .set_readonly(true)
        .expect("unpublished namespace anchor has no writers");
    let mp = anchor
        .root_location()
        .mount_with_source(&fs, source)
        .expect("initial filesystem mount");
    let root = mp.root_location();
    register_mounted_filesystem(fs);
    highlevel::ROOT_FS_CONTEXT.call_once(|| {
        highlevel::FsContext::new(root.clone())
            .expect("initial filesystem root must be live")
            .into_shared()
    });
    root
}

/// Returns the VFS domain shared by filesystems assembled by this runtime.
pub fn filesystem_domain() -> &'static Arc<VfsDomain> {
    static DOMAIN: OnceLock<Arc<VfsDomain>> = OnceLock::new();
    DOMAIN.call_once(VfsDomain::new)
}

/// Flushes cached file data and shuts down all registered filesystems.
///
/// When the `vfs` feature is enabled, cached files are synced before shutdown.
/// If that synchronization fails, shutdown does not start and the error is
/// returned. Filesystems are shut down in reverse registration order; a
/// filesystem whose shutdown fails remains registered for retry, and the first
/// error is returned.
pub fn shutdown_filesystems() -> axfs_ng_vfs::VfsResult {
    #[cfg(feature = "vfs")]
    highlevel::sync_all_cached_files(false)?;
    mounts::shutdown_registered_filesystems()
}
