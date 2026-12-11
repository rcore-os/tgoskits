//! Canonical name claims shared by native writers and composite consumers.

use axfs_ng_vfs::{
    InstalledEntry, NativeDirectoryIdentity, NativeNameLeaseOps, NativeNameLeases,
    NativeNameObservationOps, TerminalSlotError,
};

use super::*;
mod tree;

pub(super) struct NameClaim {
    node: Arc<MemoryNode>,
    name: String,
    identity: Arc<()>,
    expected: Option<DirEntry>,
    _directory: Option<DirectoryObservation>,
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
            if names.attribute_writer || names.claims.contains_key(name) {
                return Err(VfsError::ResourceBusy);
            }
            names.claims.insert(registered_name, identity.clone());
        }
        Ok(Self {
            node,
            name: owned_name,
            identity,
            expected: None,
            _directory: None,
        })
    }
}

impl Drop for NameClaim {
    fn drop(&mut self) {
        let retired = self
            .node
            .inode
            .as_dir()
            .expect("claimed directory")
            .entries
            .lock_irqsave()
            .claims
            .remove_entry(&self.name);
        drop(retired);
    }
}

struct DirectoryObservation(Arc<Inode>);

impl DirectoryObservation {
    fn acquire(inode: Arc<Inode>) -> VfsResult<Self> {
        {
            let mut names = inode.as_dir()?.entries.lock_irqsave();
            if names.retiring {
                return Err(VfsError::NotFound);
            }
            if names.attribute_writer {
                return Err(VfsError::ResourceBusy);
            }
            names.observers += 1;
        }
        Ok(Self(inode))
    }
}

impl Drop for DirectoryObservation {
    fn drop(&mut self) {
        self.0
            .as_dir()
            .expect("observed directory")
            .entries
            .lock_irqsave()
            .observers -= 1;
    }
}

struct NameObservation {
    node: Arc<MemoryNode>,
    name: String,
    expected: Option<DirEntry>,
}

fn matches(names: &DirectoryNames, name: &str, expected: Option<&DirEntry>) -> bool {
    match (names.get(name), expected) {
        (None, None) => true,
        (Some(native), Some(expected)) => native
            .published
            .as_ref()
            .is_some_and(|entry| entry.points_to(expected)),
        _ => false,
    }
}

impl NativeNameObservationOps for NameObservation {
    fn supports_tree(&self) -> bool {
        self.expected.is_none()
    }

    fn owner(&self) -> Option<NativeDirectoryIdentity> {
        Some(
            self.node
                .inode
                .as_dir()
                .expect("observed directory")
                .identity
                .clone(),
        )
    }

