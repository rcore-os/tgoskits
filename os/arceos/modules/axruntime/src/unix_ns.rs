use alloc::sync::Arc;

use ax_fs_ng::vfs::{FsContext, OpenOptions, current_fs_context};
use ax_lazyinit::OnceLock;
use ax_net::{
    NetError, NetResult,
    unix::{BindSlot, UnixNamespace},
};
use axfs_ng_vfs::{
    AccessPolicy, CreateAttr, CreateSpec, Location, NodePermission, NodeType, OpenCreateKind,
    VfsError, VfsResult, path::Path,
};

/// A snapshot for one filesystem-backed Unix socket operation.
pub enum UnixPathContext {
    /// Trusted kernel caller using the runtime's internal pathname behavior.
    Kernel(FsContext),
    /// Userspace caller with its filesystem DAC policy and socket creation attributes.
    User {
        fs: FsContext,
        credentials: Arc<dyn AccessPolicy>,
        create_attr: CreateAttr,
    },
}

static PATH_CONTEXT: OnceLock<fn() -> VfsResult<UnixPathContext>> = OnceLock::new();

/// Installs the pathname operation context provider before userspace starts.
///
/// The callback runs in sleepable task context for pathname addresses only and
/// must release filesystem guards before returning. A failed lookup must return
/// an error; the kernel context is reserved for known non-userspace callers.
pub fn configure_unix_pathnames(context: fn() -> VfsResult<UnixPathContext>) {
    PATH_CONTEXT.call_once(|| context);
}

fn path_context() -> VfsResult<UnixPathContext> {
    match PATH_CONTEXT.get() {
        Some(context) => context(),
        None => Ok(UnixPathContext::Kernel(current_fs_context().lock().clone())),
    }
}

pub(crate) struct AxFsUnixNamespace;

impl UnixNamespace for AxFsUnixNamespace {
    fn resolve(&self, path: &str) -> NetResult<Arc<BindSlot>> {
        let context = path_context().map_err(namespace_vfs_error)?;
        let (location, credentials) = match &context {
            UnixPathContext::Kernel(fs) => (fs.resolve(path), None),
            UnixPathContext::User {
                fs, credentials, ..
            } => (
                fs.resolve_checked(path, |dir| check_search(dir, credentials.as_ref())),
                Some(credentials.as_ref()),
            ),
        };
        let location = location.map_err(namespace_vfs_error)?;
        if location.node_type() != NodeType::Socket {
            return Err(NetError::NotASocket);
        }
        if let Some(credentials) = credentials {
            FsContext::check_permission(&location, credentials, NodePermission::OTHER_WRITE)
                .map_err(namespace_vfs_error)?;
        }
        location
            .user_data()
            .get::<BindSlot>()
            .ok_or(NetError::ConnectionRefused)
    }

    fn bind(&self, path: &str) -> NetResult<Arc<BindSlot>> {
        let context = path_context().map_err(namespace_vfs_error)?;
        let location = match context {
            UnixPathContext::Kernel(fs) => OpenOptions::new()
                .write(true)
                .create(true)
                .create_kind(OpenCreateKind::Socket)
                .open(&fs, path)
                .map(|opened| opened.into_location()),
            UnixPathContext::User {
                fs,
                credentials,
                create_attr,
            } => bind_user(&fs, path, credentials.as_ref(), create_attr),
        }
        .map_err(|error| match error {
            VfsError::AlreadyExists => NetError::AddrInUse,
            other => namespace_vfs_error(other),
        })?;

        if location.metadata().map_err(namespace_vfs_error)?.node_type != NodeType::Socket {
            return Err(NetError::NotASocket);
        }
        Ok(location.user_data().get_or_insert_with(Default::default))
    }
}

fn check_search(dir: &Location, credentials: &dyn AccessPolicy) -> VfsResult<()> {
    FsContext::check_permission(dir, credentials, NodePermission::OTHER_EXEC)
}

