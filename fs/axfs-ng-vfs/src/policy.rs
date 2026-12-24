use crate::{Location, Metadata, NodePermission, NodeType, VfsResult};

/// Default set-id stripping rule for callers without Unix capability/group context.
///
/// Clears `S_ISUID`, and clears `S_ISGID` when `S_IXGRP` is set, on regular files.
fn default_cleared_setid_mode(metadata: &Metadata) -> Option<NodePermission> {
    if metadata.node_type != NodeType::RegularFile {
        return None;
    }
    let mut updated = metadata.mode;
    updated.remove(NodePermission::SET_UID);
    if updated.contains(NodePermission::GROUP_EXEC) {
        updated.remove(NodePermission::SET_GID);
    }
    (updated.bits() != metadata.mode.bits()).then_some(updated)
}

/// Filesystem access and mutation authorization supplied by the caller.
pub trait AccessPolicy {
    /// Authorizes access to a resolved node. The mask uses the low three mode bits.
    fn check_access(&self, node: &Location, required: NodePermission) -> VfsResult<()>;

    /// Authorizes removing or replacing a directory entry.
    fn check_sticky_delete(&self, parent: &Location, node: &Location) -> VfsResult<()>;

    /// Authorizes creating another hard link to an existing inode.
    fn check_hard_link(&self, node: &Location) -> VfsResult<()>;

    /// Computes the mode update required when modifying file contents for an
    /// inode whose authoritative metadata snapshot is `metadata`.
    ///
    /// Returns `Some(new_mode)` when set-user-ID or set-group-ID bits must be
    /// cleared, or `None` when the existing mode bits are preserved.
    fn mode_after_content_modification(&self, metadata: &Metadata) -> Option<NodePermission> {
        default_cleared_setid_mode(metadata)
    }
}

/// Access policy for trusted callers such as the initial root filesystem loader.
pub struct AllowAllPolicy;

impl AccessPolicy for AllowAllPolicy {
    fn check_access(&self, _node: &Location, _required: NodePermission) -> VfsResult<()> {
        Ok(())
    }

    fn check_sticky_delete(&self, _parent: &Location, _node: &Location) -> VfsResult<()> {
        Ok(())
    }

    fn check_hard_link(&self, _node: &Location) -> VfsResult<()> {
        Ok(())
    }
}
