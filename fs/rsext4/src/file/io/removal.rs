//! Validated extent-removal plans and bounded journal restarts.

use core::ops::ControlFlow;

use super::{
    allocation::extent_allocation_groups,
    transaction::{MetadataTransactionStart, MetadataTransactionStep},
    *,
};
use crate::extents_tree::ExtentTreeItem;

#[derive(Clone, Copy)]
struct ExtentRemovalSegment {
    logical_start: u32,
    physical_start: AbsoluteBN,
    len: u16,
}

pub(super) struct ExtentRemovalPlan {
    segments: Vec<ExtentRemovalSegment>,
    credits: TransactionCredits,
}

/// Validates and records every initialized or unwritten mapping in a range.
///
/// The durable tree is read completely before any data or metadata mutation.
/// The returned credit budget covers every existing extent node, every block
/// allocation group that may change, the inode-table block, and superblock.
pub(super) fn prepare_extent_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    full_start: u64,
    full_end: u64,
) -> Ext4Result<ExtentRemovalPlan> {
    if full_start >= full_end {
        return Err(Ext4Error::invalid_input().with_operation("extent:remove_range"));
    }
    let mut inode_copy = *inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num);
    let external_blocks = tree.external_node_blocks(device)?;
    let extents = tree.all_extents(device)?;
    let mut segments = Vec::new();
    let mut physical_ranges = Vec::new();

    for extent in extents {
        let extent_start = u64::from(extent.ee_block);
        if extent_start >= full_end {
            break;
        }
        let extent_end = extent_start
            .checked_add(u64::from(extent.len()))
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;
        let mut segment_start = core::cmp::max(full_start, extent_start);
        let removal_end = core::cmp::min(extent_end, full_end);
        while segment_start < removal_end {
            let segment_end = removal_end.min(
                segment_start
                    .checked_add(u64::from(Ext4Extent::EXT_UNINIT_MAX_LEN))
                    .ok_or_else(Ext4Error::file_too_large)?,
            );
            let segment_len =
                u32::try_from(segment_end - segment_start).map_err(|_| Ext4Error::overflow())?;
            let physical_start = AbsoluteBN::new(extent.start_block()).checked_add(
                u32::try_from(segment_start - extent_start).map_err(|_| Ext4Error::overflow())?,
            )?;
            segments.push(ExtentRemovalSegment {
                logical_start: u32::try_from(segment_start)
                    .map_err(|_| Ext4Error::file_too_large())?,
                physical_start,
                len: u16::try_from(segment_len).map_err(|_| Ext4Error::overflow())?,
            });
            physical_ranges.push((physical_start, segment_len));
            segment_start = segment_end;
        }
    }

    let credits = if segments.is_empty() {
        TransactionCredits::metadata(1)
    } else {
        let allocation_groups =
            extent_allocation_groups(fs, &physical_ranges, &external_blocks, &[])?;
        let metadata_credits = external_blocks
            .len()
            .checked_add(
                allocation_groups
                    .len()
                    .checked_mul(2)
                    .ok_or_else(Ext4Error::overflow)?,
            )
            .and_then(|credits| credits.checked_add(2))
            .ok_or_else(Ext4Error::overflow)?;
        TransactionCredits::metadata_with_revokes(metadata_credits, external_blocks.len())
    };
    Ok(ExtentRemovalPlan { segments, credits })
}

struct ExtentRemovalChunk {
    plan: ExtentRemovalPlan,
    next_logical: u64,
}

pub(super) fn extent_removal_restart_limit<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    full_start: u64,
    full_end: u64,
    plan: &ExtentRemovalPlan,
) -> Ext4Result<Option<usize>> {
    let Some(credit_limit) = device.transaction_credit_limit()? else {
        return Ok(None);
    };
    if device.transaction_credit_cost(plan.credits)? <= credit_limit {
        return Ok(None);
    }

    // Validate that even the first bounded step fits before zeroing a partial
    // block or publishing truncate intent. Later steps cannot require more:
    // each covers one allocation group and extent depth can only stay equal or
    // decrease as removal collapses the tree.
    let _ = prepare_extent_mapping_removal_chunk(
        device,
        fs,
        inode_num,
        inode,
        full_start,
        full_end,
        credit_limit,
    )?;
    Ok(Some(credit_limit))
}