fn bind_user(
    fs: &FsContext,
    path: &str,
    credentials: &dyn AccessPolicy,
    attr: CreateAttr,
) -> VfsResult<Location> {
    let search = |dir: &Location| check_search(dir, credentials);
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    if matches!(
        path.trim_end_matches('/').rsplit('/').next(),
        Some("" | "." | "..")
    ) {
        // These spellings name directories, not a new directory entry.
        fs.resolve_checked(path, search)?;
        return Err(VfsError::AlreadyExists);
    }
    let (parent, name, _) = fs.resolve_parent_with_search_checked(Path::new(path), search)?;
    match parent.lookup_no_follow(&name) {
        Ok(_) => return Err(VfsError::AlreadyExists),
        Err(VfsError::NotFound) if !path.ends_with('/') => {}
        Err(error) => return Err(error),
    }

    // Every create attempt is authorized against this same parent, including
    // when another caller races to create or remove the final name. The final
    // component is never followed, and the backend create is exclusive.
    FsContext::check_permission(&parent, credentials, NodePermission::OTHER_WRITE)?;
    parent.create(&name, CreateSpec::Socket, attr)
}

fn namespace_vfs_error(error: axfs_ng_vfs::VfsError) -> ax_net::NetError {
    use ax_net::NetError;

    match error {
        VfsError::AlreadyExists => NetError::AlreadyExists,
        VfsError::BadAddress => NetError::BadAddress,
        VfsError::BadFileDescriptor => NetError::BadFileDescriptor,
        VfsError::BadState => NetError::BadState,
        VfsError::CrossesDevices => NetError::CrossesDevices,
        // Unix socket path operations cannot expose the filesystem-only
        // categories through `NetError`; degrade only at this namespace edge.
        VfsError::DataMissing => NetError::InvalidData,
        VfsError::DirectoryNotEmpty => NetError::DirectoryNotEmpty,
        VfsError::FilesystemCorrupted => NetError::InvalidData,
        VfsError::FilesystemLoop => NetError::FilesystemLoop,
        VfsError::FileTooLarge => NetError::FileTooLarge,
        VfsError::InvalidData => NetError::InvalidData,
        VfsError::InvalidInput => NetError::InvalidInput,
        VfsError::Interrupted => NetError::Interrupted,
        VfsError::Io => NetError::BackendIo,
        VfsError::IsADirectory => NetError::IsADirectory,
        VfsError::NameTooLong => NetError::NameTooLong,
        VfsError::NoMemory => NetError::NoMemory,
        VfsError::NoSuchDevice => NetError::NoSuchDevice,
        VfsError::NoSuchDeviceOrAddress => NetError::NoSuchDeviceOrAddress,
        VfsError::NotABlockDevice => NetError::InvalidInput,
        VfsError::NotADirectory => NetError::NotADirectory,
        VfsError::NotATty => NetError::NotATty,
        VfsError::NotFound => NetError::NotFound,
        VfsError::OperationNotPermitted => NetError::OperationNotPermitted,
        VfsError::OperationNotSupported => NetError::OperationNotSupported,
        VfsError::PermissionDenied => NetError::PermissionDenied,
        VfsError::QuotaExceeded => NetError::StorageFull,
        VfsError::ReadOnlyFilesystem => NetError::ReadOnlyFilesystem,
        VfsError::ResourceBusy => NetError::ResourceBusy,
        VfsError::StorageFull => NetError::StorageFull,
        VfsError::TextFileBusy => NetError::ResourceBusy,
        VfsError::TimedOut => NetError::TimedOut,
        // Unix socket path operations never surface the deadline flavor
        // (DRM-only); fold it into the plain timeout at this edge.
        VfsError::TooManyLinks => NetError::OperationNotSupported,
        VfsError::Unsupported => NetError::Unsupported,
        VfsError::ValueOverflow => NetError::InvalidInput,
        VfsError::WouldBlock => NetError::WouldBlock,
    }
}
