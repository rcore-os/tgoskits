use alloc::{
    borrow::{Cow, ToOwned},
    boxed::Box,
    collections::btree_map::BTreeMap,
    string::String,
    sync::Arc,
};
use core::any::Any;

use inherit_methods_macro::inherit_methods;

use super::{DirMaker, NodeOpsMux, SchemaEntry, SimpleFs, SimpleFsNode};
use crate::{
    DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, FileNode, FilesystemOps,
    Metadata, MetadataUpdate, NameKey, NamespaceAccess, NodeOps, NodePermission, NodeType,
    Reference, VfsDomain, VfsError, VfsResult, WeakDirEntry,
    path::{DOT, DOTDOT, ValidatedName},
};

/// Operations for a simple directory.
pub trait SimpleDirOps: Send + Sync + 'static {
    /// Get the names of all children in the directory.
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a>;
    /// Looks up a child without resolving another pathname or opening it.
    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux>;

    /// Stages a business owner outside the namespace guard. Do not publish
    /// a pathname change here; a missing owner can be reported by lookup.
    fn prepare_namespace_lookup(&self, _name: &str) -> VfsResult<()> {
        Ok(())
    }

    /// Reads the selected owner without preparing or acquiring another guard.
    /// The default factory must be safe to call under the namespace guard.
    fn lookup_child_in(&self, _access: NamespaceAccess<'_>, name: &str) -> VfsResult<NodeOpsMux> {
        self.lookup_child(name)
    }

    /// Validates an ephemeral result's binding without running its factory.
    fn revalidate_child_in(
        &self,
        _access: NamespaceAccess<'_>,
        _name: &str,
        _expected: &DirEntry,
    ) -> VfsResult<bool> {
        Err(VfsError::OperationNotSupported)
    }

    /// Check if the directory is cacheable.
    ///
    /// See [`DirNodeOps::is_cacheable`].
    fn is_cacheable(&self) -> bool {
        true
    }

    /// Check whether one child has a stable directory entry.
    fn is_cacheable_child(&self, _name: &str) -> bool {
        self.is_cacheable()
    }

    /// Combines two directories into one.
    fn chain<N: SimpleDirOps>(self, other: N) -> ChainedDirOps<Self, N>
    where
        Self: Sized,
    {
        ChainedDirOps(self, other)
    }
}

impl SimpleDirOps for DirSchema {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(self.map.keys().map(|s| s.as_str().into()))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        self.map
            .get(name)
            .map(|ty| match ty {
                SchemaEntry::Static(ops) => ops.clone(),
                SchemaEntry::Dynamic(maker) => maker(),
            })
            .ok_or(VfsError::NotFound)
    }

    fn revalidate_child_in(
        &self,
        _access: NamespaceAccess<'_>,
        name: &str,
        _expected: &DirEntry,
    ) -> VfsResult<bool> {
        // The schema is immutable. Even a per-open factory owns this fixed
        // binding for the lifetime of the directory; do not run it again.
        Ok(self.map.contains_key(name))
    }

    fn is_cacheable(&self) -> bool {
        self.cacheable
    }
}

/// A mapping of directory names to entries.
pub struct DirSchema {
    map: BTreeMap<String, SchemaEntry>,
    cacheable: bool,
}

impl DirSchema {
    /// Create a new empty directory mapping.
    pub fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            cacheable: true,
        }
    }

    /// Set whether the directory is cacheable.
    pub fn set_cacheable(&mut self, cacheable: bool) {
        self.cacheable = cacheable;
    }

    /// Returns whether this immutable schema defines the name.
    pub fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// Add a new entry to the directory mapping.
    pub fn add(&mut self, name: impl Into<String>, ops: impl Into<NodeOpsMux>) {
        self.map
            .insert(name.into(), SchemaEntry::Static(ops.into()));
    }

    /// Add a new entry to the directory mapping, created on demand.
    pub fn add_dynamic(
        &mut self,
        name: impl Into<String>,
        maker: impl Fn() -> NodeOpsMux + Send + Sync + 'static,
    ) {
        self.map
            .insert(name.into(), SchemaEntry::Dynamic(Box::new(maker)));
    }
}

impl Default for DirSchema {
    fn default() -> Self {
        Self::new()
    }
}

/// Directory created by [`SimpleDirOps::chain`].
pub struct ChainedDirOps<A, B>(A, B);

