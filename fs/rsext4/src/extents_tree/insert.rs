#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use super::merge_verification::{insertion_fits, leaf_blocks, leaf_entries_valid, leaf_within};
use super::{parse::child_upper_bound, split::SplitInfo, *};
use crate::blockdev::{TransactionCredits, TransactionHandleExtension};

impl<'a> ExtentTree<'a> {
    /// Inserts a new extent into a logical hole. Overlap with an existing
    /// mapping is rejected before modifying the leaf or allocating split nodes.
    pub fn insert_extent<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        new_ext: Ext4Extent,
        block_dev: &mut Jbd2Dev<B>,
    ) -> Ext4Result<()> {
        self.bind_geometry(&fs.superblock);
        Self::validate_leaf_entries(core::slice::from_ref(&new_ext))?;
        self.validate_physical_range(
            new_ext.start_block(),
            u64::from(new_ext.len()),
            block_dev.total_blocks(),
        )?;
        let mut root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, block_dev.total_blocks(), true)?;

        // Insert into the current root. If the root splits, rebuild a new
        // index root inside the inode.
        let split_result = self.insert_recursive(fs, block_dev, &mut root, new_ext, None, None)?;

        match split_result {
            None => {
                let may_collapse = matches!(
                    &root,
                    ExtentNode::Index { header, entries }
                        if header.eh_depth == 1 && entries.len() == 1
                );
                if may_collapse && self.try_collapse_single_leaf_root(fs, block_dev, &root)? {
                    Ok(())
                } else {
                    self.store_root_to_inode(&root)
                }
            }
            Some(split_info) => {
                // Root split: promote the old inline root into a real block and
                // rebuild the inode root as an index node.
                self.can_add_inode_sectors_for_block(fs)?;
                let new_left_block = fs.alloc_block(block_dev)?;
                self.add_inode_sectors_for_block(fs)?;

                // Persist the old root contents into the new left child block.
                self.write_node_to_block(block_dev, new_left_block, &root)?;

                // Rebuild the inline root as a two-entry index node.
                let inline_bytes = self.inode.i_block.len() * 4;
                let hdr_size = Ext4ExtentHeader::disk_size();
                let idx_size = Ext4ExtentIdx::disk_size();
                let root_eh_max = (inline_bytes.saturating_sub(hdr_size) / idx_size) as u16;

                let mut new_root_header = Ext4ExtentHeader::new();
                new_root_header.eh_magic = Ext4ExtentHeader::EXT4_EXT_MAGIC;
                new_root_header.eh_depth = root
                    .header()
                    .eh_depth
                    .checked_add(1)
                    .filter(|depth| *depth <= Self::MAX_DEPTH)
                    .ok_or_else(|| {
                        Ext4Error::corrupted().with_operation("extent:depth_overflow")
                    })?;
                new_root_header.eh_entries = 2;
                new_root_header.eh_max = root_eh_max;

                let left_idx = Ext4ExtentIdx {
                    ei_block: Self::get_node_start_block(&root),
                    ei_leaf_lo: (new_left_block.raw() & 0xFFFF_FFFF) as u32,
                    ei_leaf_hi: ((new_left_block.raw() >> 32) & 0xFFFF) as u16,
                    ei_unused: 0,
                };

                // Right child comes from the recursive split result.
                let right_idx = Ext4ExtentIdx {
                    ei_block: split_info.start_block,
                    ei_leaf_lo: (split_info.phy_block.raw() & 0xFFFF_FFFF) as u32,
                    ei_leaf_hi: ((split_info.phy_block.raw() >> 32) & 0xFFFF) as u16,
                    ei_unused: 0,
                };

                let new_root_node = ExtentNode::Index {
                    header: new_root_header,
                    entries: vec![left_idx, right_idx],
                };

                self.store_root_to_inode(&new_root_node)
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn try_collapse_single_leaf_root<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        root: &ExtentNode,
    ) -> Ext4Result<bool> {
        let ExtentNode::Index { header, entries } = root else {
            return Ok(false);
        };
        if header.eh_depth != 1 || entries.len() != 1 {
            return Ok(false);
        }

        let child_block = AbsoluteBN::new(
            (u64::from(entries[0].ei_leaf_hi) << 32) | u64::from(entries[0].ei_leaf_lo),
        );
        let upper = child_upper_bound(entries, 0, None);
        let child = self.read_child_node(block_dev, &entries[0], 0, upper)?;
        let ExtentNode::Leaf { entries, .. } = &child else {
            return Err(Ext4Error::corrupted().with_operation("extent:merge_up_child"));
        };
        if entries.len() > usize::from(self.inline_eh_max_for_node(&child)) {
            return Ok(false);
        }

        let extension = block_dev
            .extend_active_transaction_credits(TransactionCredits::metadata_with_revokes(2, 1))?;
        if !matches!(extension, Some(TransactionHandleExtension::Extended)) {
            return Ok(false);
        }

        self.collapse_external_root_child(fs, block_dev, child_block, child)
    }

    /// Recursive insert worker.
    ///
    /// The inline root has no physical block or exclusive logical upper bound.
    fn insert_recursive<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        node: &mut ExtentNode,
        new_ext: Ext4Extent,
        phy_block: Option<AbsoluteBN>,
        upper: Option<u32>,
    ) -> Ext4Result<Option<SplitInfo>> {
        match node {
            ExtentNode::Leaf { header, entries } => {
                let pos = entries
                    .binary_search_by_key(&new_ext.ee_block, |e| e.ee_block)
                    .unwrap_or_else(|i| i);
                Self::insert_and_merge_leaf_extent(entries, pos, new_ext, upper)?;
                header.eh_entries = entries.len() as u16;

                // If the leaf still fits, write it back and stop bubbling.
                if entries.len() <= header.eh_max as usize {
                    if let Some(block_id) = phy_block {
                        self.write_node_to_block(block_dev, block_id, node)?;
                    }
                    return Ok(None);
                }

                // Split the sorted extents into left and right halves.
                let split_idx = entries.len() / 2;
                let right_entries = entries.split_off(split_idx);
                header.eh_entries = entries.len() as u16;

                // Allocate a new metadata block for the right half.
                self.can_add_inode_sectors_for_block(fs)?;
                let new_phy_block = fs.alloc_block(block_dev)?;
                self.add_inode_sectors_for_block(fs)?;

                let right_header = Ext4ExtentHeader {
                    eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                    eh_entries: right_entries.len() as u16,
                    eh_max: self.calc_block_eh_max(),
                    eh_depth: 0,
                    eh_generation: 0,
                };
                let right_node = ExtentNode::Leaf {
                    header: right_header,
                    entries: right_entries,
                };

                // Persist the new right node first.
                self.write_node_to_block(block_dev, new_phy_block, &right_node)?;
                // Then persist the updated left node when it already lives in a
                // real metadata block.
                if let Some(block_id) = phy_block {
                    self.write_node_to_block(block_dev, block_id, node)?;
                }

                // Bubble the right node's first logical block and physical block
                // up to the parent.
                let split_key = match &right_node {
                    ExtentNode::Leaf { entries, .. } => entries
                        .first()
                        .map(|extent| extent.ee_block)
                        .ok_or_else(|| {
                            Ext4Error::corrupted().with_operation("extent:empty_split")
                        })?,
                    ExtentNode::Index { .. } => {
                        return Err(Ext4Error::corrupted().with_operation("extent:split_kind"));
                    }
                };

                Ok(Some(SplitInfo {
                    start_block: split_key,
                    phy_block: new_phy_block,
                }))
            }

            ExtentNode::Index { header, entries } => {
                // Internal nodes must always have a child to descend into.
                if entries.is_empty() {
                    return Err(Ext4Error::corrupted());
                }

                // Descend through the last child whose key is <= the new extent.
                let pp = entries.partition_point(|idx| idx.ei_block <= new_ext.ee_block);
                let idx_pos = if pp == 0 { 0 } else { pp - 1 };
                let child_index = entries
                    .get(idx_pos)
                    .copied()
                    .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:empty_index"))?;

                let child_phy_block = AbsoluteBN::new(
                    ((child_index.ei_leaf_hi as u64) << 32) | u64::from(child_index.ei_leaf_lo),
                );
                let child_upper = child_upper_bound(entries, idx_pos, upper);
                let mut child_node = self.read_child_node(
                    block_dev,
                    &child_index,
                    header.eh_depth - 1,
                    child_upper,
                )?;

                let child_split_res = self.insert_recursive(
                    fs,
                    block_dev,
                    &mut child_node,
                    new_ext,
                    Some(child_phy_block),
                    child_upper,
                )?;

                let new_child_key = Self::get_node_start_block(&child_node);
                let key_changed = child_index.ei_block != new_child_key;
                if key_changed {
                    entries[idx_pos].ei_block = new_child_key;
                }

                if let Some(split_info) = child_split_res {
                    // Insert the promoted child pointer in sorted order.
                    let new_idx = Ext4ExtentIdx {
                        ei_block: split_info.start_block,
                        ei_leaf_lo: (split_info.phy_block.raw() & 0xFFFF_FFFF) as u32,
                        ei_leaf_hi: ((split_info.phy_block.raw() >> 32) & 0xFFFF) as u16,
                        ei_unused: 0,
                    };

                    let insert_pos = entries
                        .binary_search_by_key(&new_idx.ei_block, |e| e.ei_block)
                        .unwrap_or_else(|i| i);
                    entries.insert(insert_pos, new_idx);
                    header.eh_entries = entries.len() as u16;

                    // Stop here if the index node still fits.
                    if entries.len() <= header.eh_max as usize {
                        if let Some(block_id) = phy_block {
                            self.write_node_to_block(block_dev, block_id, node)?;
                        }
                        return Ok(None);
                    }

                    // Split the sorted child pointers in half.
                    let split_idx = entries.len() / 2;
                    let right_entries = entries.split_off(split_idx);
                    header.eh_entries = entries.len() as u16;

                    // Allocate a block for the new right-hand index node.
                    self.can_add_inode_sectors_for_block(fs)?;
                    let new_phy_block = fs.alloc_block(block_dev)?;
                    self.add_inode_sectors_for_block(fs)?;

                    let right_header = Ext4ExtentHeader {
                        eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                        eh_entries: right_entries.len() as u16,
                        eh_max: self.calc_block_eh_max(),
                        eh_depth: header.eh_depth,
                        eh_generation: 0,
                    };

                    let right_node = ExtentNode::Index {
                        header: right_header,
                        entries: right_entries,
                    };

                    self.write_node_to_block(block_dev, new_phy_block, &right_node)?;
                    if let Some(block_id) = phy_block {
                        self.write_node_to_block(block_dev, block_id, node)?;
                    }

                    // Bubble the new right child up to the parent.
                    let split_key = match &right_node {
                        ExtentNode::Index { entries, .. } => {
                            entries.first().map(|index| index.ei_block).ok_or_else(|| {
                                Ext4Error::corrupted().with_operation("extent:empty_split")
                            })?
                        }
                        ExtentNode::Leaf { .. } => {
                            return Err(Ext4Error::corrupted().with_operation("extent:split_kind"));
                        }
                    };

                    Ok(Some(SplitInfo {
                        start_block: split_key,
                        phy_block: new_phy_block,
                    }))
                } else {
                    // Prepending can lower the first key at every level even
                    // without a split. The caller persists the inline root.
                    if key_changed && let Some(block_id) = phy_block {
                        self.write_node_to_block(block_dev, block_id, node)?;
                    }
                    Ok(None)
                }
            }
        }
    }
}

