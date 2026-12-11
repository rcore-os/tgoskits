use alloc::{borrow::Cow, boxed::Box, string::ToString, sync::Arc};
use core::any::Any;

use axfs_ng_vfs::{
    DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, DirectoryReadState, FileNode,
    FilesystemOps, Metadata, MetadataUpdate, NameKey, NamespaceAccess, NodeOps, NodePermission,
    NodeType, Reference, VfsDomain, VfsError, VfsResult, WeakDirEntry,
    path::{DOT, DOTDOT, ValidatedName},
};
use inherit_methods_macro::inherit_methods;

use super::{DirMaker, NodeOpsMux, SimpleFs, SimpleFsNode};

pub struct StaticEntry<C> {
    pub name: &'static str,
    // Node factory, not an open/data callback. Runs under namespace access.
    pub make: fn(&C, Reference) -> VfsResult<DirEntry>,
}

pub struct StaticDir<C: 'static> {
    node: SimpleFsNode,
    this: WeakDirEntry,
    entries: &'static [StaticEntry<C>],
    context: Arc<C>,
}

impl<C: Send + Sync + 'static> StaticDir<C> {
    pub fn new_maker(
        fs: &Arc<SimpleFs>,
        context: C,
        entries: &'static [StaticEntry<C>],
    ) -> VfsResult<DirMaker> {
        for (i, entry) in entries.iter().enumerate() {
            ValidatedName::parse(entry.name)?;
            if entries[..i].iter().any(|other| entry.name == other.name) {
                return Err(VfsError::AlreadyExists);
            }
        }
        let fs = fs.clone();
        let context = Arc::new(context);
        Ok(Arc::new(move |this| {
            Arc::new(Self {
                node: SimpleFsNode::new(fs.clone(), NodeType::Directory, mode(0o755)),
                this,
                entries,
                context: context.clone(),
            })
        }))
    }
}

#[inherit_methods(from = "self.node")]
impl<C: Send + Sync + 'static> NodeOps for StaticDir<C> {
    fn inode(&self) -> u64;
    fn metadata(&self) -> VfsResult<Metadata>;
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl<C: Send + Sync + 'static> DirNodeOps for StaticDir<C> {
    fn namespace_domain(&self) -> Option<&Arc<VfsDomain>> {
        Some(self.filesystem().domain())
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn axfs_ng_vfs::NamespaceDirMutOps> {
        Err(VfsError::OperationNotPermitted)
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        access.check_domain(self.filesystem().domain())?;
        self.lookup(ValidatedName::parse(key.as_str())?)
    }

    fn lookup(&self, name: ValidatedName<'_>) -> VfsResult<DirEntry> {
        let parent = self.this.upgrade().ok_or(VfsError::NotFound)?;
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.name == name.as_str())
            .ok_or(VfsError::NotFound)?;
        (entry.make)(
            &self.context,
            Reference::new(Some(parent), entry.name.into()),
        )
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        // The positive dentry cache owns the winning entry for each name.
        // Enumerate through it too; do not retain a second parent/child cycle.
        read_entries(
            &self.this,
            self.entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (index as u64 + FIRST_CHILD, Cow::Borrowed(entry.name))),
            cursor,
            sink,
        )
    }

    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        // All continuation information is in the ordinal cookie.
        Ok(Box::new(()))
    }

    fn read_dir_with_state(
        &self,
        _state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.read_dir(cursor, sink)
    }

    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        Ok(DirectoryCursor::new(
            self.entries.len() as u64 + FIRST_CHILD,
        ))
    }
}

pub(super) const FIRST_CHILD: u64 = 2;

/// Entries carry their own sorted cookie, not the index in a live snapshot.
pub(super) fn read_entries<'a>(
    this: &WeakDirEntry,
    entries: impl Iterator<Item = (u64, Cow<'a, str>)>,
    cursor: DirectoryCursor,
    sink: &mut dyn DirEntrySink,
) -> VfsResult<usize> {
    let this = this.upgrade().ok_or(VfsError::NotFound)?;
    let directory = this.as_dir()?;
    let dots = [(0, Cow::Borrowed(DOT)), (1, Cow::Borrowed(DOTDOT))];
    let mut count = 0;
    for (cookie, name) in dots
        .into_iter()
        .chain(entries)
        .filter(|(cookie, _)| *cookie >= cursor.offset())
    {
        let child = match name.as_ref() {
            DOT => this.clone(),
            DOTDOT => this.parent().unwrap_or_else(|| this.clone()),
            other => match directory.lookup(other) {
                Ok(entry) => entry,
                Err(VfsError::NotFound) => continue,
                Err(error) => return Err(error),
            },
        };
        // Inode and type do not require rendering file contents for metadata.
        if !sink.accept(
            name.as_bytes(),
            child.inode(),
            child.node_type(),
            DirectoryCursor::new(cookie + 1),
        ) {
            break;
        }
        count += 1;
    }
    Ok(count)
}

pub(super) fn child_reference(this: &WeakDirEntry, name: &str) -> VfsResult<Reference> {
    let parent = this.upgrade().ok_or(VfsError::NotFound)?;
    Ok(Reference::new(Some(parent), name.to_string()))
}

pub(super) fn make_entry(ops: NodeOpsMux, reference: Reference) -> DirEntry {
    match ops {
        NodeOpsMux::Dir(make) => DirEntry::new_dir(|this| DirNode::new(make(this)), reference),
        NodeOpsMux::File(ops) => DirEntry::new_file(FileNode::new(ops), reference),
        NodeOpsMux::Symlink(ops) => DirEntry::new_symlink(ops, reference),
        NodeOpsMux::Special(ops, kind) => DirEntry::new_special(ops, kind, reference),
    }
}

pub(super) const fn mode(bits: u16) -> NodePermission {
    NodePermission::from_bits_truncate(bits)
}

pub(super) fn set_mode(entry: &DirEntry, bits: u16, owner: (u32, u32)) -> VfsResult<()> {
    entry.update_metadata(MetadataUpdate {
        mode: Some(mode(bits)),
        owner: Some(owner),
        ..Default::default()
    })
}

#[cfg(all(test, axtest))]
mod tests {
    use super::*;

    #[axtest::axtest]
    fn static_directory_rejects_duplicate_names() {
        fn unexpected(_: &(), _: Reference) -> VfsResult<DirEntry> {
            panic!("a rejected directory must not construct its children")
        }
        static DUPLICATE: &[StaticEntry<()>] = &[
            StaticEntry {
                name: "same",
                make: unexpected,
            },
            StaticEntry {
                name: "same",
                make: unexpected,
            },
        ];
        let _fs = SimpleFs::new_with(ax_fs_ng::filesystem_domain(), "test".into(), 0, |fs| {
            assert!(matches!(
                StaticDir::new_maker(&fs, (), DUPLICATE),
                Err(VfsError::AlreadyExists)
            ));
            super::super::SimpleDir::new_maker(fs, Arc::new(super::super::DirSchema::new()))
        });
    }
}
