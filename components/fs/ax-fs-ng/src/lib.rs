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
use axfs_ng_vfs::VfsDomain;
pub use axfs_ng_vfs::{FileTime, TimeUpdate, VfsError, VfsResult};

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
pub use mounts::FilesystemShutdown;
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
    /// Opens a native block volume using asynchronous filesystem operations.
    #[cfg(feature = "native-block")]
    pub use crate::fs::new_from_handle_async as new_filesystem_from_handle_async;
    pub use crate::highlevel::*;
}

fn mount_initial_filesystem(
    domain: &Arc<VfsDomain>,
    fs: &axfs_ng_vfs::Filesystem,
    source: &str,
) -> VfsResult<highlevel::FsContext> {
    info!("  filesystem type: {:?}", fs.name());

    // Keep an immutable namespace anchor; the actual root mount can then be
    // pivoted and detached without invalidating the namespace itself.
    use axfs_ng_vfs::tree::{DirSchema, SimpleDir, SimpleFs};

    let anchor_fs = SimpleFs::new_with(domain, "nullfs".into(), 0, |fs| {
        SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
    });
    let anchor = axfs_ng_vfs::Mountpoint::new_root_with_source(&anchor_fs, "nullfs");
    anchor.set_readonly(true)?;
    let mp = anchor.root_location().mount_with_source(fs, source)?;
    // The child has only a weak parent link. Capture the namespace before
    // releasing the last local owner of the anchor.
    highlevel::FsContext::new(mp.root_location())
}

fn finish_filesystem_init(fs: axfs_ng_vfs::Filesystem, source: &str) {
    let publication = mounts::registry()
        .begin()
        .expect("initial filesystem admission");
    let context = mount_initial_filesystem(filesystem_domain(), &fs, source)
        .expect("initial filesystem mount");
    publication.retain(&fs);
    highlevel::ROOT_FS_CONTEXT.call_once(|| context.into_shared());
}

/// Returns the VFS domain shared by filesystems assembled by this runtime.
pub fn filesystem_domain() -> &'static Arc<VfsDomain> {
    static DOMAIN: OnceLock<Arc<VfsDomain>> = OnceLock::new();
    DOMAIN.call_once(|| VfsDomain::with_mount_admission(Some(mounts::registry().clone())))
}

/// Flushes the live filesystem instances after global page writeback.
/// Bind mounts share a single instance. A failed flush does not prevent
/// the remaining backends from submitting their writes.
pub fn flush_filesystems() -> VfsResult<()> {
    mounts::registry().flush()
}

/// Reserves the mount set and flushes cached files before a terminal transition.
/// Stop external producers first, as for [`shutdown_filesystems`]. This may
/// block. A cache error or cancellation leaves active mounts available; no
/// backend closes until [`FilesystemShutdown::commit`].
pub fn prepare_filesystem_shutdown() -> VfsResult<FilesystemShutdown<'static>> {
    mounts::registry().prepare_shutdown(prepare_shutdown)
}

/// Shuts down this runtime's filesystems in reverse dependency order.
///
/// The embedding OS must first stop external producers, including users of
/// existing shared writable mappings (a cache guard cannot revoke writable
/// PTEs). Keep I/O workers, interrupts and devices available until success.
/// This is not a replacement for caller-requested sync or an OS-wide freeze.
///
/// A competing shutdown or pending mount publication returns ResourceBusy.
/// Cache preparation failure restores mount admission. Once backend shutdown
/// starts, admission stays closed even on error: retry resumes with the failed
/// instance, without revisiting closed children. Backends may be irreversibly
/// closed; an error is not permission to resume users or remove devices.
pub fn shutdown_filesystems() -> axfs_ng_vfs::VfsResult {
    mounts::registry().shutdown(prepare_shutdown)
}

fn prepare_shutdown() -> VfsResult<()> {
    #[cfg(feature = "vfs")]
    highlevel::sync_all_cached_files(false)?;
    Ok(())
}

// Shared state machines specialize away all suspension points for synchronous
// callers. A Pending result would mean a new wait was added to the wrong path.
fn synchronous<F: core::future::Future>(operation: F) -> F::Output {
    use core::task::{Context, Poll, Waker};
    let mut operation = core::pin::pin!(operation);
    match operation
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => unreachable!("synchronous operation suspended"),
    }
}