fn prepare_extent_mapping_removal_chunk<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &Ext4Inode,
    cursor: u64,
    full_end: u64,
    credit_limit: usize,
) -> Ext4Result<Option<ExtentRemovalChunk>> {
    let mut inode_copy = *inode;
    let mut tree = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num);
    let depth = usize::from(tree.load_root_from_inode()?.header().eh_depth);
    // A step needs the first extent the cursor has not passed, and no other:
    // a search holds one node per level, where a list of every extent grows
    // with the file and is read again at every step.
    let Ok(cursor_block) = u32::try_from(cursor) else {
        return Ok(None);
    };
    if let Some(extent) = tree.find_extent_at_or_after(device, cursor_block)? {
        let extent_start = u64::from(extent.ee_block);
        if extent_start >= full_end {
            return Ok(None);
        }
        let extent_end = extent_start
            .checked_add(u64::from(extent.len()))
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:logical_overflow"))?;

        let segment_start = core::cmp::max(cursor, extent_start);
        let physical_start = AbsoluteBN::new(extent.start_block()).checked_add(
            u32::try_from(segment_start - extent_start).map_err(|_| Ext4Error::overflow())?,
        )?;
        let (_, relative_start) = fs.block_allocator.global_to_group(physical_start)?;
        let group_remaining = fs
            .superblock
            .s_blocks_per_group
            .checked_sub(relative_start.raw())
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:block_group"))?;
        let segment_capacity =
            core::cmp::min(u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN), group_remaining);
        let segment_limit = segment_start
            .checked_add(u64::from(segment_capacity))
            .ok_or_else(Ext4Error::file_too_large)?;
        let segment_end = core::cmp::min(extent_end, full_end).min(segment_limit);
        if segment_end <= segment_start {
            return Err(Ext4Error::corrupted().with_operation("extent:restart_without_progress"));
        }
        let segment_len =
            u32::try_from(segment_end - segment_start).map_err(|_| Ext4Error::overflow())?;
        let credits =
            extent_removal_chunk_credits(fs, device, &tree, depth, physical_start, segment_len)?;
        if device.transaction_credit_cost(credits)? > credit_limit {
            return Err(Ext4Error::no_space().with_operation("extent:restart_credits"));
        }
        return Ok(Some(ExtentRemovalChunk {
            plan: ExtentRemovalPlan {
                segments: alloc::vec![ExtentRemovalSegment {
                    logical_start: u32::try_from(segment_start)
                        .map_err(|_| Ext4Error::file_too_large())?,
                    physical_start,
                    len: u16::try_from(segment_len).map_err(|_| Ext4Error::overflow())?,
                }],
                credits,
            },
            next_logical: segment_end,
        }));
    }
    Ok(None)
}

fn extent_removal_chunk_credits<B: BlockIo>(
    fs: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    tree: &ExtentTree<'_>,
    depth: usize,
    physical_start: AbsoluteBN,
    len: u32,
) -> Ext4Result<TransactionCredits> {
    // One removal step can dirty one extent node per tree level and detach at
    // most one node per level. When the step leaves the root with a single
    // child, that child is folded into the inode and detached as well, so an
    // external tree can release one node more than its depth. A detached node
    // is either already one of the touched extent nodes or consumes its
    // reserved credit as a revoke, so no additional per-level term is required
    // for the nodes themselves.
    let released_nodes = if depth == 0 {
        0
    } else {
        depth.checked_add(1).ok_or_else(Ext4Error::overflow)?
    };
    // Every released data or metadata block can dirty one block bitmap and
    // one group descriptor. A step's data lies in one group. Its released
    // nodes lie in the groups that hold the tree's nodes, and there are at most
    // `released_nodes` of them, so the smaller count bounds the groups they
    // add. Neither count depends on where the step's data lies, and removal
    // only shrinks the tree, so no later step needs more than the first. The
    // inode-table block and superblock consume the final two credits.
    let data_groups = extent_allocation_groups(fs, &[(physical_start, len)], &[], &[])?.len();
    let node_groups = external_node_groups_up_to(fs, device, tree, released_nodes)?;
    let allocation_groups = data_groups
        .checked_add(node_groups)
        .ok_or_else(Ext4Error::overflow)?;
    let metadata_credits = depth
        .checked_add(
            allocation_groups
                .checked_mul(2)
                .ok_or_else(Ext4Error::overflow)?,
        )
        .and_then(|credits| credits.checked_add(2))
        .ok_or_else(Ext4Error::overflow)?;
    Ok(TransactionCredits::metadata_with_revokes(
        metadata_credits,
        released_nodes,
    ))
}

