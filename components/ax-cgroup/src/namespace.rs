use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::CgroupNode;

static NEXT_NAMESPACE_ID: AtomicU64 = AtomicU64::new(1);

/// A cgroup hierarchy view rooted at a stable cgroup node.
pub struct CgroupNamespace {
    id: u64,
    root: Arc<CgroupNode>,
}

impl CgroupNamespace {
    /// Create a namespace rooted at the caller's current membership.
    pub fn new(root: Arc<CgroupNode>) -> Self {
        Self {
            id: NEXT_NAMESPACE_ID.fetch_add(1, Ordering::Relaxed),
            root,
        }
    }

    /// Return the namespace inode identity.
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Retains the namespace root identity even after its directory is removed.
    pub fn root(&self) -> Arc<CgroupNode> {
        Arc::clone(&self.root)
    }
}
