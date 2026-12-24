use alloc::sync::Arc;

use axfs_ng_vfs::{MountNamespace, MountNamespaceCloneMode, MountOwnerScope, Mountpoint};
use linux_raw_sys::general::CAP_SYS_ADMIN;

use super::{ROOT_USER_NS, UserNamespaceRef};
use crate::{StarryError, StarryResult, task::Cred};

struct MountAuthority {
    owner: UserNamespaceRef,
}

fn owner_scope(owner: &UserNamespaceRef) -> MountOwnerScope {
    MountOwnerScope::new(owner.clone(), !Arc::ptr_eq(owner, &ROOT_USER_NS))
}

/// Clones topology and binds authority before publishing the new FS context.
pub(crate) fn unshare_mount_namespace(
    context: &mut ax_fs_ng::FsContext,
    owner: UserNamespaceRef,
) -> StarryResult<()> {
    let previous = authority(context.mount_namespace())?;
    let mode = if Arc::ptr_eq(&previous.owner, &owner) {
        MountNamespaceCloneMode::Preserve
    } else {
        MountNamespaceCloneMode::SlaveAndLock
    };
    context.unshare_mount_namespace_in(mode, owner_scope(&owner))?;
    context
        .mount_namespace()
        .extension(|| MountAuthority { owner });
    Ok(())
}

/// Existing boot namespaces belong to the initial user namespace. All Starry
/// namespace clones install their immutable authority before publication.
pub(crate) fn may_mount(credentials: &Cred, namespace: &MountNamespace) -> StarryResult<()> {
    let authority = authority(namespace)?;
    if credentials.has_cap_in(&authority.owner, CAP_SYS_ADMIN) {
        Ok(())
    } else {
        Err(StarryError::OperationNotPermitted)
    }
}

fn authority(namespace: &MountNamespace) -> StarryResult<Arc<MountAuthority>> {
    let authority = namespace.extension(|| MountAuthority {
        owner: ROOT_USER_NS.clone(),
    });
    namespace.bind_owner_scope(owner_scope(&authority.owner))?;
    Ok(authority)
}

/// Checks namespace membership; the VFS atomically checks each operation's locks.
pub(crate) fn may_change_mount(
    _credentials: &Cred,
    namespace: &MountNamespace,
    mount: &Arc<Mountpoint>,
) -> StarryResult<()> {
    if namespace.contains_mountpoint(mount) {
        Ok(())
    } else {
        Err(StarryError::InvalidInput)
    }
}