/// How many block groups hold the tree's external nodes, counted no further
/// than `limit`. The walk stops there, so it holds at most `limit` groups and
/// one node per level, however large the tree.
fn external_node_groups_up_to<B: BlockIo>(
    fs: &Ext4FileSystem,
    device: &mut Jbd2Dev<B>,
    tree: &ExtentTree<'_>,
    limit: usize,
) -> Ext4Result<usize> {
    let mut groups = Vec::new();
    if limit == 0 {
        return Ok(0);
    }
    // A break means only that the count reached the limit.
    let _ = tree.walk(device, |item| {
        if let ExtentTreeItem::Node(block) = item {
            let (group, _) = fs.block_allocator.global_to_group(block)?;
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        Ok(if groups.len() >= limit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    Ok(groups.len())
}

/// Removes every mapping of an orphaned regular file, one bounded step at a
/// time, for its final reap.
///
/// A step removes the blocks of one extent that lie in one block group, at
/// most 32768, and commits on its own. The inode stays on the orphan list
/// throughout, so after a power loss between two steps, recovery at mount
/// finds what is left mapped and resumes the reap. One walk checks every node
/// of the tree before anything changes, and each step searches for the extent
/// it removes, so no list of the tree is ever held: memory does not grow
/// with the file.
pub(super) fn remove_every_extent_mapping_for_reap<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    full_end: u64,
) -> Ext4Result<()> {
    let mut inode_copy = *inode;
    // The visitor never breaks, so the walk reads and checks every node.
    let _ = ExtentTree::with_filesystem(&mut inode_copy, fs, inode_num)
        .walk(device, |_| Ok(ControlFlow::Continue(())))?;
    let credit_limit = device.transaction_credit_limit()?.unwrap_or(usize::MAX);
    remove_extent_mapping_with_restarts(device, fs, inode_num, inode, 0, full_end, credit_limit)
}

pub(super) fn remove_extent_mapping_with_restarts<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    full_start: u64,
    full_end: u64,
    credit_limit: usize,
) -> Ext4Result<()> {
    let mut cursor = full_start;
    let mut transaction_start = MetadataTransactionStart::Join;
    while cursor < full_end {
        let Some(chunk) = prepare_extent_mapping_removal_chunk(
            device,
            fs,
            inode_num,
            inode,
            cursor,
            full_end,
            credit_limit,
        )?
        else {
            break;
        };
        commit_extent_mapping_removal(
            device,
            fs,
            inode_num,
            inode,
            Ext4InodeMetadataUpdate::default(),
            None,
            MetadataTransactionStep {
                start: transaction_start,
                payload: chunk.plan,
            },
        )?;
        transaction_start = MetadataTransactionStart::Restart;
        cursor = chunk.next_logical;
    }
    Ok(())
}

pub(super) fn commit_extent_mapping_removal<B: BlockIo>(
    device: &mut Jbd2Dev<B>,
    fs: &mut Ext4FileSystem,
    inode_num: InodeNumber,
    inode: &mut Ext4Inode,
    metadata_update: Ext4InodeMetadataUpdate,
    new_size: Option<u64>,
    transaction: MetadataTransactionStep<ExtentRemovalPlan>,
) -> Ext4Result<()> {
    let MetadataTransactionStep {
        start: transaction_start,
        payload: plan,
    } = transaction;
    let ExtentRemovalPlan { segments, credits } = plan;
    let original_inode = *inode;
    let counters_before = fs.group_counter_snapshot();
    let operation = |fs: &mut Ext4FileSystem, device: &mut Jbd2Dev<B>| {
        let mut updated = original_inode;
        for segment in &segments {
            ExtentTree::with_filesystem(&mut updated, fs, inode_num).remove_extent(
                fs,
                Ext4Extent::new(segment.logical_start, 0, segment.len),
                device,
            )?;
        }
        if let Some(size) = new_size {
            updated.i_size_lo = size as u32;
            updated.i_size_high = (size >> 32) as u32;
        }
        fs.finalize_inode_update(device, inode_num, &mut updated, metadata_update)?;
        fs.inodetable_cache.flush(device, inode_num)?;
        if !segments.is_empty() {
            fs.flush_changed_group_metadata(device, &counters_before)?;
            fs.sync_superblock(device)?;
        }
        for segment in &segments {
            for offset in 0..u32::from(segment.len) {
                fs.datablock_cache
                    .invalidate(segment.physical_start.checked_add(offset)?);
            }
        }
        Ok(updated)
    };
    let updated = match transaction_start {
        MetadataTransactionStart::Join => fs.with_metadata_transaction(device, credits, operation),
        MetadataTransactionStart::Restart => {
            fs.restart_metadata_transaction(device, credits, operation)
        }
    }?;
    *inode = updated;
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::{
        Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions, SectorId,
        mkfs_with_options,
    };

    const BLOCK: usize = 1024;
    const BLOCKS: usize = 30000;

    struct MemoryDevice {
        bytes: Vec<u8>,
    }

    impl BlockIo for MemoryDevice {
        fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
            let start = sector.as_usize()? * BLOCK;
            self.bytes
                .get_mut(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?
                .copy_from_slice(buffer);
            Ok(())
        }

        fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
            let start = sector.as_usize()? * BLOCK;
            buffer.copy_from_slice(
                self.bytes
                    .get(start..start + buffer.len())
                    .ok_or_else(Ext4Error::io)?,
            );
            Ok(())
        }

        fn geometry(&self) -> DeviceGeometry {
            DeviceGeometry::new(BLOCK as u32, (self.bytes.len() / BLOCK) as u64)
        }

        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities {
                flush: true,
                ..DeviceCapabilities::default()
            }
        }

        fn flush(&mut self) -> Ext4Result<()> {
            Ok(())
        }
    }

    impl Clock for MemoryDevice {
        fn now(&self) -> Ext4Result<Ext4Timestamp> {
            Ok(Ext4Timestamp::new(1_700_000_000, 0))
        }
    }

    /// A tree whose two leaves lie in two block groups: the count stops at
    /// the limit, and below it counts each group the walk meets.
    #[test]
    fn external_node_groups_are_counted_up_to_the_limit() {
        let mut journal = Jbd2Dev::initial_jbd2dev(
            0,
            MemoryDevice {
                bytes: alloc::vec![0; BLOCKS * BLOCK],
            },
            true,
        );
        journal.set_filesystem_block_size(BLOCK).unwrap();
        mkfs_with_options(
            &mut journal,
            MkfsOptions {
                block_size: BLOCK as u32,
                ..MkfsOptions::default()
            },
        )
        .unwrap();
        let mut fs = Ext4FileSystem::mount(&mut journal).unwrap();
        // Without flexible groups the metadata of group 2 starts at the
        // boundary, so the test leaves it unguarded.
        fs.set_block_validity(&mut journal, false).unwrap();
        crate::file::mkfile(&mut journal, &mut fs, "/file", None, None).unwrap();
        let (number, mut inode) = crate::dir::get_inode_with_num(&mut fs, &mut journal, "/file")
            .unwrap()
            .unwrap();
        // Two blocks, one on each side of a group boundary.
        let boundary = u64::from(fs.superblock.s_first_data_block)
            + 2 * u64::from(fs.superblock.s_blocks_per_group);
        let leaves = [boundary - 1, boundary].map(AbsoluteBN::new);
        let groups = leaves.map(|leaf| fs.block_allocator.global_to_group(leaf).unwrap().0);
        assert_ne!(groups[0], groups[1]);
        let mut tree = ExtentTree::with_filesystem(&mut inode, &fs, number);
        for (index, leaf) in leaves.into_iter().enumerate() {
            let logical = 10 * index as u32;
            tree.write_node_to_block(
                &mut journal,
                leaf,
                &ExtentNode::Leaf {
                    header: Ext4ExtentHeader {
                        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                        eh_entries: 1,
                        eh_max: 4,
                        eh_depth: 0,
                        eh_generation: 0,
                    },
                    entries: alloc::vec![Ext4Extent::new(logical, 2 + 2 * index as u64, 1)],
                },
            )
            .unwrap();
        }
        tree.store_root_to_inode(&ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 2,
                eh_max: 4,
                eh_depth: 1,
                eh_generation: 0,
            },
            entries: leaves
                .into_iter()
                .enumerate()
                .map(|(index, leaf)| Ext4ExtentIdx {
                    ei_block: 10 * index as u32,
                    ei_leaf_lo: leaf.raw() as u32,
                    ei_leaf_hi: (leaf.raw() >> 32) as u16,
                    ei_unused: 0,
                })
                .collect(),
        })
        .unwrap();
        for (limit, counted) in [(0, 0), (1, 1), (2, 2), (3, 2)] {
            assert_eq!(
                external_node_groups_up_to(&fs, &mut journal, &tree, limit),
                Ok(counted),
                "limit {limit}"
            );
        }
    }
}
