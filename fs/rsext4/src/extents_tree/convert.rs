#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::{split::SplitInfo, *};

/// Metadata transition selected by the two preparation entry points.
#[cfg_attr(feature = "verus", verus_verify)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SplitMode {
    /// Split an unwritten extent while leaving the selected middle unwritten.
    PrepareUnwrittenWrite,
    /// Split an initialized extent and mark only the selected middle unwritten.
    PrepareInitializedZero,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl SplitMode {
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_prepare_mode")]
            (ret == crate::verification::split_mode_expected_unwritten(self))
        )
    )]
    fn expected_unwritten(self) -> bool {
        matches!(self, Self::PrepareUnwrittenWrite)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_prepare_mode")]
            (ret == crate::verification::split_mode_middle_unwritten(self))
        )
    )]
    fn middle_unwritten(self) -> bool {
        true
    }
}

impl<'a> ExtentTree<'a> {
    /// Splits an unwritten extent so `start..start + len` is represented by an
    /// exact, still-unwritten leaf entry. This is the metadata preparation
    /// phase performed before data I/O.
    pub(crate) fn prepare_unwritten_write<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        start: u32,
        len: u32,
    ) -> Ext4Result<()> {
        self.bind_geometry(&fs.superblock);
        if len == 0 || len > Ext4Extent::EXT_UNINIT_MAX_LEN.into() {
            return Err(Ext4Error::invalid_input().with_operation("extent:unwritten_length"));
        }
        start
            .checked_add(len)
            .ok_or_else(Ext4Error::file_too_large)?;

        let mut root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, block_dev.total_blocks(), true)?;
        let split = self.split_extent_recursive(
            fs,
            block_dev,
            &mut root,
            start,
            len,
            SplitMode::PrepareUnwrittenWrite,
            None,
        )?;
        match split {
            None => self.store_root_to_inode(&root),
            Some(right) => self.promote_split_root(fs, block_dev, root, right),
        }
    }

    /// Splits an initialized extent and marks the exact selected range
    /// unwritten without changing its physical allocation.
    pub(crate) fn prepare_initialized_zero<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        start: u32,
        len: u32,
    ) -> Ext4Result<()> {
        self.bind_geometry(&fs.superblock);
        if len == 0 || len > Ext4Extent::EXT_UNINIT_MAX_LEN.into() {
            return Err(Ext4Error::invalid_input().with_operation("extent:zero_length"));
        }
        start
            .checked_add(len)
            .ok_or_else(Ext4Error::file_too_large)?;

        let mut root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, block_dev.total_blocks(), true)?;
        let split = self.split_extent_recursive(
            fs,
            block_dev,
            &mut root,
            start,
            len,
            SplitMode::PrepareInitializedZero,
            None,
        )?;
        match split {
            None => self.store_root_to_inode(&root),
            Some(right) => self.promote_split_root(fs, block_dev, root, right),
        }
    }

    /// Marks an exact prepared unwritten extent initialized after its data I/O
    /// has completed successfully.
    pub(crate) fn finish_unwritten_write<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        start: u32,
        len: u32,
    ) -> Ext4Result<()> {
        let mut root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, block_dev.total_blocks(), true)?;
        self.initialize_exact_recursive(block_dev, &mut root, start, len, None)?;
        self.store_root_to_inode(&root)
    }

    #[allow(clippy::too_many_arguments)]
    fn split_extent_recursive<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        node: &mut ExtentNode,
        start: u32,
        len: u32,
        mode: SplitMode,
        physical_node: Option<AbsoluteBN>,
    ) -> Ext4Result<Option<SplitInfo>> {
        match node {
            ExtentNode::Leaf { header, entries } => {
                let (position, rewritten) =
                    rewrite_leaf_entry(entries.as_slice(), start, len, mode);
                let replacement = rewritten?;
                entries.splice(position..=position, replacement);
                header.eh_entries = u16::try_from(entries.len())
                    .map_err(|_| Ext4Error::corrupted().with_operation("extent:entry_overflow"))?;
                if entries.len() <= usize::from(header.eh_max) {
                    if let Some(block) = physical_node {
                        let disk_node = ExtentNode::Leaf {
                            header: *header,
                            entries: entries.clone(),
                        };
                        self.write_node_to_block(block_dev, block, &disk_node)?;
                    }
                    return Ok(None);
                }
                self.split_leaf_after_rewrite(fs, block_dev, header, entries, physical_node)
                    .map(Some)
            }
            ExtentNode::Index { header, entries } => {
                let partition = entries.partition_point(|index| index.ei_block <= start);
                let position = partition.saturating_sub(1);
                let child_index = entries
                    .get(position)
                    .copied()
                    .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:empty_index"))?;
                let child_block = AbsoluteBN::new(
                    (u64::from(child_index.ei_leaf_hi) << 32) | u64::from(child_index.ei_leaf_lo),
                );
                let mut child =
                    self.read_child_node(block_dev, &child_index, header.eh_depth - 1)?;
                let child_split = self.split_extent_recursive(
                    fs,
                    block_dev,
                    &mut child,
                    start,
                    len,
                    mode,
                    Some(child_block),
                )?;
                entries[position].ei_block = Self::get_node_start_block(&child);
                if let Some(split) = child_split {
                    let new_index = Ext4ExtentIdx {
                        ei_block: split.start_block,
                        ei_leaf_lo: split.phy_block.raw() as u32,
                        ei_leaf_hi: (split.phy_block.raw() >> 32) as u16,
                        ei_unused: 0,
                    };
                    let insert_at =
                        entries.partition_point(|index| index.ei_block < split.start_block);
                    entries.insert(insert_at, new_index);
                    header.eh_entries = u16::try_from(entries.len()).map_err(|_| {
                        Ext4Error::corrupted().with_operation("extent:index_overflow")
                    })?;
                }
                if entries.len() <= usize::from(header.eh_max) {
                    if let Some(block) = physical_node {
                        let disk_node = ExtentNode::Index {
                            header: *header,
                            entries: entries.clone(),
                        };
                        self.write_node_to_block(block_dev, block, &disk_node)?;
                    }
                    return Ok(None);
                }
                self.split_index_after_rewrite(fs, block_dev, header, entries, physical_node)
                    .map(Some)
            }
        }
    }

    fn split_leaf_after_rewrite<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        header: &mut Ext4ExtentHeader,
        entries: &mut Vec<Ext4Extent>,
        physical_node: Option<AbsoluteBN>,
    ) -> Ext4Result<SplitInfo> {
        let right_entries = entries.split_off(entries.len() / 2);
        header.eh_entries = entries.len() as u16;
        self.can_add_inode_sectors_for_block(fs)?;
        let right_block = fs.alloc_block(block_dev)?;
        self.add_inode_sectors_for_block(fs)?;
        let right_node = ExtentNode::Leaf {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: right_entries.len() as u16,
                eh_max: self.calc_block_eh_max(),
                eh_depth: 0,
                eh_generation: 0,
            },
            entries: right_entries,
        };
        self.write_node_to_block(block_dev, right_block, &right_node)?;
        if let Some(left_block) = physical_node {
            let left_node = ExtentNode::Leaf {
                header: *header,
                entries: entries.clone(),
            };
            self.write_node_to_block(block_dev, left_block, &left_node)?;
        }
        Ok(SplitInfo {
            start_block: Self::get_node_start_block(&right_node),
            phy_block: right_block,
        })
    }

    fn split_index_after_rewrite<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        header: &mut Ext4ExtentHeader,
        entries: &mut Vec<Ext4ExtentIdx>,
        physical_node: Option<AbsoluteBN>,
    ) -> Ext4Result<SplitInfo> {
        let right_entries = entries.split_off(entries.len() / 2);
        header.eh_entries = entries.len() as u16;
        self.can_add_inode_sectors_for_block(fs)?;
        let right_block = fs.alloc_block(block_dev)?;
        self.add_inode_sectors_for_block(fs)?;
        let right_node = ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: right_entries.len() as u16,
                eh_max: self.calc_block_eh_max(),
                eh_depth: header.eh_depth,
                eh_generation: 0,
            },
            entries: right_entries,
        };
        self.write_node_to_block(block_dev, right_block, &right_node)?;
        if let Some(left_block) = physical_node {
            let left_node = ExtentNode::Index {
                header: *header,
                entries: entries.clone(),
            };
            self.write_node_to_block(block_dev, left_block, &left_node)?;
        }
        Ok(SplitInfo {
            start_block: Self::get_node_start_block(&right_node),
            phy_block: right_block,
        })
    }

    fn promote_split_root<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        left_root: ExtentNode,
        right: SplitInfo,
    ) -> Ext4Result<()> {
        self.can_add_inode_sectors_for_block(fs)?;
        let left_block = fs.alloc_block(block_dev)?;
        self.add_inode_sectors_for_block(fs)?;
        self.write_node_to_block(block_dev, left_block, &left_root)?;
        let depth = left_root
            .header()
            .eh_depth
            .checked_add(1)
            .filter(|depth| *depth <= Self::MAX_DEPTH)
            .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:depth_overflow"))?;
        let root = ExtentNode::Index {
            header: Ext4ExtentHeader {
                eh_magic: Ext4ExtentHeader::EXT4_EXT_MAGIC,
                eh_entries: 2,
                eh_max: 4,
                eh_depth: depth,
                eh_generation: 0,
            },
            entries: vec![
                Ext4ExtentIdx {
                    ei_block: Self::get_node_start_block(&left_root),
                    ei_leaf_lo: left_block.raw() as u32,
                    ei_leaf_hi: (left_block.raw() >> 32) as u16,
                    ei_unused: 0,
                },
                Ext4ExtentIdx {
                    ei_block: right.start_block,
                    ei_leaf_lo: right.phy_block.raw() as u32,
                    ei_leaf_hi: (right.phy_block.raw() >> 32) as u16,
                    ei_unused: 0,
                },
            ],
        };
        self.store_root_to_inode(&root)
    }

    fn initialize_exact_recursive<B: BlockIo>(
        &self,
        block_dev: &mut Jbd2Dev<B>,
        node: &mut ExtentNode,
        start: u32,
        len: u32,
        physical_node: Option<AbsoluteBN>,
    ) -> Ext4Result<()> {
        match node {
            ExtentNode::Leaf { header, entries } => {
                let (position, initialized) =
                    initialize_prepared_leaf_entry(entries.as_slice(), start, len);
                entries[position] = initialized?;
                Self::merge_leaf_extent_neighbors(entries, position)?;
                header.eh_entries = u16::try_from(entries.len())
                    .map_err(|_| Ext4Error::corrupted().with_operation("extent:entry_overflow"))?;
                if let Some(block) = physical_node {
                    let disk_node = ExtentNode::Leaf {
                        header: *header,
                        entries: entries.clone(),
                    };
                    self.write_node_to_block(block_dev, block, &disk_node)?;
                }
                Ok(())
            }
            ExtentNode::Index { header, entries } => {
                let partition = entries.partition_point(|index| index.ei_block <= start);
                let position = partition.saturating_sub(1);
                let index = entries
                    .get(position)
                    .ok_or_else(|| Ext4Error::corrupted().with_operation("extent:empty_index"))?;
                let child_block = AbsoluteBN::new(
                    (u64::from(index.ei_leaf_hi) << 32) | u64::from(index.ei_leaf_lo),
                );
                let mut child = self.read_child_node(block_dev, index, header.eh_depth - 1)?;
                self.initialize_exact_recursive(
                    block_dev,
                    &mut child,
                    start,
                    len,
                    Some(child_block),
                )
            }
        }
    }
}

