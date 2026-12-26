use crate::{Location, NodePermission, VfsResult};

/// Filesystem access and mutation authorization supplied by the caller.
pub trait AccessPolicy {
    /// Authorizes access to a resolved node. The mask uses the low three mode bits.
    fn check_access(&self, node: &Location, required: NodePermission) -> VfsResult<()>;

    /// Authorizes removing or replacing a directory entry.
    fn check_sticky_delete(&self, parent: &Location, node: &Location) -> VfsResult<()>;

    /// Authorizes creating another hard link to an existing inode.
    fn check_hard_link(&self, node: &Location) -> VfsResult<()>;

    /// Authorizes moving or linking an object between the selected directories.
    /// Called with the namespace writer held, including for same-directory
    /// operations. Implementations must not resolve names or reenter it.
    fn check_reparent(&self, _source: &Location, _destination: &Location) -> VfsResult<()> {
        Ok(())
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
