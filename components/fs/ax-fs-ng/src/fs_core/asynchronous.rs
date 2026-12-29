//! Asynchronous pathname operations share the ordinary walk and VFS admission.
use alloc::vec::Vec;

use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, CreateAttr, CreateSpec, DirEntrySink, DirectoryCursor, Location,
    Metadata, NodePermission, RenameOptions, VfsError, VfsResult, path::Path,
};

use super::{
    FsContext, OpenOptions, PreparedPath, ResolveFlags, WalkIntent, WalkTarget, walk::PathWalk,
};

impl FsContext {
    pub(crate) async fn prepare_async(
        &self,
        path: &Path,
        intent: WalkIntent,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<PreparedPath> {
        let mut resolver = self.link_resolver();
        let check = |dir: &Location| policy.check_access(dir, NodePermission::OTHER_EXEC);
        let prepared = PathWalk::new(self, ResolveFlags::empty(), resolver.as_mut(), &check)?
            .prepare_async(path, intent)
            .await?;
        {
            let domain = prepared.start.mountpoint().domain();
            let read = domain.read_namespace();
            prepared.validate_in(read.access())?;
        }
        Ok(prepared)
    }

    /// Resolves a path and follows the final link.
    pub async fn resolve_async(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_checked_async(path, true, &AllowAllPolicy)
            .await
    }

    /// Resolves a path with an explicit final-link and access policy.
    pub async fn resolve_checked_async(
        &self,
        path: impl AsRef<Path>,
        follow: bool,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let path = path.as_ref();
        if path.as_str().is_empty() {
            let current = self.current_dir();
            let read = current.mountpoint().domain().read_namespace();
            current.validate_namespace_origin_in(read.access())?;
            return Ok(current.clone());
        }
        match self
            .prepare_async(path, WalkIntent::lookup(follow), policy)
            .await?
            .target
        {
            WalkTarget::Existing(location) => Ok(location),
            WalkTarget::Missing { .. } => Err(VfsError::NotFound),
            WalkTarget::Terminal(never) => match never {},
        }
    }

    /// Returns metadata for the resolved object.
    pub async fn metadata_async(&self, path: impl AsRef<Path>) -> VfsResult<Metadata> {
        self.resolve_async(path).await?.metadata_async().await
    }

    /// Reads a directory batch with a backend-supplied continuation.
    pub async fn read_dir_async(
        &self,
        path: impl AsRef<Path>,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        let directory = self.resolve_async(path).await?;
        directory.read_dir_async(cursor, sink).await
    }

    /// Reads through EOF, preserving short successful reads.
    pub async fn read_async(&self, path: impl AsRef<Path>) -> VfsResult<Vec<u8>> {
        let file = OpenOptions::new()
            .read(true)
            .open_async(self, path)
            .await?
            .into_file()?;
        let mut result = Vec::new();
        loop {
            let offset = result.len();
            result
                .try_reserve(ax_io::DEFAULT_BUF_SIZE)
                .map_err(|_| VfsError::NoMemory)?;
            result.resize(offset + ax_io::DEFAULT_BUF_SIZE, 0);
            let count = file
                .read_at_async(&mut result[offset..], offset as u64)
                .await?;
            result.truncate(offset + count);
            if count == 0 {
                return Ok(result);
            }
        }
    }

    /// Creates or truncates the destination and writes the complete buffer.
    pub async fn write_async(
        &self,
        path: impl AsRef<Path>,
        buf: impl AsRef<[u8]>,
    ) -> VfsResult<()> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open_async(self, path)
            .await?
            .into_file()?;
        let mut offset = 0;
        let bytes = buf.as_ref();
        while offset < bytes.len() {
            let count = file.write_at_async(&bytes[offset..], offset as u64).await?;
            if count == 0 || count > bytes.len() - offset {
                return Err(VfsError::Io);
            }
            offset += count;
        }
        Ok(())
    }

    async fn parent_async<'a>(
        &self,
        path: &'a Path,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<(Location, &'a str)> {
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let name = path
            .as_str()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .ok_or(VfsError::InvalidInput)?;
        if matches!(name, "" | "." | "..") {
            return Err(VfsError::ResourceBusy);
        }
        let parent = self
            .resolve_checked_async(path.parent().ok_or(VfsError::InvalidInput)?, true, policy)
            .await?;
        parent.check_is_dir()?;
        Ok((parent, name))
    }

    /// Installs one node, including symbolic links.
    pub async fn create_node_async(
        &self,
        path: impl AsRef<Path>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let path = path.as_ref();
        let (parent, name) = self.parent_async(path, policy).await?;
        if spec != CreateSpec::Directory && path.has_trailing_slash() {
            return Err(VfsError::NotADirectory);
        }
        parent.create_checked_async(name, spec, attr, policy).await
    }

    /// Creates one directory with the requested ownership.
    pub async fn create_dir_async(
        &self,
        path: impl AsRef<Path>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.create_node_async(
            path,
            CreateSpec::Directory,
            CreateAttr::new(mode, uid, gid),
            policy,
        )
        .await
    }

    /// Links an existing object to a new name.
    pub async fn link_async(
        &self,
        source: &Location,
        path: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let (parent, name) = self.parent_async(path.as_ref(), policy).await?;
        parent.link_checked_async(name, source, policy).await
    }

    /// Unlinks a non-directory without following its final link.
    pub async fn remove_file_async(
        &self,
        path: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let path = path.as_ref();
        let (parent, name) = self.parent_async(path, policy).await?;
        parent
            .unlink_checked_async(name, false, path.has_trailing_slash(), policy)
            .await
    }

    /// Removes an empty directory.
    pub async fn remove_dir_async(
        &self,
        path: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let (parent, name) = self.parent_async(path.as_ref(), policy).await?;
        parent.unlink_checked_async(name, true, false, policy).await
    }

    /// Renames a binding, replacing an eligible destination.
    pub async fn rename_async(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let (source, name) = self.parent_async(from.as_ref(), policy).await?;
        let dest = self.parent_async(to.as_ref(), policy).await?;
        source
            .rename_checked_async(name, (&dest.0, dest.1), RenameOptions::REPLACE, policy)
            .await
    }
}
