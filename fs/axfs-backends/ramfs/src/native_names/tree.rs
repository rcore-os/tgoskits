//! Private RAMFS directory-chain preparation with a single native root commit.

use axfs_ng_vfs::{
    NativePreparedTreeOps, NativeTreeEntries, NativeTreePublication, NativeTreeSpec,
};

use super::*;

struct PreparedTree {
    parent: Arc<MemoryNode>,
    name: String,
    identity: Arc<()>,
    key: Option<FileName>,
    parent_key: Option<FileName>,
    parent_binding: Option<Arc<()>>,
    root_ref: Option<InodeRef>,
    inodes: Vec<Arc<Inode>>,
    directories: Vec<DirEntry>,
    leaf: Option<DirEntry>,
    entries: Option<NativeTreeEntries>,
    published: bool,
}

pub(super) fn prepare(
    claim: &NameClaim,
    spec: NativeTreeSpec,
) -> VfsResult<Box<dyn NativePreparedTreeOps>> {
    if claim.expected.is_some()
        || spec.directories.is_empty()
        || spec.directories[0].name != claim.name
    {
        return Err(VfsError::InvalidInput);
    }
    for directory in &spec.directories {
        axfs_ng_vfs::path::ValidatedName::parse(&directory.name)?;
    }
    axfs_ng_vfs::path::ValidatedName::parse(&spec.leaf_name)?;
    {
        let names = claim.node.inode.as_dir()?.entries.lock_irqsave();
        if !matches(&names, &claim.name, None) {
            return Err(VfsError::AlreadyExists);
        }
    }
    let mut tree = PreparedTree {
        parent: claim.node.clone(),
        name: claim.name.clone(),
        identity: claim.identity.clone(),
        key: Some(claim.name.as_str().into()),
        parent_key: Some("..".into()),
        parent_binding: Some(Arc::new(())),
        root_ref: None,
        inodes: Vec::new(),
        directories: Vec::new(),
        leaf: None,
        entries: None,
        published: false,
    };
    let mut parent = claim.node.clone();
    for (index, directory) in spec.directories.into_iter().enumerate() {
        let inode = if index == 0 {
            // The visible parent's link count is untouched until publication.
            Inode::new_unlinked_directory(&parent.fs, directory.attr)?
        } else {
            Inode::new(
                &parent.fs,
                Some(parent.inode.ino),
                CreateSpec::Directory,
                directory.attr,
                TMPFS_NESTED_DIR_ENTRIES_SUBCLASS,
            )?
        };
        tree.inodes.push(inode.clone());
        {
            let mut metadata = inode.metadata.lock_irqsave();
            metadata.atime = directory.atime;
            metadata.mtime = directory.mtime;
        }
        for (name, value) in directory.xattrs {
            inode.set_xattr(&name, &value, XattrSetMode::Upsert)?;
        }
        let entry = parent.new_entry(&directory.name, NodeType::Directory, inode.clone())?;
        let cookie = parent
            .inode
            .as_dir()?
            .next_cookie
            .fetch_add(1, AtomicOrdering::Relaxed);
        let mut native = InodeRef::new(parent.fs.clone(), inode.ino, NodeType::Directory, cookie);
        native.published = Some(entry.downgrade());
        if index == 0 {
            tree.root_ref = Some(native);
        } else {
            let key = directory.name.as_str().into();
            let retired = parent
                .inode
                .as_dir()?
                .entries
                .lock_irqsave()
                .insert(key, native);
            drop(retired);
        }
        tree.directories.push(entry.clone());
        parent = entry.downcast::<MemoryNode>()?;
    }
    let inode = Inode::new(&parent.fs, None, CreateSpec::Regular, spec.leaf_attr, 0)?;
    tree.inodes.push(inode.clone());
    let leaf = parent.new_entry(&spec.leaf_name, NodeType::RegularFile, inode.clone())?;
    tree.leaf = Some(leaf.clone());
    let cookie = parent
        .inode
        .as_dir()?
        .next_cookie
        .fetch_add(1, AtomicOrdering::Relaxed);
    let mut native = InodeRef::new(parent.fs.clone(), inode.ino, NodeType::RegularFile, cookie);
    native.published = Some(leaf.downgrade());
    let key = spec.leaf_name.as_str().into();
    let retired = parent
        .inode
        .as_dir()?
        .entries
        .lock_irqsave()
        .insert(key, native);
    drop(retired);
    tree.entries = Some(NativeTreeEntries {
        directories: core::mem::take(&mut tree.directories),
        leaf: tree.leaf.take().expect("prepared regular leaf"),
    });
    Ok(Box::new(tree))
}

impl NativePreparedTreeOps for PreparedTree {
    fn entries(&self) -> &NativeTreeEntries {
        self.entries.as_ref().expect("complete unpublished tree")
    }

    fn publish(&mut self) -> Result<NativeTreePublication, TerminalSlotError> {
        if self.published {
            return Err(TerminalSlotError::Rejected(VfsError::InvalidInput));
        }
        let retired;
        let parent_retired;
        {
            let mut names = self
                .parent
                .inode
                .as_dir()
                .map_err(TerminalSlotError::Rejected)?
                .entries
                .lock_irqsave();
            if names.retiring
                || !names
                    .claims
                    .get(&self.name)
                    .is_some_and(|owner| Arc::ptr_eq(owner, &self.identity))
            {
                return Err(TerminalSlotError::Rejected(VfsError::BadState));
            }
            if !matches(&names, &self.name, None) {
                return Err(TerminalSlotError::Rejected(VfsError::AlreadyExists));
            }
            let root = &self.inodes[0];
            // Only bounded native bookkeeping occurs here: no callback,
            // backend allocation, fallible work or final inode destructor.
            let binding = self
                .parent_binding
                .take()
                .expect("unpublished parent binding");
            // The claim pins this canonical parent. Charge its prepared
            // reference only now, without allocating a binding under names.
            self.parent.inode.metadata.lock_irqsave().nlink += 1;
            let parent = InodeRef {
                fs: self.parent.fs.clone(),
                ino: self.parent.inode.ino,
                node_type: NodeType::Directory,
                cookie: 2,
                published: None,
                binding,
            };
            parent_retired = root
                .as_dir()
                .expect("prepared root directory")
                .entries
                .lock_irqsave_nested(TMPFS_NESTED_DIR_ENTRIES_SUBCLASS)
                .insert(
                    self.parent_key.take().expect("unpublished parent key"),
                    parent,
                );
            debug_assert!(parent_retired.is_none());
            retired = names.insert(
                self.key.take().expect("unpublished root key"),
                self.root_ref.take().expect("prepared root reference"),
            );
            self.published = true;
        }
        drop(parent_retired);
        drop(retired);
        Ok(NativeTreePublication {
            entries: self.entries.take().expect("prepared exact entries"),
            status: Ok(()),
        })
    }
}

impl Drop for PreparedTree {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        // These are only our unreachable objects. Never remove an enclosing
        // namespace name, and never clear a tree after its root was published.
        for inode in self.inodes.iter().rev() {
            MemoryNode::clear_dir_entries(inode);
        }
        drop(self.root_ref.take());
        drop(self.entries.take());
        drop(self.leaf.take());
        self.directories.clear();
        while let Some(inode) = self.inodes.pop() {
            release_inode(&self.parent.fs, &inode, 0);
        }
    }
}
