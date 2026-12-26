use alloc::{boxed::Box, sync::Arc};

use ax_lazyinit::LazyLock;
use axfs_ng_vfs::{
    Filesystem, FilesystemMountPolicy, FilesystemTypeIdentity, MountConfigContext, MountFlags,
    MountParameter, MountRequest, MountVisibility, VfsError, VfsResult,
};

use crate::{
    namespace::{ROOT_USER_NS, UserNamespaceRef},
    task::current_user_task,
};

/// The context authorizes creation. The instance owner governs later reconfiguration.
pub(crate) struct StarryMountContext {
    backend: Box<dyn MountConfigContext>,
    pub(crate) context_owner: UserNamespaceRef,
    instance_owner: UserNamespaceRef,
}

impl StarryMountContext {
    pub(super) fn new(
        backend: Box<dyn MountConfigContext>,
        context_owner: UserNamespaceRef,
        instance_owner: UserNamespaceRef,
    ) -> Self {
        Self {
            backend,
            context_owner,
            instance_owner,
        }
    }

    pub(super) fn initial(backend: Box<dyn MountConfigContext>) -> Self {
        Self::new(backend, ROOT_USER_NS.clone(), ROOT_USER_NS.clone())
    }

    pub(super) fn local(backend: Box<dyn MountConfigContext>) -> Self {
        let owner = current_user_task()
            .as_thread()
            .cred()
            .user_namespace()
            .clone();
        Self::new(backend, owner.clone(), owner)
    }

    pub(crate) fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        self.backend.configure(parameter)
    }

    pub(crate) fn configure_legacy(&mut self, options: &str) -> VfsResult<()> {
        self.backend.configure_legacy(options)
    }

    pub(crate) fn create(self, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = self.backend.create(request)?;
        let installed = filesystem.extension(|| FsAuthority {
            owner: self.instance_owner.clone(),
        });
        if !Arc::ptr_eq(&installed.owner, &self.instance_owner) {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(filesystem)
    }
}

struct FsAuthority {
    owner: UserNamespaceRef,
}

pub(crate) fn filesystem_owner(filesystem: &Filesystem) -> UserNamespaceRef {
    filesystem
        .extension(|| FsAuthority {
            owner: ROOT_USER_NS.clone(),
        })
        .owner
        .clone()
}

pub(crate) fn mounted_filesystem_owner(mount: &axfs_ng_vfs::Mountpoint) -> UserNamespaceRef {
    mount
        .filesystem_extension(|| FsAuthority {
            owner: ROOT_USER_NS.clone(),
        })
        .owner
        .clone()
}

static PROC_TYPE: LazyLock<Arc<FilesystemTypeIdentity>> =
    LazyLock::new(FilesystemTypeIdentity::new);
static SYSFS_TYPE: LazyLock<Arc<FilesystemTypeIdentity>> =
    LazyLock::new(FilesystemTypeIdentity::new);

pub(crate) fn proc_instance(filesystem: Filesystem, owner: UserNamespaceRef) -> Filesystem {
    visible_instance(filesystem, owner, PROC_TYPE.clone())
}

pub(crate) fn sysfs_instance(filesystem: Filesystem) -> Filesystem {
    visible_instance(filesystem, ROOT_USER_NS.clone(), SYSFS_TYPE.clone())
}

fn visible_instance(
    filesystem: Filesystem,
    owner: UserNamespaceRef,
    identity: Arc<FilesystemTypeIdentity>,
) -> Filesystem {
    let filesystem = filesystem
        .with_mount_policy(FilesystemMountPolicy {
            intrinsic_restrictions: MountFlags::NO_EXEC | MountFlags::NO_DEV,
            visibility: MountVisibility::ExistingRoot(identity),
        })
        .expect("new unpublished pseudofs instance");
    filesystem.extension(|| FsAuthority { owner });
    filesystem
}