impl<A: SimpleDirOps, B: SimpleDirOps> SimpleDirOps for ChainedDirOps<A, B> {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(self.0.child_names().chain(self.1.child_names()))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        match self.0.lookup_child(name) {
            Ok(ops) => Ok(ops),
            Err(VfsError::NotFound) => self.1.lookup_child(name),
            Err(e) => Err(e),
        }
    }

    fn prepare_namespace_lookup(&self, name: &str) -> VfsResult<()> {
        self.0.prepare_namespace_lookup(name)?;
        self.1.prepare_namespace_lookup(name)
    }

    fn lookup_child_in(&self, access: NamespaceAccess<'_>, name: &str) -> VfsResult<NodeOpsMux> {
        match self.0.lookup_child_in(access, name) {
            Err(VfsError::NotFound) => self.1.lookup_child_in(access, name),
            result => result,
        }
    }

    fn is_cacheable(&self) -> bool {
        // TODO: If one of the ops is not cacheable while the other is, the
        // behavior is undefined.
        self.0.is_cacheable() && self.1.is_cacheable()
    }
}

/// Simple directory.
pub struct SimpleDir<O> {
    node: SimpleFsNode,
    this: WeakDirEntry,
    ops: Arc<O>,
}

impl<O: SimpleDirOps> SimpleDir<O> {
    fn new(node: SimpleFsNode, ops: Arc<O>, this: WeakDirEntry) -> Arc<Self> {
        Arc::new(Self { node, this, ops })
    }

    fn entry_for_child(&self, name: &str, ops: NodeOpsMux) -> DirEntry {
        let reference = Reference::new(self.this.upgrade(), name.to_owned());
        match ops {
            NodeOpsMux::Dir(maker) => {
                DirEntry::new_dir(|this| DirNode::new(maker(this)), reference)
            }
            NodeOpsMux::Symlink(ops) => DirEntry::new_symlink(ops, reference),
            NodeOpsMux::File(ops) => DirEntry::new_file(FileNode::new(ops), reference),
            NodeOpsMux::Special(ops, kind) => DirEntry::new_special(ops, kind, reference),
        }
    }

    pub fn operations(&self) -> &O {
        &self.ops
    }

    /// Create a [`DirMaker`] from given directory operations.
    pub fn new_maker(fs: Arc<SimpleFs>, ops: Arc<O>) -> DirMaker {
        Arc::new(move |this| {
            SimpleDir::new(
                SimpleFsNode::new(
                    fs.clone(),
                    NodeType::Directory,
                    NodePermission::from_bits_truncate(0o755),
                ),
                ops.clone(),
                this,
            )
        })
    }
}

#[inherit_methods(from = "self.node")]
impl<O: SimpleDirOps> NodeOps for SimpleDir<O> {
    fn inode(&self) -> u64;

    fn metadata(&self) -> VfsResult<Metadata>;

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl<O: SimpleDirOps> DirNodeOps for SimpleDir<O> {
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let children = [DOT, DOTDOT]
            .into_iter()
            .map(Cow::Borrowed)
            .chain(self.ops.child_names());

        let this_entry = self.this.upgrade().ok_or(VfsError::NotFound)?;
        let this_dir = this_entry.as_dir()?;

        let mut count = 0;
        for (i, name) in children.enumerate().skip(cursor.offset() as usize) {
            let metadata = match name.as_ref() {
                DOT => this_entry.metadata(),
                DOTDOT => this_entry
                    .parent()
                    .map_or_else(|| this_entry.metadata(), |parent| parent.metadata()),
                other => {
                    let entry = this_dir.lookup(other)?;
                    entry.metadata()
                }
            }?;
            if !sink.accept(
                name.as_bytes(),
                metadata.inode,
                metadata.node_type,
                DirectoryCursor::new(i as u64 + 1),
            ) {
                break;
            }
            count += 1;
        }

        Ok(count)
    }

    fn namespace_domain(&self) -> Option<&Arc<VfsDomain>> {
        Some(self.filesystem().domain())
    }

    fn prepare_namespace_lookup(&self, name: ValidatedName<'_>) -> VfsResult<()> {
        self.ops.prepare_namespace_lookup(name.as_str())
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn crate::NamespaceDirMutOps> {
        Err(VfsError::OperationNotPermitted)
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        access.check_domain(self.filesystem().domain())?;
        let name = key.as_str();
        let ops = self.ops.lookup_child_in(access, name)?;
        Ok(self.entry_for_child(name, ops))
    }

    fn revalidate_child_in(
        &self,
        access: NamespaceAccess<'_>,
        key: &NameKey,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        access.check_domain(self.filesystem().domain())?;
        self.ops.revalidate_child_in(access, key.as_str(), expected)
    }

    fn lookup(&self, name: ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        let ops = self.ops.lookup_child(name)?;
        Ok(self.entry_for_child(name, ops))
    }

    fn is_cacheable(&self) -> bool {
        self.ops.is_cacheable()
    }

    fn is_cacheable_child(&self, name: &str) -> bool {
        self.ops.is_cacheable_child(name)
    }
}
