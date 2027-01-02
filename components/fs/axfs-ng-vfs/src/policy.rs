use crate::{
    CreateSpec, Location, Metadata, NodePermission, NodeType, OpenAccess, RenameOptions, VfsResult,
};

/// Filesystem access and mutation authorization supplied by the caller.
pub trait AccessPolicy {
    /// Returns a replacement mode if a content write must clear set-id bits.
    fn mode_after_content_modification(&self, metadata: &Metadata) -> Option<NodePermission> {
        default_cleared_setid_mode(metadata)
    }

    /// Authorizes access to a resolved node. The mask uses the low three mode bits.
    fn check_access(&self, node: &Location, required: NodePermission) -> VfsResult<()>;

    /// Authorizes opening a resolved node before acquiring write leases or
    /// truncating. `truncate` is true only when this open will actually
    /// truncate an existing regular file (cleared when `O_CREAT` created a new
    /// file, and false for non-regular files). This flag describes only
    /// truncation performed by this open itself; it does not replace
    /// per-description truncation rights retained for later `ftruncate` calls.
    ///
    /// Not called for path-only (`O_PATH`) handles. Invoked outside namespace
    /// guards so implementations may inspect the namespace safely.
    ///
    /// For existing nodes this runs after DAC checks. For files newly created
    /// via `O_CREAT`, it runs after the directory entry is published (without
    /// a DAC check on the new inode's mode bits), so rejecting the open leaves
    /// the newly created entry in place.
    fn check_open(&self, _node: &Location, _access: OpenAccess, _truncate: bool) -> VfsResult<()> {
        Ok(())
    }

    /// Authorizes creating a new entry of the given kind in `parent`. Called
    /// with the namespace writer held, after DAC write admission and before
    /// installing the directory entry. Implementations must not resolve names
    /// or reenter the namespace gate.
    fn check_create(&self, _parent: &Location, _spec: CreateSpec<'_>) -> VfsResult<()> {
        Ok(())
    }

    /// Authorizes removing or replacing a directory entry.
    fn check_sticky_delete(&self, parent: &Location, node: &Location) -> VfsResult<()>;

    /// Authorizes creating another hard link to an existing inode.
    fn check_hard_link(&self, node: &Location) -> VfsResult<()>;

    /// Authorizes linking `source` into `destination_dir`. Callers that need
    /// the source parent directory may inspect `source.parent()`, which is
    /// `None` for parentless anonymous or root objects. Called with the
    /// namespace writer held, including for same-directory links.
    /// Implementations must not resolve names or reenter the namespace gate.
    fn check_link(&self, _source: &Location, _destination_dir: &Location) -> VfsResult<()> {
        Ok(())
    }

    /// Authorizes renaming or exchanging `source` in `source_dir` with the
    /// optional `target` in `target_dir` under `options`. Called with the
    /// namespace writer held, including for same-directory operations.
    /// Implementations must not resolve names or reenter the namespace gate.
    fn check_rename(
        &self,
        _source_dir: &Location,
        _source: &Location,
        _target_dir: &Location,
        _target: Option<&Location>,
        _options: RenameOptions,
    ) -> VfsResult<()> {
        Ok(())
    }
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
