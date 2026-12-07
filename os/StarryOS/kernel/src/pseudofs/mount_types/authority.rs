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

/// Adapter policy captured at context creation, independently of later callers.
struct FsMountPolicy {
    context_owner: UserNamespaceRef,
    instance_owner: UserNamespaceRef,
}

struct StarryMountConfig {
    backend: Box<dyn MountConfigContext>,
    policy: FsMountPolicy,
}

impl MountConfigContext for StarryMountConfig {
    fn metadata(&self) -> Option<&(dyn core::any::Any + Send + Sync)> {
        Some(&self.policy)
    }

    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        self.backend.configure(parameter)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = self.backend.create(request)?;
        let installed = filesystem.extension(|| FsAuthority {
            owner: self.policy.instance_owner.clone(),
        });
        if !Arc::ptr_eq(&installed.owner, &self.policy.instance_owner) {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(filesystem)
    }
}

pub(crate) fn wrap_context(
    backend: Box<dyn MountConfigContext>,
    context_owner: UserNamespaceRef,
    instance_owner: UserNamespaceRef,
) -> Box<dyn MountConfigContext> {
    Box::new(StarryMountConfig {
        backend,
        policy: FsMountPolicy {
            context_owner,
            instance_owner,
        },
    })
}

pub(crate) fn local_context(
    backend: Box<dyn MountConfigContext>,
) -> VfsResult<Box<dyn MountConfigContext>> {
    let owner = current_user_task()
        .as_thread()
        .cred()
        .user_namespace()
        .clone();
    Ok(wrap_context(backend, owner.clone(), owner))
}

pub(crate) fn context_owner(backend: &dyn MountConfigContext) -> UserNamespaceRef {
    backend
        .metadata()
        .and_then(|metadata| metadata.downcast_ref::<FsMountPolicy>())
        .map_or_else(
            || ROOT_USER_NS.clone(),
            |policy| policy.context_owner.clone(),
        )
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