/// Selects the leaf entry whose logical range contains `start` and rewrites it
/// into the replacement segments built by [`rewrite_leaf_extents`].
///
/// This is the single production path used by `split_extent_recursive`: the
/// index loop is the explicit-index form of the previous `Iterator::position`
/// search and keeps the same predicate, the same first-match order and the
/// same error value.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::leaf_entries_ordered_nonoverlapping(entries@),
            forall|i: int|
                0 <= i < entries@.len() ==>
                    #[trigger] crate::verification::extent_representable_physical(entries@[i]),
            len > 0,
            len <= 32767,
        ensures
            #[verifier::proof_note("extent_leaf_rewrite_call_site")]
            crate::extents_tree::verification::rewrite_leaf_entry_result(
                entries@,
                ret.0,
                start,
                len,
                mode,
                ret.1,
            ),
    )
)]
fn rewrite_leaf_entry(
    entries: &[Ext4Extent],
    start: u32,
    len: u32,
    mode: SplitMode,
) -> (usize, Ext4Result<Vec<Ext4Extent>>) {
    let mut position = 0usize;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                0 <= position <= entries@.len(),
                crate::verification::leaf_entries_ordered_nonoverlapping(entries@),
                forall|i: int|
                    0 <= i < entries@.len() ==>
                        #[trigger] crate::verification::extent_representable_physical(entries@[i]),
                len > 0,
                len <= 32767,
            decreases entries@.len() - position,
        )
    )]
    while position < entries.len() {
        let extent = entries[position];
        let selected_len = extent.len();
        let selected_end = extent.ee_block.saturating_add(selected_len);
        if extent.ee_block <= start && start < selected_end {
            #[cfg(verus_only)]
            proof! {
                assert(0 <= (position as int));
                assert((position as int) < entries@.len());
                assert(entries@[position as int] == extent);
                assert(crate::verification::leaf_entry_valid(entries@[position as int]));
                assert(crate::verification::extent_representable_physical(entries@[position as int]));
                assert(crate::verification::leaf_entry_valid(extent));
                assert(crate::verification::extent_representable_physical(extent));
                assert(crate::verification::extent_len(extent) > 0);
                assert(crate::verification::extent_end_representable(extent));
                assert(crate::verification::extent_physical_start(extent)
                    <= 0x0000_FFFF_FFFF_FFFF);
                assert(selected_len == crate::verification::extent_len(extent));
                assert((extent.ee_block as int) + (selected_len as int) <= (u32::MAX as int));
                assert((selected_end as int)
                    == (extent.ee_block as int) + (selected_len as int));
                assert(crate::verification::extent_logical_end(extent)
                    == (extent.ee_block as int)
                        + (crate::verification::extent_len(extent) as int));
                assert(extent.ee_block <= start);
                assert((start as int) < crate::verification::extent_logical_end(extent));
                assert(len > 0);
                assert(len <= 32767);
                assert(crate::verification::rewrite_prefix_selected(extent, start, len));
            }
            let rewritten = rewrite_leaf_extents(extent, start, len, mode);
            return (position, rewritten);
        }
        position += 1;
    }
    (
        position,
        Err(Ext4Error::invalid_input().with_operation("extent:unwritten_missing")),
    )
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires crate::verification::rewrite_prefix_selected(original, start, len),
        ensures
            #[verifier::proof_note("extent_leaf_rewrite")]
            crate::verification::rewrite_leaf_result(
                original,
                start,
                len,
                mode,
                ret,
            ),
    )
)]
fn rewrite_leaf_extents(
    original: Ext4Extent,
    start: u32,
    len: u32,
    mode: SplitMode,
) -> Ext4Result<Vec<Ext4Extent>> {
    let original_len = original.len();
    let original_unwritten = original.is_unwritten();
    let expected_unwritten = mode.expected_unwritten();
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_extent_len_bound(original);
        crate::verification::lemma_extent_physical_start_bound(original);
        assert(original_len == crate::verification::extent_len(original));
        assert(original_unwritten == crate::verification::extent_is_unwritten(original));
        assert(expected_unwritten
            == crate::verification::split_mode_expected_unwritten(mode));
    }
    if original_unwritten != expected_unwritten {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::rewrite_conditions(original, start, len, mode));
        }
        return Err(Ext4Error::invalid_input().with_operation("extent:rewrite_state"));
    }
    let Some(original_end) = original.ee_block.checked_add(original_len) else {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::extent_end_representable(original));
        }
        return Err(Ext4Error::corrupted().with_operation("extent:logical_overflow"));
    };
    let Some(write_end) = start.checked_add(len) else {
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::extent_end_representable(original));
            assert((start as int + len as int) > u32::MAX as int);
            assert(!crate::verification::rewrite_conditions(original, start, len, mode));
        }
        return Err(Ext4Error::file_too_large());
    };
    if write_end > original_end {
        #[cfg(verus_only)]
        proof! {
            assert(!crate::verification::rewrite_conditions(original, start, len, mode));
        }
        return Err(Ext4Error::invalid_input().with_operation("extent:unwritten_crossing"));
    }
    if original_len == 0 {
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::extent_len(original) > 0);
            assert(false);
        }
        return Err(Ext4Error::corrupted().with_operation("extent:logical_overflow"));
    }
    let original_physical_start = original.start_block();
    let middle_unwritten = mode.middle_unwritten();
    #[cfg(verus_only)]
    proof! {
        assert(original_physical_start == crate::verification::extent_physical_raw(original));
        assert(original_physical_start as nat
            == crate::verification::extent_physical_start(original));
        assert(original_physical_start as nat + original_len as nat <= u64::MAX as nat);
        assert(original_physical_start as nat + original_len as nat >= 1);
        assert(middle_unwritten
            == crate::verification::split_mode_middle_unwritten(mode));
    }
    let last_physical = original_physical_start + u64::from(original_len) - 1;
    if last_physical > 0x0000_FFFF_FFFF_FFFF {
        #[cfg(verus_only)]
        proof! {
            assert(last_physical as nat
                == crate::verification::extent_physical_start(original) + original_len as nat - 1);
            assert(!crate::verification::rewrite_conditions(original, start, len, mode));
        }
        return Err(Ext4Error::corrupted().with_operation("extent:physical_overflow"));
    }
    #[cfg(verus_only)]
    proof! {
        assert(original_end as int == crate::verification::extent_logical_end(original));
        assert(write_end as int == start as int + len as int);
        assert(crate::verification::rewrite_conditions(original, start, len, mode));
    }

    let mut replacement = Vec::with_capacity(3);
    #[cfg(verus_only)]
    proof! {
        assert(original.ee_block <= start);
        assert((start as int) < crate::verification::extent_logical_end(original));
    }
    let left_len = start - original.ee_block;
    #[cfg(verus_only)]
    proof! {
        assert(left_len as int == start as int - original.ee_block as int);
        assert(left_len < original_len);
        assert(left_len <= 32767u32);
    }
    #[cfg(verus_only)]
    let mut left_extent: Option<Ext4Extent> = None;
    if left_len != 0 {
        #[cfg(verus_only)]
        proof! {
            assert(original_physical_start as nat
                == crate::verification::extent_physical_start(original));
            assert(crate::verification::extent_length_codec_accepts(
                left_len,
                original_unwritten,
            ));
        }
        let extent = build_extent_with_state(
            original.ee_block,
            original_physical_start,
            left_len,
            original_unwritten,
            "extent:rewrite_left",
        )?;
        #[cfg(verus_only)]
        proof! {
            assert(extent.ee_block == original.ee_block);
            assert(crate::verification::extent_len(extent) == left_len);
            assert(crate::verification::extent_physical_start(extent)
                == crate::verification::extent_physical_start(original));
            assert(crate::verification::extent_is_unwritten(extent)
                == crate::verification::extent_is_unwritten(original));
            assert(extent.ee_block as int + crate::verification::extent_len(extent) as int
                == start as int);
            assert(crate::verification::extent_end_representable(extent));
        }
        #[cfg(verus_only)]
        {
            left_extent = Some(extent);
        }
        replacement.push(extent);
    }
    let middle_physical = original_physical_start + u64::from(left_len);
    #[cfg(verus_only)]
    proof! {
        assert(middle_physical as nat
            == crate::verification::extent_physical_start(original) + left_len as nat);
        assert(middle_physical <= 0x0000_FFFF_FFFF_FFFF);
        assert(crate::verification::extent_length_codec_accepts(len, middle_unwritten));
    }
    let middle_extent = build_extent_with_state(
        start,
        middle_physical,
        len,
        middle_unwritten,
        "extent:rewrite_middle",
    )?;
    #[cfg(verus_only)]
    proof! {
        assert(middle_extent.ee_block == start);
        assert(crate::verification::extent_len(middle_extent) == len);
        assert(crate::verification::extent_physical_start(middle_extent)
            == crate::verification::extent_physical_start(original) + left_len as nat);
        assert(crate::verification::extent_is_unwritten(middle_extent)
            == crate::verification::split_mode_middle_unwritten(mode));
        assert(crate::verification::extent_end_representable(middle_extent));
    }
    replacement.push(middle_extent);
    let right_len = original_end - write_end;
    #[cfg(verus_only)]
    proof! {
        assert(original_end as int == crate::verification::extent_logical_end(original));
        assert(write_end as int == start as int + len as int);
        assert(left_len as int == start as int - original.ee_block as int);
        assert(right_len as int == crate::verification::extent_logical_end(original)
            - (start as int + len as int));
        assert(right_len as int == original.ee_block as int
            + crate::verification::extent_len(original) as int
            - (start as int + len as int));
    }
    #[cfg(verus_only)]
    let mut right_extent: Option<Ext4Extent> = None;
    if right_len != 0 {
        #[cfg(verus_only)]
        proof! {
            assert((left_len as int) + (len as int)
                < (crate::verification::extent_len(original) as int));
            assert(middle_physical as nat + len as nat
                <= original_physical_start as nat + original_len as nat - 1);
            assert(middle_physical as nat + len as nat <= 0x0000_FFFF_FFFF_FFFF);
            assert(right_len <= 32767u32);
            assert(crate::verification::extent_length_codec_accepts(
                right_len,
                original_unwritten,
            ));
        }
        let right_physical = middle_physical + u64::from(len);
        let extent = build_extent_with_state(
            write_end,
            right_physical,
            right_len,
            original_unwritten,
            "extent:rewrite_right",
        )?;
        #[cfg(verus_only)]
        proof! {
            assert(extent.ee_block == write_end);
            assert(crate::verification::extent_len(extent) == right_len);
            assert(crate::verification::extent_physical_start(extent)
                == crate::verification::extent_physical_start(original)
                    + left_len as nat + len as nat);
            assert(crate::verification::extent_is_unwritten(extent)
                == crate::verification::extent_is_unwritten(original));
            assert(extent.ee_block as int + crate::verification::extent_len(extent) as int
                == crate::verification::extent_logical_end(original));
            assert(crate::verification::extent_end_representable(extent));
        }
        #[cfg(verus_only)]
        {
            right_extent = Some(extent);
        }
        replacement.push(extent);
    }

    #[cfg(verus_only)]
    proof! {
        assert(replacement@.len() as int
            == 1 + (if left_len != 0 { 1int } else { 0int })
                + (if right_len != 0 { 1int } else { 0int }));
        assert(crate::verification::rewrite_segments_count(
            original,
            start,
            len,
            replacement@.len() as int,
        ));
        if left_len == 0 {
            if right_len == 0 {
                assert(replacement@.len() == 1);
                assert(replacement@[0] == middle_extent);
            } else {
                assert(replacement@.len() == 2);
                assert(replacement@[0] == middle_extent);
                assert(right_extent is Some);
                assert(replacement@[1] == right_extent->0);
            }
        } else {
            if right_len == 0 {
                assert(replacement@.len() == 2);
                assert(left_extent is Some);
                assert(replacement@[0] == left_extent->0);
                assert(replacement@[1] == middle_extent);
            } else {
                assert(replacement@.len() == 3);
                assert(left_extent is Some);
                assert(right_extent is Some);
                assert(replacement@[0] == left_extent->0);
                assert(replacement@[1] == middle_extent);
                assert(replacement@[2] == right_extent->0);
            }
        }
        assert forall|i: int|
            if 0 <= i < replacement@.len() {
                crate::verification::rewrite_segment_at(
                    replacement@,
                    original,
                    start,
                    len,
                    mode,
                    i,
                )
            } else {
                true
            } by {
            let segments: Seq<Ext4Extent> = replacement@;
            if 0 <= i && i < segments.len() {
            if left_len == 0 {
                if right_len == 0 {
                    assert(segments.len() == 1);
                    assert(i == 0);
                    assert(segments[0] == middle_extent);
                    assert(segments[i].ee_block == start);
                    assert(crate::verification::extent_len(segments[i]) == len);
                    assert(crate::verification::extent_physical_start(segments[i])
                        == crate::verification::extent_physical_start(original));
                    assert(crate::verification::extent_is_unwritten(segments[i])
                        == crate::verification::split_mode_middle_unwritten(mode));
                    assert(crate::verification::extent_end_representable(segments[i]));
                } else {
                    assert(segments.len() == 2);
                    if i == 0 {
                        assert(segments[0] == middle_extent);
                        assert(segments[i].ee_block == start);
                        assert(crate::verification::extent_len(segments[i]) == len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original));
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::split_mode_middle_unwritten(mode));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    } else {
                        assert(i == 1);
                        assert(right_extent is Some);
                        assert(segments[1] == right_extent->0);
                        assert(segments[i].ee_block == write_end);
                        assert(crate::verification::extent_len(segments[i]) == right_len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original)
                                + len as nat);
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::extent_is_unwritten(original));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    }
                }
            } else {
                if right_len == 0 {
                    assert(segments.len() == 2);
                    if i == 0 {
                        assert(left_extent is Some);
                        assert(segments[0] == left_extent->0);
                        assert(segments[i].ee_block == original.ee_block);
                        assert(crate::verification::extent_len(segments[i]) == left_len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original));
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::extent_is_unwritten(original));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    } else {
                        assert(i == 1);
                        assert(segments[1] == middle_extent);
                        assert(segments[i].ee_block == start);
                        assert(crate::verification::extent_len(segments[i]) == len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original)
                                + left_len as nat);
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::split_mode_middle_unwritten(mode));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    }
                } else {
                    assert(segments.len() == 3);
                    if i == 0 {
                        assert(left_extent is Some);
                        assert(segments[0] == left_extent->0);
                        assert(segments[i].ee_block == original.ee_block);
                        assert(crate::verification::extent_len(segments[i]) == left_len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original));
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::extent_is_unwritten(original));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    } else if i == 1 {
                        assert(segments[1] == middle_extent);
                        assert(segments[i].ee_block == start);
                        assert(crate::verification::extent_len(segments[i]) == len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original)
                                + left_len as nat);
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::split_mode_middle_unwritten(mode));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    } else {
                        assert(i == 2);
                        assert(right_extent is Some);
                        assert(segments[2] == right_extent->0);
                        assert(segments[i].ee_block == write_end);
                        assert(crate::verification::extent_len(segments[i]) == right_len);
                        assert(crate::verification::extent_physical_start(segments[i])
                            == crate::verification::extent_physical_start(original)
                                + left_len as nat + len as nat);
                        assert(crate::verification::extent_is_unwritten(segments[i])
                            == crate::verification::extent_is_unwritten(original));
                        assert(crate::verification::extent_end_representable(segments[i]));
                    }
                }
            }
            assert(crate::verification::rewrite_segment_at(
                segments,
                original,
                start,
                len,
                mode,
                i,
            ));
            }
        };
        crate::verification::lemma_rewrite_mapping_preserved(
            original,
            start,
            len,
            mode,
            replacement@,
        );
    }
    Ok(replacement)
}