/// Leaf normalization preserves the ordered sequence of logical blocks, physical
/// blocks and states. Each entry must have a nonzero length and a representable end.
#[cfg_attr(feature = "verus", verus_verify)]
impl<'a> ExtentTree<'a> {
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            inserted_index <= old(entries)@.len(),
            crate::verification::leaf_entry_valid(new_extent),
            leaf_entries_valid(old(entries)@),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (ret is Ok ==> leaf_blocks(final(entries)@)
                == leaf_blocks(old(entries)@.insert(inserted_index as int, new_extent))),
            #[verifier::proof_note("extent_leaf_insertion")]
            match ret {
                Ok(()) => insertion_fits(old(entries)@, inserted_index as int, new_extent, upper)
                    && (leaf_within(old(entries)@, upper) ==> leaf_within(final(entries)@, upper)),
                Err(_) => !insertion_fits(old(entries)@, inserted_index as int, new_extent, upper)
                    && final(entries)@ == old(entries)@,
            },
            leaf_entries_valid(final(entries)@),
        )
    )]
    fn insert_and_merge_leaf_extent(
        entries: &mut Vec<Ext4Extent>,
        inserted_index: usize,
        new_extent: Ext4Extent,
        upper: Option<u32>,
    ) -> Ext4Result<()> {
        // Both the input and the loaded leaf have checked logical ends. Test
        // the gap before a split can separate a pair of overlapping entries.
        let end = new_extent.ee_block + new_extent.len();
        match upper {
            Some(limit) if end > limit => {
                return Err(Ext4Error::corrupted().with_operation("extent:child_range"));
            }
            _ => {}
        }
        if inserted_index < entries.len() && end > entries[inserted_index].ee_block {
            return Err(Ext4Error::corrupted().with_operation("extent:overlap_or_order"));
        }
        let merged_len = if inserted_index > 0 {
            let prev = entries[inserted_index - 1];
            if prev.ee_block + prev.len() > new_extent.ee_block {
                return Err(Ext4Error::corrupted().with_operation("extent:overlap_or_order"));
            }
            merged_leaf_extent_len(prev, new_extent)?
        } else {
            None
        };
        #[cfg(verus_only)]
        proof! {
            merge_verification::lemma_insert_within(
                old(entries)@, inserted_index as int, new_extent, upper,
            );
        }
        let merge_index = if let Some(raw_len) = merged_len {
            // Extend a sequential write in place rather than inserting and removing a slot.
            let left_index = inserted_index - 1;
            entries[left_index] = merged_leaf_extent(entries[left_index], raw_len);
            #[cfg(verus_only)]
            proof! {
                merge_verification::lemma_insert_merged_blocks(
                    old(entries)@, inserted_index as int, new_extent, raw_len,
                );
            }
            left_index
        } else {
            entries.insert(inserted_index, new_extent);
            #[cfg(verus_only)]
            proof! {
                merge_verification::lemma_insert_valid(
                    old(entries)@, inserted_index as int, new_extent,
                );
            }
            inserted_index
        };
        Self::merge_leaf_extents_from(entries, merge_index)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            leaf_entries_valid(old(entries)@),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (leaf_blocks(final(entries)@) == leaf_blocks(old(entries)@)),
            ret == Ok(()),
            leaf_entries_valid(final(entries)@),
        )
    )]
    pub(super) fn merge_leaf_extent_neighbors(
        entries: &mut Vec<Ext4Extent>,
        extent_index: usize,
    ) -> Ext4Result<()> {
        let merge_index =
            if extent_index > 0 && Self::merge_leaf_extent_right(entries, extent_index - 1)? {
                extent_index - 1
            } else {
                extent_index
            };
        Self::merge_leaf_extents_from(entries, merge_index)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            leaf_entries_valid(old(entries)@),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (leaf_blocks(final(entries)@) == leaf_blocks(old(entries)@)),
            forall|upper: Option<u32>| leaf_within(old(entries)@, upper)
                ==> leaf_within(final(entries)@, upper),
            ret == Ok(()),
            leaf_entries_valid(final(entries)@),
        )
    )]
    fn merge_leaf_extents_from(
        entries: &mut Vec<Ext4Extent>,
        merge_index: usize,
    ) -> Ext4Result<()> {
        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    leaf_blocks(entries@) == leaf_blocks(old(entries)@),
                    forall|upper: Option<u32>| leaf_within(old(entries)@, upper)
                        ==> leaf_within(entries@, upper),
                    leaf_entries_valid(entries@),
                decreases entries@.len(),
            )
        )]
        while Self::merge_leaf_extent_right(entries, merge_index)? {}
        Ok(())
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            leaf_entries_valid(old(entries)@),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (leaf_blocks(final(entries)@) == leaf_blocks(old(entries)@)),
            forall|upper: Option<u32>| leaf_within(old(entries)@, upper)
                ==> leaf_within(final(entries)@, upper),
            leaf_entries_valid(final(entries)@),
            ret == Ok(left_index as int + 1 < old(entries).len()
                && crate::verification::merge_conditions(
                    old(entries)@[left_index as int], old(entries)@[left_index as int + 1],
                )),
            if ret == Ok(true) {
                final(entries)@.len() + 1 == old(entries)@.len()
            } else {
                final(entries)@ == old(entries)@
            },
        )
    )]
    fn merge_leaf_extent_right(
        entries: &mut Vec<Ext4Extent>,
        left_index: usize,
    ) -> Ext4Result<bool> {
        let Some(right_index) = left_index.checked_add(1) else {
            return Ok(false);
        };
        if right_index >= entries.len() {
            return Ok(false);
        }
        let Some(merged_len) = merged_leaf_extent_len(entries[left_index], entries[right_index])?
        else {
            return Ok(false);
        };

        entries[left_index] = merged_leaf_extent(entries[left_index], merged_len);
        entries.remove(right_index);
        #[cfg(verus_only)]
        proof! {
            merge_verification::lemma_merge_leaf_blocks(
                old(entries)@, left_index as int, merged_len,
            );
        }
        Ok(true)
    }
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::leaf_entry_valid(left),
            crate::verification::leaf_entry_valid(right),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            crate::verification::merged_leaf_result(left, right, ret),
    )
)]
fn merged_leaf_extent_len(left: Ext4Extent, right: Ext4Extent) -> Ext4Result<Option<u16>> {
    let left_unwritten = left.is_unwritten();
    if left_unwritten != right.is_unwritten() {
        return Ok(None);
    }

    let left_len = left.len();
    let Some(logical_end) = left.ee_block.checked_add(left_len) else {
        return Ok(None);
    };
    if logical_end != right.ee_block {
        return Ok(None);
    }

    #[cfg(verus_only)]
    proof! {
        merge_verification::lemma_merge_bounds(left, right);
    }
    if left.start_block() + u64::from(left_len) != right.start_block() {
        return Ok(None);
    }

    let merged_len = left_len + right.len();
    let max_len = if left_unwritten {
        u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN)
    } else {
        u32::from(Ext4Extent::EXT_INIT_MAX_LEN)
    };
    if merged_len > max_len {
        return Ok(None);
    }

    let encoded = left.build_len_like(merged_len);
    #[cfg(verus_only)]
    proof! {
        merge_verification::lemma_merge_encoding(left, right, encoded);
    }
    match encoded {
        Some(raw_len) => Ok(Some(raw_len)),
        None => Err(Ext4Error::corrupted().with_operation("extent:merge_length")),
    }
}

