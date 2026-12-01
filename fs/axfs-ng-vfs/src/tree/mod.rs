//! Declarative filesystem trees with static entries and runtime directory views.

mod file;
mod fs;
mod schema;

use alloc::{boxed::Box, sync::Arc};

pub use file::*;
pub use fs::*;
pub use schema::*;

use crate::{DirNodeOps, NodeOps, RegularFileOps, SpecialNodeKind, SymlinkOps, WeakDirEntry};

/// A callback that builds a `Arc<dyn DirNodeOps>` for a given
/// `WeakDirEntry`.
pub type DirMaker = Arc<dyn Fn(WeakDirEntry) -> Arc<dyn DirNodeOps> + Send + Sync>;

/// A node declared in a directory schema.
#[derive(Clone)]
pub enum NodeOpsMux {
    /// A directory node.
    Dir(DirMaker),
    /// A file node.
    File(Arc<dyn RegularFileOps>),
    /// A non-regular inode whose I/O is selected by the operating system.
    Special(Arc<dyn NodeOps>, SpecialNodeKind),
    /// A symbolic link.
    Symlink(Arc<dyn SymlinkOps>),
}

enum SchemaEntry {
    Static(NodeOpsMux),
    Dynamic(Box<dyn Fn() -> NodeOpsMux + Send + Sync>),
}

impl From<DirMaker> for NodeOpsMux {
    fn from(maker: DirMaker) -> Self {
        Self::Dir(maker)
    }
}

impl<T: RegularFileOps> From<Arc<T>> for NodeOpsMux {
    fn from(ops: Arc<T>) -> Self {
        Self::File(ops)
    }
}

impl From<Arc<SimpleSymlink>> for NodeOpsMux {
    fn from(ops: Arc<SimpleSymlink>) -> Self {
        Self::Symlink(ops)
    }
}
