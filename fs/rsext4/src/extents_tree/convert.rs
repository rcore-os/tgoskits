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
            (start, len),
            SplitMode::PrepareUnwrittenWrite,
            (None, None),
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
            (start, len),
            SplitMode::PrepareInitializedZero,
            (None, None),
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
        self.initialize_exact_recursive(block_dev, &mut root, start, len, (None, None))?;
        self.store_root_to_inode(&root)
    }

    fn split_extent_recursive<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        block_dev: &mut Jbd2Dev<B>,
        node: &mut ExtentNode,
        (start, len): (u32, u32),
        mode: SplitMode,
        (physical_node, upper): (Option<AbsoluteBN>, Option<u32>),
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
                let child_upper = super::parse::child_upper_bound(entries, position, upper);
                let mut child = self.read_child_node(
                    block_dev,
                    &child_index,
                    header.eh_depth - 1,
                    child_upper,
                )?;
                let child_split = self.split_extent_recursive(
                    fs,
                    block_dev,
                    &mut child,
                    (start, len),
                    mode,
                    (Some(child_block), child_upper),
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
        (physical_node, upper): (Option<AbsoluteBN>, Option<u32>),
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
                let child_upper = super::parse::child_upper_bound(entries, position, upper);
                let mut child =
                    self.read_child_node(block_dev, index, header.eh_depth - 1, child_upper)?;
                self.initialize_exact_recursive(
                    block_dev,
                    &mut child,
                    start,
                    len,
                    (Some(child_block), child_upper),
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
                forall|j: int| 0 <= j < position ==>
                    !crate::verification::extent_maps_block(entries@[j], start),
                len > 0,
                len <= 32767,
            decreases entries@.len() - position,
        )
    )]
    while position < entries.len() {
        let extent = entries[position];
        let selected_len = extent.len();
        let selected_end = extent.ee_block.saturating_add(selected_len);
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::leaf_entry_valid(entries@[position as int]));
            assert(selected_end as int == crate::verification::extent_logical_end(extent));
        }
        if extent.ee_block <= start && start < selected_end {
            #[cfg(verus_only)]
            proof! {
                crate::verification::lemma_extent_physical_start_bound(extent);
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
    let original_physical_start = original.start_block();
    let middle_unwritten = mode.middle_unwritten();
    #[cfg(verus_only)]
    proof! {
        assert(original_physical_start as nat
            == crate::verification::extent_physical_start(original));
    }
    let left_len = start - original.ee_block;
    let right_len = original_end - write_end;
    let middle_physical = original_physical_start + u64::from(left_len);
    // Only the start of each emitted record is encoded in 48 bits.
    let last_start = if right_len == 0 {
        middle_physical
    } else {
        middle_physical + u64::from(len)
    };
    if last_start > Ext4Extent::MAX_PHYSICAL_START {
        return Err(Ext4Error::corrupted().with_operation("extent:physical_overflow"));
    }
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_rewrite_lengths(original, start, len, mode, left_len, right_len);
    }
    let mut replacement = Vec::with_capacity(3);
    if left_len != 0 {
        replacement.push(build_extent_with_state(
            original.ee_block,
            original_physical_start,
            left_len,
            original_unwritten,
            "extent:rewrite_left",
        )?);
    }
    replacement.push(build_extent_with_state(
        start,
        middle_physical,
        len,
        middle_unwritten,
        "extent:rewrite_middle",
    )?);
    if right_len != 0 {
        replacement.push(build_extent_with_state(
            write_end,
            last_start,
            right_len,
            original_unwritten,
            "extent:rewrite_right",
        )?);
    }
    #[cfg(verus_only)]
    proof! {
        crate::verification::lemma_rewrite_segments(original, start, len, mode, replacement@);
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
    let Some(extent) = Ext4Extent::try_new(logical, physical, len, unwritten) else {
        return Err(Ext4Error::corrupted().with_operation(operation));
    };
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
                forall|j: int| 0 <= j < position ==>
                    entries@[j].ee_block != start || crate::verification::extent_len(entries@[j]) != len,
            decreases entries@.len() - position,
        )
    )]
    while position < entries.len() {
        let extent = entries[position];
        if extent.ee_block == start && extent.len() == len {
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::leaf_entry_valid(entries@[position as int]));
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

#[cfg(verus_only)]
verus! {

/// Only record starts are packed into 48 bits. A split can keep the last
/// representable start even if the last block of that record is higher.
pub(crate) fn witness_rewrite_physical_starts() {
    let max = Ext4Extent::MAX_PHYSICAL_START;
    let base = max - 2;
    let original = Ext4Extent::new(4, base, 0x8004);
    let mode = SplitMode::PrepareUnwrittenWrite;
    let split = rewrite_leaf_extents(original, 5, 1, mode);
    let suffix = rewrite_leaf_extents(original, 6, 2, mode);
    let invalid_right = rewrite_leaf_extents(original, 6, 1, mode);
    let invalid_middle = rewrite_leaf_extents(original, 7, 1, mode);
    proof {
        assert(invalid_right is Err && invalid_middle is Err);
        assert(split is Ok);
        assert(suffix is Ok);
        if let Ok(parts) = &split {
            assert(parts@.len() == 3);
            assert(crate::verification::rewrite_segment_at(parts@, original, 5, 1, mode, 2));
            assert(crate::verification::extent_physical_start(parts@[2]) == max);
            assert(crate::verification::extent_len(parts@[2]) == 2);
        }
        if let Ok(parts) = &suffix {
            assert(parts@.len() == 2);
            assert(crate::verification::rewrite_segment_at(parts@, original, 6, 2, mode, 1));
            assert(crate::verification::extent_physical_start(parts@[1]) == max);
        }
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::{Ext4Error, Ext4Extent, SplitMode, rewrite_leaf_extents};

    #[test]
    fn rewrite_checks_only_emitted_physical_starts() {
        let max = (1u64 << 48) - 1;
        let original = Ext4Extent::new_unwritten(4, max - 2, 4).unwrap();
        let mode = SplitMode::PrepareUnwrittenWrite;
        let split = rewrite_leaf_extents(original, 5, 1, mode).unwrap();
        assert_eq!(
            split.as_slice(),
            &[
                Ext4Extent::new(4, max - 2, 0x8001),
                Ext4Extent::new(5, max - 1, 0x8001),
                Ext4Extent::new(6, max, 0x8002),
            ]
        );
        assert_eq!(
            rewrite_leaf_extents(original, 6, 2, mode)
                .unwrap()
                .as_slice(),
            &[
                Ext4Extent::new(4, max - 2, 0x8002),
                Ext4Extent::new(6, max, 0x8002),
            ]
        );

        // The extra high bit belongs to the right segment, then to the middle.
        for start in [6, 7] {
            assert_eq!(
                rewrite_leaf_extents(original, start, 1, mode),
                Err(Ext4Error::corrupted().with_operation("extent:physical_overflow"))
            );
        }
    }
}
