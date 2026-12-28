//! Journal credits for changes of an extent tree.

use super::*;

/// Journal credits for splitting one extent of a tree of the given depth.
///
/// Each external level can write its node and a new right sibling, and a full
/// root moves into two new blocks. A split allocates at most one block per
/// external level and two for the root. Each can lie in a group of its own,
/// with a bitmap and a descriptor block, and loading its bitmap can write
/// another dirty bitmap out of a full cache. The inode-table block and the
/// superblock are the last two.
pub(crate) fn extent_split_transaction_credits(
    fs: &Ext4FileSystem,
    depth: u16,
) -> Ext4Result<usize> {
    let depth = usize::from(depth);
    let groups = usize::try_from(fs.group_count).map_err(|_| Ext4Error::overflow())?;
    let written_nodes = 2 * depth + 2;
    let allocation_groups = groups.min(depth + 2);
    Ok(written_nodes + 3 * allocation_groups + 2)
}
