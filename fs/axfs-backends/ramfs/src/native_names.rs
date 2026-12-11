//! Canonical directory claims shared by native writers and borrowed consumers.

use axfs_ng_vfs::{
    InstalledEntry, NativeMissingLeaseOps, NativeMissingObservationOps, TerminalSlotError,
};

use super::*;

pub(super) struct NameClaim {
    node: Arc<MemoryNode>,
    name: String,
    identity: Arc<()>,
}

impl NameClaim {
    pub(super) fn acquire(node: Arc<MemoryNode>, name: &str) -> VfsResult<Self> {
        let identity = Arc::new(());
        let owned_name = name.to_owned();
        let registered_name = owned_name.clone();
        {
            let mut names = node.inode.as_dir()?.entries.lock_irqsave();
            if names.retiring {
                return Err(VfsError::NotFound);
            }
            if names.claims.contains_key(name) {
                return Err(VfsError::ResourceBusy);
            }
            names.claims.insert(registered_name, identity.clone());
        }
        Ok(Self {
            node,
            name: owned_name,
            identity,
        })
    }
}

impl Drop for NameClaim {
    fn drop(&mut self) {
        let retired = {
            let mut names = self
                .node
                .inode
                .as_dir()
                .expect("claimed directory")
                .entries
                .lock_irqsave();
            names.claims.remove_entry(&self.name)
        };
        drop(retired);
    }
}

struct MissingObservation {
    node: Arc<MemoryNode>,
    name: String,
}

impl NativeMissingObservationOps for MissingObservation {
    fn reserve(self: Box<Self>) -> Result<Box<dyn NativeMissingLeaseOps>, TerminalSlotError> {
        let claim =
            NameClaim::acquire(self.node, &self.name).map_err(TerminalSlotError::Rejected)?;
        let missing = !claim
            .node
            .inode
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?
            .entries
            .lock_irqsave()
            .contains_key(self.name.as_str());
        if !missing {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(Box::new(claim))
    }
}

impl NativeMissingLeaseOps for NameClaim {
    fn create_regular(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        let entry = self
            .node
            .create_claimed(self, CreateSpec::Regular, attr)
            .map_err(TerminalSlotError::Rejected)?;
        Ok(InstalledEntry {
            entry,
            status: Ok(()),
        })
    }
}

// Releases only an unlinked prepared inode. Namespace publication adds its
// InodeRef before this owner retires, so committed objects are never undone.
struct PreparedInode {
    fs: Arc<MemoryFs>,
    inode: Arc<Inode>,
}

impl Drop for PreparedInode {
    fn drop(&mut self) {
        release_inode(&self.fs, &self.inode, 0);
    }
}

impl MemoryNode {
    pub(super) fn observe_missing(
        &self,
        name: &str,
    ) -> Result<Option<Box<dyn NativeMissingObservationOps>>, TerminalSlotError> {
        if self.fs.ordered_names.is_none() {
            return Ok(None);
        }
        {
            let names = self
                .inode
                .as_dir()
                .map_err(TerminalSlotError::Rejected)?
                .entries
                .lock_irqsave();
            if names.retiring {
                return Err(TerminalSlotError::Reobserve);
            }
            if names.contains_key(name) {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        Ok(Some(Box::new(MissingObservation {
            node: self
                .self_ref
                .upgrade()
                .ok_or(TerminalSlotError::Rejected(VfsError::BadState))?,
            name: name.to_owned(),
        })))
    }

    pub(super) fn claim(&self, name: &str) -> VfsResult<NameClaim> {
        NameClaim::acquire(self.self_ref.upgrade().ok_or(VfsError::BadState)?, name)
    }

    /// Prepares the exact object before taking the native publication lock.
    /// The same name claim is used by ordinary native create and strong create.
    pub(super) fn create_claimed(
        &self,
        claim: &NameClaim,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        if !core::ptr::eq(self, &*claim.node) {
            return Err(VfsError::InvalidInput);
        }
        let dir = self.inode.as_dir()?;
        {
            let names = dir.entries.lock_irqsave();
            if names.contains_key(claim.name.as_str()) {
                return Err(VfsError::AlreadyExists);
            }
        }
        let node_type = spec.node_type();
        let prepared = PreparedInode {
            fs: self.fs.clone(),
            inode: Inode::new(
                &self.fs,
                Some(self.inode.ino),
                spec,
                attr,
                TMPFS_NESTED_DIR_ENTRIES_SUBCLASS,
            )?,
        };
        let inode = &prepared.inode;
        let entry = self.new_entry(&claim.name, node_type, inode.clone())?;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let mut native = InodeRef::new(self.fs.clone(), inode.ino, node_type, cookie);
        // A reader arriving between native installation and VFS publication
        // must receive this same object, not rebuild a competing dentry.
        // Unordered callers still use legacy rename wrappers. Only the
        // ordered publication path preserves this object's binding on move.
        if self.fs.ordered_names.is_some() {
            native.published = Some(entry.downgrade());
        }
        let key: FileName = claim.name.as_str().into();
        {
            let mut names = dir.entries.lock_irqsave();
            if names.retiring
                || !names
                    .claims
                    .get(&claim.name)
                    .is_some_and(|owner| Arc::ptr_eq(owner, &claim.identity))
            {
                return Err(VfsError::BadState);
            }
            if names.contains_key(claim.name.as_str()) {
                return Err(VfsError::AlreadyExists);
            }
            names.insert(key, native);
        }
        // No fallible step follows native installation.
        Ok(entry)
    }
}

/// Deletion checks and retirement share the directory's claim boundary.
pub(super) fn retire_directory(inode: &Inode) -> VfsResult<()> {
    if let NodeContent::Dir(dir) = &inode.content {
        let mut names = dir
            .entries
            .lock_irqsave_nested(TMPFS_NESTED_DIR_ENTRIES_SUBCLASS);
        if !names.claims.is_empty() {
            return Err(VfsError::ResourceBusy);
        }
        if names.len() > 2 {
            return Err(VfsError::DirectoryNotEmpty);
        }
        names.retiring = true;
    }
    Ok(())
}
