#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use super::merge_verification::leaf_blocks;
use super::{split::SplitInfo, *};
use crate::blockdev::{TransactionCredits, TransactionHandleExtension};

impl<'a> ExtentTree<'a> {
    /// Inserts a new extent into the inode's extent tree.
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
        let split_result = self.insert_recursive(fs, block_dev, &mut root, new_ext, None)?;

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
        let child = self.read_child_node(block_dev, &entries[0], 0)?;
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
    /// `phy_block == None` means the current node is the inline inode root.
    fn insert_recursive<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        node: &mut ExtentNode,
        new_ext: Ext4Extent,
        phy_block: Option<AbsoluteBN>,
    ) -> Ext4Result<Option<SplitInfo>> {
        match node {
            ExtentNode::Leaf { header, entries } => {
                let pos = entries
                    .binary_search_by_key(&new_ext.ee_block, |e| e.ee_block)
                    .unwrap_or_else(|i| i);
                Self::insert_and_merge_leaf_extent(entries, pos, new_ext)?;
                header.eh_entries = entries.len() as u16;

                // If the leaf still fits, write it back and stop bubbling.
                if entries.len() <= header.eh_max as usize {
                    if let Some(block_id) = phy_block {
                        let disk_node = ExtentNode::Leaf {
                            header: *header,
                            entries: entries.clone(),
                        };
                        self.write_node_to_block(block_dev, block_id, &disk_node)?;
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
                    let disk_node = ExtentNode::Leaf {
                        header: *header,
                        entries: entries.clone(),
                    };
                    self.write_node_to_block(block_dev, block_id, &disk_node)?;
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
                let mut child_node =
                    self.read_child_node(block_dev, &child_index, header.eh_depth - 1)?;

                let child_split_res = self.insert_recursive(
                    fs,
                    block_dev,
                    &mut child_node,
                    new_ext,
                    Some(child_phy_block),
                )?;

                let new_child_key = Self::get_node_start_block(&child_node);
                if entries[idx_pos].ei_block != new_child_key {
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
                            let disk_node = ExtentNode::Index {
                                header: *header,
                                entries: entries.clone(),
                            };
                            self.write_node_to_block(block_dev, block_id, &disk_node)?;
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
                        let disk_node = ExtentNode::Index {
                            header: *header,
                            entries: entries.clone(),
                        };
                        self.write_node_to_block(block_dev, block_id, &disk_node)?;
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
                    Ok(None)
                }
            }
        }
    }
}

/// Leaf-entry normalization used by insertion and by prepared-extent completion.
///
/// These helpers are the only production callers of [`merged_leaf_extent_len`], whose contract
/// requires both operands to have a non-zero decoded length and a `u32`-representable logical
/// end. The contracts below state that requirement for every entry they may touch and prove that
/// normalization preserves the ordered sequence of logical blocks, physical blocks and states.
#[cfg_attr(feature = "verus", verus_verify)]
impl<'a> ExtentTree<'a> {
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            forall|i: int|
                0 <= i < old(entries)@.len() ==>
                    crate::verification::leaf_entry_valid(old(entries)@[i]),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (leaf_blocks(final(entries)@) == leaf_blocks(old(entries)@)),
            forall|i: int|
                0 <= i < final(entries)@.len() ==>
                    crate::verification::leaf_entry_valid(final(entries)@[i]),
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
            #[cfg(verus_only)]
            proof! {
                assert(entries@ == old(entries)@);
            }
            return Ok(false);
        };
        if right_index >= entries.len() {
            #[cfg(verus_only)]
            proof! {
                assert(entries@ == old(entries)@);
            }
            return Ok(false);
        }

        #[cfg(verus_only)]
        proof! {
            assert(entries@ == old(entries)@);
            assert((left_index as int) < entries@.len());
            assert((right_index as int) < entries@.len());
            assert(crate::verification::leaf_entry_valid(entries@[left_index as int]));
            assert(crate::verification::leaf_entry_valid(entries@[right_index as int]));
            assert(crate::verification::extent_len(entries@[left_index as int]) > 0);
            assert(crate::verification::extent_end_representable(entries@[left_index as int]));
            assert(crate::verification::extent_len(entries@[right_index as int]) > 0);
            assert(crate::verification::extent_end_representable(entries@[right_index as int]));
        }
        let Some(merged_len) = merged_leaf_extent_len(entries[left_index], entries[right_index])?
        else {
            #[cfg(verus_only)]
            proof! {
                assert(entries@ == old(entries)@);
            }
            return Ok(false);
        };

        #[cfg(verus_only)]
        proof! {
            let left = entries@[left_index as int];
            let right = entries@[right_index as int];
            assert(crate::verification::merged_leaf_result(left, right, Ok(Some(merged_len))));
            assert(crate::verification::merge_conditions(left, right));
            assert(crate::verification::merge_mapping_preserved(left, right, merged_len));
        }

        entries[left_index] = merged_leaf_extent(entries[left_index], merged_len);
        entries.remove(right_index);

        #[cfg(verus_only)]
        proof! {
            let left = old(entries)@[left_index as int];
            let right = old(entries)@[right_index as int];
            let merged = crate::verification::merged_extent_from(left, merged_len);
            assert(crate::verification::merge_conditions(left, right));
            assert(crate::verification::merge_mapping_preserved(left, right, merged_len));
            assert(crate::verification::extent_len(merged) > 0);
            assert(crate::verification::extent_end_representable(merged));
            assert(crate::verification::leaf_entry_valid(merged));
            assert(entries@
                == old(entries)@.update(left_index as int, merged).remove(right_index as int));
            merge_verification::lemma_merge_leaf_blocks(
                old(entries)@, left_index as int, merged_len,
            );
            old(entries)@.update(left_index as int, merged).remove_ensures(right_index as int);
            assert forall|i: int|
                0 <= i < entries@.len()
                implies crate::verification::leaf_entry_valid(entries@[i]) by {
                if i < right_index as int {
                    if i == left_index as int {
                        assert(entries@[i] == merged);
                    } else {
                        assert(entries@[i] == old(entries)@[i]);
                        assert(crate::verification::leaf_entry_valid(old(entries)@[i]));
                    }
                } else {
                    assert(entries@[i] == old(entries)@[i + 1]);
                    assert(crate::verification::leaf_entry_valid(old(entries)@[i + 1]));
                }
            }
        }
        Ok(true)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            forall|i: int|
                0 <= i < old(entries)@.len() ==>
                    crate::verification::leaf_entry_valid(old(entries)@[i]),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (leaf_blocks(final(entries)@) == leaf_blocks(old(entries)@)),
            ret == Ok(()),
            forall|i: int|
                0 <= i < final(entries)@.len() ==>
                    crate::verification::leaf_entry_valid(final(entries)@[i]),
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
        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    leaf_blocks(entries@) == leaf_blocks(old(entries)@),
                    forall|i: int|
                        0 <= i < entries@.len() ==>
                            crate::verification::leaf_entry_valid(entries@[i]),
                decreases entries@.len(),
            )
        )]
        while Self::merge_leaf_extent_right(entries, merge_index)? {}
        Ok(())
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => requires
            inserted_index <= old(entries)@.len(),
            crate::verification::leaf_entry_valid(new_extent),
            forall|i: int|
                0 <= i < old(entries)@.len() ==>
                    crate::verification::leaf_entry_valid(old(entries)@[i]),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            (leaf_blocks(final(entries)@)
                == leaf_blocks(old(entries)@.insert(inserted_index as int, new_extent))),
            ret == Ok(()),
            forall|i: int|
                0 <= i < final(entries)@.len() ==>
                    crate::verification::leaf_entry_valid(final(entries)@[i]),
        )
    )]
    fn insert_and_merge_leaf_extent(
        entries: &mut Vec<Ext4Extent>,
        inserted_index: usize,
        new_extent: Ext4Extent,
    ) -> Ext4Result<()> {
        let merge_index = if inserted_index > 0 {
            let left_index = inserted_index - 1;
            #[cfg(verus_only)]
            proof! {
                assert(entries@ == old(entries)@);
                assert((left_index as int) < entries@.len());
                assert(crate::verification::leaf_entry_valid(entries@[left_index as int]));
                assert(crate::verification::extent_len(entries@[left_index as int]) > 0);
                assert(crate::verification::extent_end_representable(entries@[left_index as int]));
                assert(crate::verification::extent_len(new_extent) > 0);
                assert(crate::verification::extent_end_representable(new_extent));
            }
            if let Some(merged_len) = merged_leaf_extent_len(entries[left_index], new_extent)? {
                // Sequential append is the common path. Merge it in place so
                // normalization does not insert and immediately remove a tail.
                #[cfg(verus_only)]
                proof! {
                    let left = entries@[left_index as int];
                    assert(crate::verification::merged_leaf_result(
                        left,
                        new_extent,
                        Ok(Some(merged_len)),
                    ));
                    assert(crate::verification::merge_conditions(left, new_extent));
                    assert(crate::verification::merge_mapping_preserved(
                        left,
                        new_extent,
                        merged_len,
                    ));
                }
                entries[left_index] = merged_leaf_extent(entries[left_index], merged_len);
                #[cfg(verus_only)]
                proof! {
                    let left = old(entries)@[left_index as int];
                    let merged = crate::verification::merged_extent_from(left, merged_len);
                    assert(crate::verification::merge_conditions(left, new_extent));
                    assert(crate::verification::merge_mapping_preserved(
                        left,
                        new_extent,
                        merged_len,
                    ));
                    assert(crate::verification::extent_len(merged) > 0);
                    assert(crate::verification::extent_end_representable(merged));
                    assert(crate::verification::leaf_entry_valid(merged));
                    assert(entries@ == old(entries)@.update(left_index as int, merged));
                    merge_verification::lemma_insert_merged_blocks(
                        old(entries)@, inserted_index as int, new_extent, merged_len,
                    );
                    assert forall|i: int|
                        0 <= i < entries@.len()
                        implies crate::verification::leaf_entry_valid(entries@[i]) by {
                        if i == left_index as int {
                            assert(entries@[i] == merged);
                        } else {
                            assert(entries@[i] == old(entries)@[i]);
                            assert(crate::verification::leaf_entry_valid(old(entries)@[i]));
                        }
                    }
                }
                left_index
            } else {
                entries.insert(inserted_index, new_extent);
                #[cfg(verus_only)]
                proof! {
                    assert(entries@ == old(entries)@.insert(inserted_index as int, new_extent));
                    old(entries)@.insert_ensures(inserted_index as int, new_extent);
                    assert forall|i: int|
                        0 <= i < entries@.len()
                        implies crate::verification::leaf_entry_valid(entries@[i]) by {
                        if i < inserted_index as int {
                            assert(entries@[i] == old(entries)@[i]);
                            assert(crate::verification::leaf_entry_valid(old(entries)@[i]));
                        } else if i == inserted_index as int {
                            assert(entries@[i] == new_extent);
                        } else {
                            assert(entries@[i] == old(entries)@[i - 1]);
                            assert(crate::verification::leaf_entry_valid(old(entries)@[i - 1]));
                        }
                    }
                }
                inserted_index
            }
        } else {
            entries.insert(inserted_index, new_extent);
            #[cfg(verus_only)]
            proof! {
                assert(entries@ == old(entries)@.insert(inserted_index as int, new_extent));
                old(entries)@.insert_ensures(inserted_index as int, new_extent);
                assert forall|i: int|
                    0 <= i < entries@.len()
                    implies crate::verification::leaf_entry_valid(entries@[i]) by {
                    if i < inserted_index as int {
                        assert(entries@[i] == old(entries)@[i]);
                        assert(crate::verification::leaf_entry_valid(old(entries)@[i]));
                    } else if i == inserted_index as int {
                        assert(entries@[i] == new_extent);
                    } else {
                        assert(entries@[i] == old(entries)@[i - 1]);
                        assert(crate::verification::leaf_entry_valid(old(entries)@[i - 1]));
                    }
                }
            }
            inserted_index
        };

        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    leaf_blocks(entries@)
                        == leaf_blocks(old(entries)@.insert(inserted_index as int, new_extent)),
                    forall|i: int|
                        0 <= i < entries@.len() ==>
                            crate::verification::leaf_entry_valid(entries@[i]),
                decreases entries@.len(),
            )
        )]
        while Self::merge_leaf_extent_right(entries, merge_index)? {}
        Ok(())
    }
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::extent_len(left) > 0,
            crate::verification::extent_len(right) > 0,
            crate::verification::extent_end_representable(left),
            crate::verification::extent_end_representable(right),
        ensures
            #[verifier::proof_note("extent_adjacent_merge")]
            crate::verification::merged_leaf_result(left, right, ret),
    )
)]
fn merged_leaf_extent_len(left: Ext4Extent, right: Ext4Extent) -> Ext4Result<Option<u16>> {
    let left_unwritten = left.is_unwritten();
    let right_unwritten = right.is_unwritten();
    if left_unwritten != right_unwritten {
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::extent_is_unwritten(left) == left_unwritten);
            assert(crate::verification::extent_is_unwritten(right) == right_unwritten);
            assert(!crate::verification::merge_conditions(left, right));
        }
        return Ok(None);
    }

    let left_len = left.len();
    let right_len = right.len();
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_extent_len_bound(left);
        crate::verification::lemma_extent_len_bound(right);
        assert(left_len == crate::verification::extent_len(left));
        assert(right_len == crate::verification::extent_len(right));
        assert(crate::verification::extent_is_unwritten(left) == left_unwritten);
        assert(crate::verification::extent_is_unwritten(right) == right_unwritten);
    }
    let Some(logical_end) = left.ee_block.checked_add(left_len) else {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::merge_conditions(left, right));
        }
        return Ok(None);
    };
    if logical_end != right.ee_block {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::merge_conditions(left, right));
        }
        return Ok(None);
    }

    let left_physical_start = left.start_block();
    let right_physical_start = right.start_block();
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_extent_physical_start_bound(left);
        crate::verification::lemma_extent_physical_start_bound(right);
        assert(left_physical_start == crate::verification::extent_physical_raw(left));
        assert(right_physical_start == crate::verification::extent_physical_raw(right));
        assert(left_physical_start as nat
            == crate::verification::extent_physical_start(left));
        assert(right_physical_start as nat
            == crate::verification::extent_physical_start(right));
        assert(left_physical_start as nat + left_len as nat <= u64::MAX as nat);
        assert(right_physical_start as nat + right_len as nat <= u64::MAX as nat);
    }
    let physical_end = left_physical_start + u64::from(left_len);
    if physical_end != right_physical_start {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::merge_conditions(left, right));
        }
        return Ok(None);
    }

    #[cfg(verus_only)]
    proof! {
        assert(left_len as nat + right_len as nat <= u32::MAX as nat);
        assert(left_len + right_len <= 65536u32);
    }
    let merged_len = left_len + right_len;
    let max_len = if left_unwritten {
        u32::from(Ext4Extent::EXT_UNINIT_MAX_LEN)
    } else {
        u32::from(Ext4Extent::EXT_INIT_MAX_LEN)
    };
    if merged_len > max_len {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::merge_conditions(left, right));
        }
        return Ok(None);
    }

    #[cfg(verus_only)]
    proof! {
        assert(crate::verification::merge_conditions(left, right));
    }
    match left.build_len_like(merged_len) {
        Some(raw_len) => {
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::extent_raw_is_unwritten(left.ee_len)
                    == left_unwritten);
                crate::verification::lemma_encode_len_properties(
                    merged_len,
                    left_unwritten,
                    Some(raw_len),
                );
                crate::verification::lemma_merge_raw_len(
                    left_len,
                    right_len,
                    left_unwritten,
                    raw_len,
                );
                assert(crate::verification::decode_extent_len(raw_len)
                    == crate::verification::extent_len(left)
                        + crate::verification::extent_len(right));
                crate::verification::lemma_merge_mapping_preserved(
                    left,
                    right,
                    raw_len,
                );
            }
            Ok(Some(raw_len))
        }
        None => {
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::extent_raw_is_unwritten(left.ee_len)
                    == left_unwritten);
                crate::verification::lemma_encode_len_properties(
                    merged_len,
                    left_unwritten,
                    None,
                );
                assert(crate::verification::extent_length_codec_accepts(
                    merged_len,
                    left_unwritten,
                ));
                assert(false);
            }
            Err(Ext4Error::corrupted().with_operation("extent:merge_length"))
        }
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
