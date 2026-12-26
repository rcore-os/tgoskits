#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::*;

/// In-memory extent-tree node representation.
#[derive(Clone)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum ExtentNode {
    /// Leaf node with `eh_depth == 0` followed by `Ext4Extent` entries.
    Leaf {
        /// On-disk extent-tree header for this node.
        header: Ext4ExtentHeader,
        /// Leaf extents in ascending logical-block order.
        entries: Vec<Ext4Extent>,
    },
    /// Internal node with `eh_depth > 0` followed by `Ext4ExtentIdx` entries.
    Index {
        /// On-disk extent-tree header for this node.
        header: Ext4ExtentHeader,
        /// Child-subtree indexes in ascending logical-block order.
        entries: Vec<Ext4ExtentIdx>,
    },
}

impl ExtentNode {
    /// Returns the shared extent-tree header for this node.
    pub fn header(&self) -> &Ext4ExtentHeader {
        match self {
            ExtentNode::Leaf { header, .. } => header,
            ExtentNode::Index { header, .. } => header,
        }
    }

    /// Returns the mutable extent-tree header for this node.
    pub fn header_mut(&mut self) -> &mut Ext4ExtentHeader {
        match self {
            ExtentNode::Leaf { header, .. } => header,
            ExtentNode::Index { header, .. } => header,
        }
    }

    /// Returns whether this node stores leaf extents rather than child indexes.
    pub fn is_leaf(&self) -> bool {
        matches!(self, ExtentNode::Leaf { .. })
    }
}
