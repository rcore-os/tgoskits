use alloc::{sync::Arc, vec::Vec};

use axfs_ng_vfs::{MountNamespace, Mountpoint};
use linux_raw_sys::general::CAP_SYS_ADMIN;

use super::{ROOT_USER_NS, UserNamespaceRef};
use crate::{StarryError, StarryResult, task::Cred};

struct MountAuthority {
    owner: UserNamespaceRef,
    inherited: Vec<Arc<Mountpoint>>,
}

/// Clones topology and binds authority before publishing the new FS context.
pub(crate) fn unshare_mount_namespace(
    context: &mut ax_fs_ng::FsContext,
    owner: UserNamespaceRef,
) -> StarryResult<()> {
    let previous = authority(context.mount_namespace());
    let changes_owner = !Arc::ptr_eq(&previous.owner, &owner);
    // Full CL_SLAVE and inherited-mount locking are not implemented yet.
    // Admit only trees without external propagation, atomically with cloning.
    if changes_owner || !previous.inherited.is_empty() {
        context.unshare_private_mount_namespace()?;
    } else {
        context.unshare_mount_namespace()?;
    }
    let inherited = if changes_owner || !previous.inherited.is_empty() {
        // A further same-owner clone remains conservative: all mounts copied
        // from that tree are inherited until precise lock provenance exists.
        context
            .mount_namespace()
            .walk_tree()
            .into_iter()
            .map(|(_, _, mount)| mount)
            .collect()
    } else {
        Vec::new()
    };
    context
        .mount_namespace()
        .extension(|| MountAuthority { owner, inherited });
    Ok(())
}

/// Existing boot namespaces belong to the initial user namespace. All Starry
/// namespace clones install their immutable authority before publication.
pub(crate) fn may_mount(credentials: &Cred, namespace: &MountNamespace) -> StarryResult<()> {
    let authority = authority(namespace);
    if credentials.has_cap_in(&authority.owner, CAP_SYS_ADMIN) {
        Ok(())
    } else {
        Err(StarryError::OperationNotPermitted)
    }
}

fn authority(namespace: &MountNamespace) -> Arc<MountAuthority> {
    namespace.extension(|| MountAuthority {
        owner: ROOT_USER_NS.clone(),
        inherited: Vec::new(),
    })
}

/// New namespace authority cannot detach or loosen inherited mount boundaries.
/// Full cross-user-namespace mount locking is not implemented yet.
pub(crate) fn may_change_mount(
    credentials: &Cred,
    namespace: &MountNamespace,
    mount: &Arc<Mountpoint>,
) -> StarryResult<()> {
    if !namespace.contains_mountpoint(mount) {
        return Err(StarryError::InvalidInput);
    }
    if credentials.has_cap_sys_admin() {
        return Ok(());
    }
    if authority(namespace)
        .inherited
        .iter()
        .any(|inherited| Arc::ptr_eq(inherited, mount))
    {
        return Err(StarryError::OperationNotSupported);
    }
    Ok(())
}