#[cfg_attr(
    feature = "verus",
    verus_spec(ret => ensures
        #[verifier::proof_note("extent_segment_construction")]
        crate::verification::build_extent_result(
            logical,
            physical,
            len,
            unwritten,
            ret,
        )
    )
)]
fn build_extent_with_state(
    logical: u32,
    physical: u64,
    len: u32,
    unwritten: bool,
    operation: &'static str,
) -> Ext4Result<Ext4Extent> {
    if physical > 0x0000_FFFF_FFFF_FFFF {
        return Err(Ext4Error::corrupted().with_operation(operation));
    }
    let Some(raw_len) = Ext4Extent::encode_len(len, unwritten) else {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_encode_len_properties(len, unwritten, None);
        }
        return Err(Ext4Error::corrupted().with_operation(operation));
    };
    let extent = Ext4Extent::new(logical, physical, raw_len);
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_encode_len_properties(len, unwritten, Some(raw_len));
        crate::verification::lemma_constructed_physical_start(extent, physical);
    }
    Ok(extent)
}

/// Selects the prepared leaf entry that exactly covers `start..start + len`
/// and marks it initialized through [`initialize_prepared_extent`].
///
/// This is the single production path used by `initialize_exact_recursive`:
/// the index loop is the explicit-index form of the previous
/// `Iterator::position` search and keeps the same predicate, the same
/// first-match order and the same error value.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            crate::verification::leaf_entries_ordered_nonoverlapping(entries@),
        ensures
            #[verifier::proof_note("extent_prepared_finish_call_site")]
            crate::extents_tree::verification::initialize_prepared_leaf_entry_result(
                entries@,
                ret.0,
                start,
                len,
                ret.1,
            ),
    )
)]
fn initialize_prepared_leaf_entry(
    entries: &[Ext4Extent],
    start: u32,
    len: u32,
) -> (usize, Ext4Result<Ext4Extent>) {
    let mut position = 0usize;
    #[cfg_attr(
        all(feature = "verus", verus_only),
        verus_spec(
            invariant
                0 <= position <= entries@.len(),
                crate::verification::leaf_entries_ordered_nonoverlapping(entries@),
            decreases entries@.len() - position,
        )
    )]
    while position < entries.len() {
        let extent = entries[position];
        if extent.ee_block == start && extent.len() == len {
            #[cfg(verus_only)]
            proof! {
                assert(0 <= (position as int));
                assert((position as int) < entries@.len());
                assert(entries@[position as int] == extent);
                assert(crate::verification::leaf_entry_valid(entries@[position as int]));
                assert(crate::verification::leaf_entry_valid(extent));
                assert(crate::verification::extent_end_representable(extent));
            }
            let initialized = initialize_prepared_extent(extent, start, len);
            return (position, initialized);
        }
        position += 1;
    }
    (
        position,
        Err(Ext4Error::corrupted().with_operation("extent:prepared_range_missing")),
    )
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires crate::verification::extent_end_representable(original),
        ensures
            #[verifier::proof_note("extent_prepared_finish")]
            crate::verification::initialize_prepared_result(
            original,
            start,
            len,
            ret,
        )
    )
)]
fn initialize_prepared_extent(
    original: Ext4Extent,
    start: u32,
    len: u32,
) -> Ext4Result<Ext4Extent> {
    let original_len = original.len();
    if original.ee_block != start || original_len != len {
        return Err(Ext4Error::corrupted().with_operation("extent:prepared_range_missing"));
    }
    let original_unwritten = original.is_unwritten();
    if !original_unwritten {
        return Err(Ext4Error::corrupted().with_operation("extent:prepared_range_initialized"));
    }
    #[cfg(verus_only)]
    proof! {
        assert(original_unwritten == crate::verification::extent_raw_is_unwritten(original.ee_len));
        assert(original.ee_len > 0x8000u16);
        assert(original.ee_len <= 0xffffu16);
        assert(original_len == (original.ee_len - 0x8000u16) as u32);
        assert(1 <= original_len <= 32767);
        assert(crate::verification::extent_length_codec_accepts(len, false));
    }
    let Some(raw_len) = Ext4Extent::encode_len(len, false) else {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_encode_len_properties(len, false, None);
        }
        return Err(Ext4Error::corrupted().with_operation("extent:initialized_length"));
    };
    let mut initialized = original;
    initialized.ee_len = raw_len;
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_encode_len_properties(len, false, Some(raw_len));
        assert(initialized.ee_block == start);
        assert(crate::verification::extent_len(initialized) == len);
        assert(crate::verification::extent_physical_start(initialized)
            == crate::verification::extent_physical_start(original));
        assert(!crate::verification::extent_is_unwritten(initialized));
        assert(crate::verification::extent_end_representable(initialized));
    }
    Ok(initialized)
}
