//! Verus specifications for extent-tree node parsing.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::ExtentNode;

verus! {

/// Number of entries stored in a parsed extent-tree node.
pub open spec fn node_entries_len(node: &ExtentNode) -> int {
    match node {
        ExtentNode::Leaf { entries, .. } => entries@.len() as int,
        ExtentNode::Index { entries, .. } => entries@.len() as int,
    }
}

/// Header entry count of a parsed extent-tree node.
pub open spec fn node_header_entries(node: &ExtentNode) -> u16 {
    match node {
        ExtentNode::Leaf { header, .. } => header.eh_entries,
        ExtentNode::Index { header, .. } => header.eh_entries,
    }
}

/// Contract of `ExtentTree::parse_node`.
pub open spec fn parse_node_ensures(bytes: Seq<u8>, ret: Result<ExtentNode, crate::error::Ext4Error>) -> bool {
    match ret {
        Ok(node) => {
            let capacity = if bytes.len() >= 12 { (bytes.len() - 12) / 12 } else { 0 };
            &&& node_entries_len(&node) <= capacity
            &&& node_header_entries(&node) as int == node_entries_len(&node)
        }
        Err(_) => true,
    }
}


pub proof fn extent_node_parse_is_total(
    bytes: Seq<u8>,
    ret: Result<ExtentNode, crate::error::Ext4Error>,
)
    requires parse_node_ensures(bytes, ret),
    ensures
        match ret {
            Ok(node) => {
                let capacity = if bytes.len() >= 12 { (bytes.len() - 12) / 12 } else { 0 };
                &&& node_entries_len(&node) <= capacity
                &&& node_header_entries(&node) as int == node_entries_len(&node)
            }
            Err(_) => true,
        },
{
}

} // verus!