    fn reserve(
        &self,
        _: &mut NativeNameLeases,
    ) -> Result<Box<dyn NativeNameLeaseOps>, TerminalSlotError> {
        let mut claim = NameClaim::acquire(self.node.clone(), &self.name)
            .map_err(TerminalSlotError::Rejected)?;
        {
            let names = claim
                .node
                .inode
                .as_dir()
                .map_err(TerminalSlotError::Rejected)?
                .entries
                .lock_irqsave();
            if !matches(&names, &self.name, self.expected.as_ref()) {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        claim.expected = self.expected.clone();
        if let Some(expected) = &self.expected
            && expected.is_dir()
        {
            let node = expected
                .downcast::<MemoryNode>()
                .map_err(TerminalSlotError::Rejected)?;
            claim._directory = Some(
                DirectoryObservation::acquire(node.inode.clone())
                    .map_err(TerminalSlotError::Rejected)?,
            );
        }
        Ok(Box::new(claim))
    }
}

impl NativeNameLeaseOps for NameClaim {
    fn prepare_tree(
        &self,
        spec: axfs_ng_vfs::NativeTreeSpec,
    ) -> Result<Box<dyn axfs_ng_vfs::NativePreparedTreeOps>, TerminalSlotError> {
        tree::prepare(self, spec).map_err(TerminalSlotError::Rejected)
    }

    fn create_regular(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        if self.expected.is_some() {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        let entry = self
            .node
            .create_claimed(self, CreateSpec::Regular, attr)
            .map_err(TerminalSlotError::Rejected)?;
        Ok(InstalledEntry {
            entry,
            status: Ok(()),
        })
    }

    fn replace_whiteout(&self, attr: CreateAttr) -> Result<InstalledEntry, TerminalSlotError> {
        let expected = self
            .expected
            .as_ref()
            .ok_or(TerminalSlotError::Rejected(VfsError::InvalidInput))?;
        let metadata = expected.metadata().map_err(TerminalSlotError::Rejected)?;
        if metadata.node_type != NodeType::CharacterDevice
            || metadata.rdev != axfs_ng_vfs::DeviceId::new(0, 0)
        {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        let entry = self
            .node
            .install_claimed(self, CreateSpec::Regular, attr)
            .map_err(TerminalSlotError::Rejected)?;
        Ok(InstalledEntry {
            entry,
            status: Ok(()),
        })
    }
}

// Only the operation's unlinked preparation is reclaimed, never its publication.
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
    pub(super) fn observe_name(
        &self,
        name: &str,
        expected: Option<&DirEntry>,
    ) -> Result<Option<Box<dyn NativeNameObservationOps>>, TerminalSlotError> {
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
            if names.retiring || !matches(&names, name, expected) {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        Ok(Some(Box::new(NameObservation {
            node: self
                .self_ref
                .upgrade()
                .ok_or(TerminalSlotError::Rejected(VfsError::BadState))?,
            name: name.to_owned(),
            expected: expected.cloned(),
        })))
    }

    pub(super) fn claim(&self, name: &str) -> VfsResult<NameClaim> {
        NameClaim::acquire(self.self_ref.upgrade().ok_or(VfsError::BadState)?, name)
    }

    pub(super) fn create_claimed(
        &self,
        claim: &NameClaim,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        if claim.expected.is_some() {
            return Err(VfsError::InvalidInput);
        }
        self.install_claimed(claim, spec, attr)
    }

    fn install_claimed(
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
            if !matches(&names, &claim.name, claim.expected.as_ref()) {
                return Err(VfsError::AlreadyExists);
            }
        }
        let (entry, native) = self.prepare_link(&claim.name, spec, attr)?;
        let key: FileName = claim.name.as_str().into();
        let retired;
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
            if !matches(&names, &claim.name, claim.expected.as_ref()) {
                return Err(VfsError::AlreadyExists);
            }
            // Missing insertion and expected-whiteout replacement each have
            // one native publication. No fallible step follows this point.
            retired = names.insert(key, native);
        }
        drop(retired);
        Ok(entry)
    }

    pub(super) fn prepare_link(
        &self,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<(DirEntry, InodeRef)> {
        let dir = self.inode.as_dir()?;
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
        let entry = self.new_entry(name, node_type, prepared.inode.clone())?;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let mut native = InodeRef::new(self.fs.clone(), prepared.inode.ino, node_type, cookie);
        if self.fs.ordered_names.is_some() {
            native.published = Some(entry.downgrade());
        }
        Ok((entry, native))
    }
}

pub(super) fn retire_directory(inode: &Inode) -> VfsResult<()> {
    if let NodeContent::Dir(dir) = &inode.content {
        let mut names = dir
            .entries
            .lock_irqsave_nested(TMPFS_NESTED_DIR_ENTRIES_SUBCLASS);
        if !names.claims.is_empty() || names.observers != 0 || names.attribute_writer {
            return Err(VfsError::ResourceBusy);
        }
        if names.len() > 2 {
            return Err(VfsError::DirectoryNotEmpty);
        }
        names.retiring = true;
    }
    Ok(())
}

/// A logical directory-attribute edit, with no raw lock across xattr work.
pub(super) struct AttributeMutation<'a>(&'a Inode);

impl<'a> AttributeMutation<'a> {
    pub(super) fn acquire(inode: &'a Inode) -> VfsResult<Option<Self>> {
        let NodeContent::Dir(dir) = &inode.content else {
            return Ok(None);
        };
        let mut names = dir.entries.lock_irqsave();
        if !names.claims.is_empty() || names.observers != 0 || names.attribute_writer {
            return Err(VfsError::ResourceBusy);
        }
        names.attribute_writer = true;
        Ok(Some(Self(inode)))
    }
}

impl Drop for AttributeMutation<'_> {
    fn drop(&mut self) {
        self.0
            .as_dir()
            .expect("directory attribute writer")
            .entries
            .lock_irqsave()
            .attribute_writer = false;
    }
}
