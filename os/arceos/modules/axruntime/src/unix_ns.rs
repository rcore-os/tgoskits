use ax_fs_ng::vfs::{FsContext, OpenOptions, current_fs_context};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{VfsError, VfsResult};

struct UnixPathHooks {
    snapshot: fn() -> FsContext,
    bind_options: fn(&mut OpenOptions) -> VfsResult<()>,
}

static PATH_HOOKS: OnceLock<UnixPathHooks> = OnceLock::new();

/// Installs the OS pathname context and socket creation policy before userspace
/// starts. The snapshot callback must return without a live filesystem guard.
/// The creation callback also runs for kernel sockets and may leave defaults
/// in place for callers with no user credentials.
pub fn configure_unix_pathnames(
    snapshot: fn() -> FsContext,
    bind_options: fn(&mut OpenOptions) -> VfsResult<()>,
) {
    PATH_HOOKS.call_once(|| UnixPathHooks {
        snapshot,
        bind_options,
    });
}

fn fs_snapshot() -> FsContext {
    match PATH_HOOKS.get() {
        Some(hooks) => (hooks.snapshot)(),
        None => current_fs_context().lock().clone(),
    }
}

pub(crate) struct AxFsUnixNamespace;

impl ax_net::unix::UnixNamespace for AxFsUnixNamespace {
    fn resolve(&self, path: &str) -> ax_net::NetResult<alloc::sync::Arc<ax_net::unix::BindSlot>> {
        use axfs_ng_vfs::NodeType;

        let loc = fs_snapshot().resolve(path).map_err(namespace_vfs_error)?;
        if loc.metadata().map_err(namespace_vfs_error)?.node_type != NodeType::Socket {
            return Err(ax_net::NetError::NotASocket);
        }
        loc.user_data()
            .get::<ax_net::unix::BindSlot>()
            .ok_or(ax_net::NetError::ConnectionRefused)
    }

    fn bind(&self, path: &str) -> ax_net::NetResult<alloc::sync::Arc<ax_net::unix::BindSlot>> {
        use axfs_ng_vfs::{NodeType, OpenCreateKind};

        let mut options = OpenOptions::new();
        options
            .write(true)
            .create(true)
            .create_kind(OpenCreateKind::Socket);
        if let Some(hooks) = PATH_HOOKS.get() {
            (hooks.bind_options)(&mut options).map_err(namespace_vfs_error)?;
        }
        let loc = options
            .open(&fs_snapshot(), path)
            .map_err(|error| match error {
                VfsError::AlreadyExists => ax_net::NetError::AddrInUse,
                other => namespace_vfs_error(other),
            })?
            .into_location();

        if loc.metadata().map_err(namespace_vfs_error)?.node_type != NodeType::Socket {
            return Err(ax_net::NetError::NotASocket);
        }

        Ok(loc.user_data().get_or_insert_with(Default::default))
    }

    fn unbind(&self, path: &str) -> ax_net::NetResult<()> {
        use axfs_ng_vfs::AllowAllPolicy;

        fs_snapshot()
            .remove_file(path, &AllowAllPolicy)
            .map_err(namespace_vfs_error)
    }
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
