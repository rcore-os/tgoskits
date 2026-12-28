use crate::{Location, Metadata, NodePermission, NodeType, VfsResult};

/// Filesystem access and mutation authorization supplied by the caller.
pub trait AccessPolicy {
    /// Returns a replacement mode if a content write must clear set-id bits.
    fn mode_after_content_modification(&self, metadata: &Metadata) -> Option<NodePermission> {
        default_cleared_setid_mode(metadata)
    }

    /// Authorizes access to a resolved node. The mask uses the low three mode bits.
    fn check_access(&self, node: &Location, required: NodePermission) -> VfsResult<()>;

    /// Authorizes removing or replacing a directory entry.
    fn check_sticky_delete(&self, parent: &Location, node: &Location) -> VfsResult<()>;

    /// Authorizes creating another hard link to an existing inode.
    fn check_hard_link(&self, node: &Location) -> VfsResult<()>;
}

fn default_cleared_setid_mode(metadata: &Metadata) -> Option<NodePermission> {
    if metadata.node_type != NodeType::RegularFile {
        return None;
    }
    let mut mode = metadata.mode - NodePermission::SET_UID;
    if mode.contains(NodePermission::GROUP_EXEC) {
        mode.remove(NodePermission::SET_GID);
    }
    (mode.bits() != metadata.mode.bits()).then_some(mode)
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
