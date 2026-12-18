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
    Dir(
        /// Builder for the directory's operations.
        DirMaker,
    ),
    /// A file node.
    File(
        /// Regular-file operations backing this entry.
        Arc<dyn RegularFileOps>,
    ),
    /// A non-regular inode whose I/O is selected by the operating system.
    Special(
        /// Node operations shared with the operating system.
        Arc<dyn NodeOps>,
        /// Open semantics assigned to this special node.
        SpecialNodeKind,
    ),
    /// A symbolic link.
    Symlink(
        /// Target capability backing this symbolic link.
        Arc<dyn SymlinkOps>,
    ),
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
