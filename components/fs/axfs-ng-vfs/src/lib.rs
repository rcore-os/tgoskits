//! Core virtual filesystem abstractions for ArceOS.
//!
//! This crate provides filesystem registration, mount namespaces and
//! propagation, dentries and node operations, path handling, and typed VFS
//! errors shared by filesystem backends and operating-system adapters.

#![no_std]
extern crate alloc;
#[cfg(test)]
#[path = "../tests/support/host_sync.rs"]
mod host_sync;
#[cfg(test)]
extern crate std;

mod domain;
mod fs;
mod mount;
mod namespace;
mod node;
pub mod path;
mod policy;
mod registry;
pub mod sync;
pub mod tree;
mod types;
mod write_admission;
mod writeback_policy;

pub use domain::{
    InodeIdentityReservation, InodeIdentityToken, InodeLifecycleObserver, MountAdmission,
    VfsDomain, WeakObserverRegistry,
};
pub use fs::*;
pub use mount::*;
pub use namespace::{NamespaceAccess, NamespaceRead, NamespaceWrite};
pub use node::*;
pub use policy::{AccessPolicy, AllowAllPolicy};
pub use registry::{
    FilesystemRegistry, FilesystemType, MountConfigContext, MountParameter, MountRequest,
};
pub use types::*;
pub use write_admission::*;
pub use writeback_policy::*;

/// Errors owned by the virtual-filesystem domain.
/// Errors returned by virtual filesystem operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VfsError {
    /// An object with the requested name already exists.
    #[error("filesystem object already exists")]
    AlreadyExists,
    /// A user or kernel buffer address is invalid for the requested operation.
    #[error("bad filesystem address")]
    BadAddress,
    /// A file descriptor is invalid or was not opened for the requested access.
    #[error("bad file descriptor")]
    BadFileDescriptor,
    /// The filesystem, inode, or mount is in an invalid state.
    #[error("filesystem is in an invalid state")]
    BadState,
    /// The operation would cross between different filesystem instances or VFS domains.
    #[error("operation crosses filesystem devices")]
    CrossesDevices,
    /// A requested filesystem data object, such as an extended attribute, is missing.
    #[error("filesystem extended attribute data is missing")]
    DataMissing,
    /// The target directory still contains entries.
    #[error("directory is not empty")]
    DirectoryNotEmpty,
    /// On-disk filesystem metadata is corrupted.
    #[error("filesystem metadata is corrupted")]
    FilesystemCorrupted,
    /// Symbolic-link or mount traversal exceeded the loop limit.
    #[error("filesystem traversal loop detected")]
    FilesystemLoop,
    /// The resulting file would exceed the filesystem's maximum size.
    #[error("filesystem file is too large")]
    FileTooLarge,
    /// Stored or supplied data is structurally invalid.
    #[error("filesystem data is invalid")]
    InvalidData,
    /// The caller supplied an invalid path, offset, length, or option.
    #[error("filesystem input is invalid")]
    InvalidInput,
    /// A blocking operation was interrupted before completion.
    #[error("filesystem operation was interrupted")]
    Interrupted,
    /// The lower-level storage operation failed.
    #[error("filesystem I/O failed")]
    Io,
    /// A file-only operation was attempted on a directory.
    #[error("filesystem object is a directory")]
    IsADirectory,
    /// A path component exceeds [`path::MAX_NAME_LEN`].
    #[error("filesystem name is too long")]
    NameTooLong,
    /// Memory allocation for filesystem state failed.
    #[error("filesystem allocation failed")]
    NoMemory,
    /// The referenced filesystem device does not exist.
    #[error("filesystem device does not exist")]
    NoSuchDevice,
    /// The device node has no underlying device or address.
    #[error("filesystem device or address does not exist")]
    NoSuchDeviceOrAddress,
    /// An operation requiring a block device was used on another node type.
    #[error("filesystem object is not a block device")]
    NotABlockDevice,
    /// A path component or operation target is not a directory.
    #[error("filesystem object is not a directory")]
    NotADirectory,
    /// A terminal-only operation was attempted on a non-terminal node.
    #[error("filesystem object is not a tty")]
    NotATty,
    /// The requested path or object was not found.
    #[error("filesystem object was not found")]
    NotFound,
    /// The operation is forbidden by object ownership, flags, or mount policy.
    #[error("filesystem operation is not permitted")]
    OperationNotPermitted,
    /// The filesystem or node does not support the requested operation.
    #[error("filesystem operation is not supported by this object")]
    OperationNotSupported,
    /// Access was denied by permission or access-policy checks.
    #[error("filesystem permission denied")]
    PermissionDenied,
    /// A user, group, or filesystem quota would be exceeded.
    #[error("filesystem quota is exceeded")]
    QuotaExceeded,
    /// A write or mutation was attempted on a read-only filesystem or mount.
    #[error("filesystem is read-only")]
    ReadOnlyFilesystem,
    /// The target resource is busy or cannot be changed in its current state.
    #[error("filesystem resource is busy")]
    ResourceBusy,
    /// Backing storage has no space left for the operation.
    #[error("filesystem storage is full")]
    StorageFull,
    /// An executable or mapped file prevents the requested mutation.
    #[error("executable file is busy")]
    TextFileBusy,
    /// The operation did not complete before its deadline.
    #[error("filesystem operation timed out")]
    TimedOut,
    /// Creating another hard link would exceed the filesystem limit.
    #[error("filesystem object has too many links")]
    TooManyLinks,
    /// The operation is not implemented by the filesystem stack.
    #[error("filesystem operation is not implemented")]
    Unsupported,
    /// A non-blocking operation cannot make progress without waiting.
    #[error("filesystem operation would block")]
    WouldBlock,
    /// An address, length, or offset cannot be represented by the target.
    #[error("filesystem value cannot be represented")]
    ValueOverflow,
}

/// Result type specialized to [`VfsError`], defaulting to unit success.
pub type VfsResult<T = ()> = Result<T, VfsError>;

pub use ax_sync::{Mutex as NamespaceMutex, RawSpinLock, RawSpinLockGuard};

/// Local, object-safe operation. Borrowed buffers stay live through completion.
/// Legacy providers perform their synchronous operation on the first poll.
pub type VfsFuture<'a, T> =
    core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = VfsResult<T>> + 'a>>;

/// Backend completion includes publication effects even on an I/O error.
/// On cancellation, the next lookup drains native commits before reloading.
pub type NamespaceFuture<'a, T> =
    core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = NamespaceOutcome<T>> + 'a>>;