/// Rewrites only the encoded length of `left`, keeping its block and physical start.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret => ensures
        #[verifier::proof_note("extent_adjacent_merge")]
        (ret == crate::verification::merged_extent_from(left, raw_len))
    )
)]
fn merged_leaf_extent(left: Ext4Extent, raw_len: u16) -> Ext4Extent {
    let mut merged = left;
    merged.ee_len = raw_len;
    merged
}

#[cfg(verus_only)]
verus! {

/// Exercise the actual mutation, including rejection with an unchanged leaf.
pub(crate) fn witness_insertion_bounds() {
    let mut entries = Vec::new();
    let left = Ext4Extent::new(0, 30, 4);
    entries.push(left);
    let crossing = Ext4Extent::new(8, 50, 3);
    let rejected = ExtentTree::insert_and_merge_leaf_extent(&mut entries, 1, crossing, Some(10));
    assert(rejected is Err && entries@ == seq![left]);
    let touching = Ext4Extent::new(8, 50, 2);
    let accepted = ExtentTree::insert_and_merge_leaf_extent(&mut entries, 1, touching, Some(10));
    assert(accepted is Ok && leaf_within(entries@, Some(10)));
    let mut last = Vec::new();
    let unbounded = ExtentTree::insert_and_merge_leaf_extent(&mut last, 0, crossing, None);
    assert(unbounded is Ok);
}

} // verus!
