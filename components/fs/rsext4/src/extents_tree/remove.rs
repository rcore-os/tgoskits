use core::ops::Range;

#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::{parse::child_upper_bound, *};
#[cfg(verus_only)]
use crate::verification as spec;

impl<'a> ExtentTree<'a> {
    /// Removes an allocated logical extent range from the tree.
    ///
    /// The algorithm first validates that the requested range maps to real
    /// extents, then walks the tree again to free blocks and rewrite touched
    /// leaf/index nodes, and finally collapses degenerate root states back into
    /// the inode-inline form when possible.
    pub fn remove_extent<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        deleted_ext: Ext4Extent,
        block_dev: &mut Jbd2Dev<B>,
    ) -> Ext4Result<()> {
        self.bind_geometry(&fs.superblock);
        let mut cursor = RemovalCursor {
            logical: deleted_ext.ee_block,
            remaining: deleted_ext.len(),
        };
        if cursor.remaining == 0 {
            return Ok(());
        }

        let mut root = self.load_root_from_inode()?;
        self.validate_node(&root, None, None, block_dev.total_blocks(), true)?;

        // Check the whole span before releasing anything. Only the last cut
        // can leave a suffix whose physical start needs a new encoding.
        let mut check = cursor;
        while check.remaining > 0 {
            let extent = self
                .find_at_or_after_in_node(block_dev, &root, check.logical, None)?
                .ok_or_else(Ext4Error::invalid_input)?;
            let cut = check.take_from(&extent);
            if cut.end < extent.ee_block + extent.len() {
                retained_suffix(&extent, cut.end)?;
            }
        }

        // Check splits against the same inline capacity used at writeback.
        root.header_mut().eh_max = self.inline_eh_max_for_node(&root);
        while cursor.remaining > 0 {
            if !self.remove_next(fs, block_dev, &mut root, &mut cursor, None, None)? {
                return Err(Ext4Error::invalid_input());
            }
        }

        // Collapse a one-child root back into the inode when it fits.
        match &root {
            ExtentNode::Leaf { .. } => self.store_root_to_inode(&root),
            ExtentNode::Index { header, entries } => {
                if entries.is_empty() {
                    let mut hdr = Ext4ExtentHeader::new();
                    hdr.eh_magic = Ext4ExtentHeader::EXT4_EXT_MAGIC;
                    hdr.eh_depth = 0;
                    hdr.eh_entries = 0;
                    hdr.eh_max = ((15usize * 4usize).saturating_sub(Ext4ExtentHeader::disk_size())
                        / Ext4Extent::disk_size()) as u16;
                    let empty_root = ExtentNode::Leaf {
                        header: hdr,
                        entries: Vec::new(),
                    };
                    return self.store_root_to_inode(&empty_root);
                }

                if entries.len() == 1 {
                    let child_phy = AbsoluteBN::new(
                        ((entries[0].ei_leaf_hi as u64) << 32) | (entries[0].ei_leaf_lo as u64),
                    );
                    let child_node = self.read_child_node(
                        block_dev,
                        &entries[0],
                        header.eh_depth - 1,
                        child_upper_bound(entries, 0, None),
                    )?;

                    if self.collapse_external_root_child(fs, block_dev, child_phy, child_node)? {
                        return Ok(());
                    }
                }

                self.store_root_to_inode(&root)
            }
        }
    }

    /// Removes one allocated fragment, returning false if this subtree ends
    /// before the cursor. Repair the affected parent keys on the way back up.
    fn remove_next<B: BlockIo>(
        &mut self,
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        node: &mut ExtentNode,
        cursor: &mut RemovalCursor,
        physical_node: Option<AbsoluteBN>,
        upper: Option<u32>,
    ) -> Ext4Result<bool> {
        match node {
            ExtentNode::Leaf { header, entries } => {
                let pos = entries.partition_point(|e| e.ee_block + e.len() <= cursor.logical);
                let Some(extent) = entries.get(pos) else {
                    return Ok(false);
                };
                let cut = cursor.take_from(extent);
                let count = cut.end - cut.start;
                let first = AbsoluteBN::new(extent.start_block())
                    .checked_add(cut.start - extent.ee_block)?;
                self.can_sub_inode_sectors_for_blocks(fs, u64::from(count))?;
                rewrite_leaf_entry(entries, pos, cut, usize::from(header.eh_max))?;
                header.eh_entries = entries.len() as u16;

                // Even an empty external leaf must stop referencing its data
                // before those blocks are freed. Its parent detaches it next.
                if let Some(block) = physical_node {
                    self.write_node_to_block(dev, block, node)?;
                }
                for offset in 0..count {
                    fs.free_block(dev, first.checked_add(offset)?)?;
                    self.sub_inode_sectors_for_block(fs)?;
                }
                Ok(true)
            }
            ExtentNode::Index { header, entries } => {
                let mut pos = entries
                    .partition_point(|index| index.ei_block <= cursor.logical)
                    .saturating_sub(1);
                while let Some(index) = entries.get(pos) {
                    let bound = child_upper_bound(entries, pos, upper);
                    let mut child = self.read_child_node(dev, index, header.eh_depth - 1, bound)?;
                    let block = AbsoluteBN::new(
                        (u64::from(index.ei_leaf_hi) << 32) | u64::from(index.ei_leaf_lo),
                    );
                    if !self.remove_next(fs, dev, &mut child, cursor, Some(block), bound)? {
                        pos += 1;
                        continue;
                    }

                    let first_key = match &child {
                        ExtentNode::Leaf { entries, .. } => entries.first().map(|e| e.ee_block),
                        ExtentNode::Index { entries, .. } => entries.first().map(|e| e.ei_block),
                    };
                    if let Some(key) = first_key {
                        entries[pos].ei_block = key;
                    } else {
                        self.can_sub_inode_sectors_for_blocks(fs, 1)?;
                        entries.remove(pos);
                        header.eh_entries = entries.len() as u16;
                        dev.forget_detached_metadata(block)?;
                        fs.free_block(dev, block)?;
                        self.sub_inode_sectors_for_block(fs)?;
                    }

                    // An empty index cannot be serialized. Its parent removes
                    // it, or the root is converted to an empty inline leaf.
                    if let Some(block) = physical_node
                        && !entries.is_empty()
                    {
                        self.write_node_to_block(dev, block, node)?;
                    }
                    return Ok(true);
                }
                Ok(false)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct RemovalCursor {
    logical: u32,
    remaining: u32,
}

impl RemovalCursor {
    /// The caller selected a validated extent covering or following `logical`.
    /// Skip holes without counting them against the allocated block request.
    fn take_from(&mut self, extent: &Ext4Extent) -> Range<u32> {
        let start = self.logical.max(extent.ee_block);
        let available = extent.len() - (start - extent.ee_block);
        let count = self.remaining.min(available);
        self.logical = start + count;
        self.remaining -= count;
        start..self.logical
    }
}

/// Encode both retained pieces before changing the original leaf. Each piece
/// stays inside the old logical range, so no other entries need reordering.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires
            pos < old(entries)@.len() <= capacity,
            spec::leaf_entry_valid(old(entries)@[pos as int]),
            old(entries)@[pos as int].ee_block <= cut.start < cut.end,
            cut.end <= spec::extent_logical_end(old(entries)@[pos as int]),
        ensures
            #[verifier::proof_note("extent_removal_encoding")]
            spec::removal_encoding_result(
                old(entries)@, pos, cut.start, cut.end, capacity, final(entries)@, ret,
            ),
    )
)]
fn rewrite_leaf_entry(
    entries: &mut Vec<Ext4Extent>,
    pos: usize,
    cut: Range<u32>,
    capacity: usize,
) -> Ext4Result<()> {
    let original = &entries[pos];
    #[cfg(verus_only)]
    proof! {
        assert(pos < entries.len());
        spec::lemma_extent_len_bound(*original);
        spec::lemma_extent_physical_start_bound(*original);
    }
    let left = if cut.start > original.ee_block {
        let len = cut.start - original.ee_block;
        let Some(piece) = original.with_range(original.ee_block, original.start_block(), len)
        else {
            return Err(Ext4Error::corrupted());
        };
        Some(piece)
    } else {
        None
    };
    let right = if cut.end < original.ee_block + original.len() {
        Some(retained_suffix(original, cut.end)?)
    } else {
        None
    };
    match (left, right) {
        (None, None) => {
            entries.remove(pos);
        }
        (Some(piece), None) | (None, Some(piece)) => entries[pos] = piece,
        (Some(left), Some(right)) => {
            // Only a middle cut needs another on-disk slot. An inline root
            // is serialized after the caller releases the removed blocks.
            if entries.len() >= capacity {
                return Err(Ext4Error::corrupted().with_operation("extent:node_capacity"));
            }
            entries[pos] = left;
            entries.insert(pos + 1, right);
        }
    }
    Ok(())
}

/// A cut inside a validated extent always leaves an encodable length. Only
/// the first physical block of the retained suffix needs a new range check.
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires original.ee_block < start < spec::extent_logical_end(*original),
        ensures
            #[verifier::proof_note("extent_removal_encoding")]
            spec::retained_suffix_result(*original, start, ret),
    )
)]
fn retained_suffix(original: &Ext4Extent, start: u32) -> Ext4Result<Ext4Extent> {
    #[cfg(verus_only)]
    proof! {
        spec::lemma_extent_len_bound(*original);
        spec::lemma_extent_physical_start_bound(*original);
    }
    let offset = start - original.ee_block;
    let physical = original.start_block() + u64::from(offset);
    match original.with_range(start, physical, original.len() - offset) {
        Some(suffix) => Ok(suffix),
        None => Err(Ext4Error::corrupted().with_operation("extent:physical_overflow")),
    }
}

#[cfg(verus_only)]
verus! {

/// The same cut end is checked with and without a retained left piece. No
/// partial update may survive either a zero or a nonzero truncated low part.
pub(crate) fn witness_removal_encoding() {
    let original = Ext4Extent::new(4, Ext4Extent::MAX_PHYSICAL_START - 1, 0x8004);
    let mut entries = Vec::new();
    entries.push(original);
    let trim = rewrite_leaf_entry(&mut entries, 0, 4..6, 2);
    assert(trim is Err && entries@ == seq![original]);
    let middle = rewrite_leaf_entry(&mut entries, 0, 5..7, 2);
    assert(middle is Err && entries@ == seq![original]);
    let fits = retained_suffix(&original, 5);
    assert(fits is Ok);
    assert(spec::extent_physical_start(fits->Ok_0) == Ext4Extent::MAX_PHYSICAL_START);

    let mapped = Ext4Extent::new(4, 30, 4);
    let mut full = Vec::new();
    full.push(mapped);
    let split = rewrite_leaf_entry(&mut full, 0, 5..6, 1);
    assert(split is Err && full@ == seq![mapped]);
    let edge = rewrite_leaf_entry(&mut full, 0, 4..6, 1);
    assert(edge is Ok && full@.len() == 1);
}

} // verus!

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::{vec, vec::Vec};
    use core::cell::Cell;

    use super::*;
    use crate::{
        blockdev::{BlockIo, Jbd2Dev},
        bmalloc::AbsoluteBN,
        cache::bitmap::CacheKey,
        config::BLOCK_SIZE,
        error::{Ext4Error, Ext4Result},
        ext4::{Ext4FileSystem, mkfs},
        superblock::Ext4Superblock,
    };

    struct MemBlockDev {
        data: Vec<u8>,
        total_blocks: u64,
        now: Cell<i64>,
    }

    impl MemBlockDev {
        fn new(total_blocks: u64) -> Self {
            let size = total_blocks as usize * BLOCK_SIZE;
            Self {
                data: vec![0u8; size],
                total_blocks,
                now: Cell::new(1_700_000_000),
            }
        }
    }

    impl BlockIo for MemBlockDev {
        fn write(
            &mut self,
            buffer: &[u8],
            block_id: crate::io::SectorId,
            count: u32,
        ) -> Ext4Result<()> {
            let block_size = BLOCK_SIZE;
            let required = block_size * count as usize;
            if buffer.len() < required {
                return Err(Ext4Error::buffer_too_small(buffer.len(), required));
            }
            let start = block_id.as_usize()? * block_size;
            let end = start + required;
            if end > self.data.len() {
                return Err(Ext4Error::block_out_of_range(
                    block_id.to_u32()?,
                    self.total_blocks,
                ));
            }
            self.data[start..end].copy_from_slice(&buffer[..required]);
            Ok(())
        }

        fn read(
            &mut self,
            buffer: &mut [u8],
            block_id: crate::io::SectorId,
            count: u32,
        ) -> Ext4Result<()> {
            let block_size = BLOCK_SIZE;
            let required = block_size * count as usize;
            if buffer.len() < required {
                return Err(Ext4Error::buffer_too_small(buffer.len(), required));
            }
            let start = block_id.as_usize()? * block_size;
            let end = start + required;
            if end > self.data.len() {
                return Err(Ext4Error::block_out_of_range(
                    block_id.to_u32()?,
                    self.total_blocks,
                ));
            }
            buffer[..required].copy_from_slice(&self.data[start..end]);
            Ok(())
        }

        fn geometry(&self) -> crate::io::DeviceGeometry {
            crate::io::DeviceGeometry::new(BLOCK_SIZE as u32, self.total_blocks)
        }

        fn capabilities(&self) -> crate::io::DeviceCapabilities {
            crate::io::DeviceCapabilities {
                read_only: { false },

                flush: true,

                ..crate::io::DeviceCapabilities::default()
            }
        }

        fn flush(&mut self) -> crate::Ext4Result<()> {
            Ok(())
        }
    }

    impl crate::runtime::Clock for MemBlockDev {
        fn now(&self) -> Ext4Result<Ext4Timestamp> {
            let sec = self.now.get();
            self.now.set(sec + 1);
            Ok(Ext4Timestamp::new(sec, 0))
        }
    }

    fn setup_fs(total_blocks: u64) -> (Jbd2Dev<MemBlockDev>, Ext4FileSystem) {
        let dev = MemBlockDev::new(total_blocks);
        let mut jbd = Jbd2Dev::initial_jbd2dev(0, dev, false);
        mkfs(&mut jbd).unwrap();
        let fs = Ext4FileSystem::mount(&mut jbd).unwrap();
        (jbd, fs)
    }

    fn new_extent_inode() -> Ext4Inode {
        let mut inode = Ext4Inode::default();
        inode.i_flags |= Ext4Inode::EXT4_EXTENTS_FL;
        inode.write_extend_header();
        inode
    }

    fn alloc_data_block<B: BlockIo>(fs: &mut Ext4FileSystem, dev: &mut Jbd2Dev<B>) -> AbsoluteBN {
        fs.alloc_block(dev).unwrap()
    }

    fn insert_data_extent<B: BlockIo>(
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        inode: &mut Ext4Inode,
        extent: Ext4Extent,
    ) {
        let data_blocks = u64::from(extent.len());
        ExtentTree::new(inode, BLOCK_SIZE)
            .insert_extent(fs, extent, dev)
            .unwrap();
        let huge_file_feature = fs
            .superblock
            .has_feature_ro_compat(Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE);
        let current = inode.blocks_count(BLOCK_SIZE as u32, huge_file_feature);
        let data_sectors = data_blocks * (BLOCK_SIZE as u64 / 512);
        inode
            .set_blocks_count(current + data_sectors, BLOCK_SIZE as u32, huge_file_feature)
            .unwrap();
    }

    fn bitmap_block_is_allocated<B: BlockIo>(
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        global_block: AbsoluteBN,
    ) -> bool {
        let (group_idx, block_in_group) = fs.block_allocator.global_to_group(global_block).unwrap();
        let desc = fs
            .group_descs
            .get(group_idx.as_usize().unwrap())
            .expect("invalid group_idx");
        let bitmap_block = AbsoluteBN::new(desc.block_bitmap());
        let key = CacheKey::new_block(group_idx);

        let bm = fs
            .bitmap_cache
            .get_or_load(dev, key, bitmap_block)
            .expect("load block bitmap failed");

        let idx = block_in_group.as_usize().unwrap();
        let byte = bm.data[idx / 8];
        ((byte >> (idx % 8)) & 1) == 1
    }

    fn insert_n_extents_with_phys_gaps<B: BlockIo>(
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        inode: &mut Ext4Inode,
        n: u32,
    ) -> std::vec::Vec<Ext4Extent> {
        let mut out = std::vec::Vec::new();
        for lbn in 0..n {
            let phys = alloc_data_block(fs, dev);
            let _gap = alloc_data_block(fs, dev);
            let ext = Ext4Extent::new(lbn, phys.raw(), 1);
            insert_data_extent(fs, dev, inode, ext);
            out.push(ext);
        }
        out
    }

    fn alloc_contiguous<B: BlockIo>(
        fs: &mut Ext4FileSystem,
        dev: &mut Jbd2Dev<B>,
        count: u32,
    ) -> AbsoluteBN {
        assert!(count > 0);
        let first = alloc_data_block(fs, dev);
        let mut prev = first;
        for _ in 1..count {
            let b = alloc_data_block(fs, dev);
            assert_eq!(b, prev.checked_add(1).unwrap());
            prev = b;
        }
        first
    }

    fn collect_extents_from_inode<B: BlockIo>(
        inode: &mut Ext4Inode,
        dev: &mut Jbd2Dev<B>,
    ) -> std::vec::Vec<Ext4Extent> {
        fn walk<B: BlockIo>(
            dev: &mut Jbd2Dev<B>,
            node: &ExtentNode,
            out: &mut std::vec::Vec<Ext4Extent>,
        ) {
            match node {
                ExtentNode::Leaf { entries, .. } => out.extend_from_slice(entries),
                ExtentNode::Index { entries, .. } => {
                    for idx in entries {
                        let child_phy = ((idx.ei_leaf_hi as u64) << 32) | (idx.ei_leaf_lo as u64);
                        dev.read_block(AbsoluteBN::new(child_phy)).unwrap();
                        let child =
                            ExtentTree::parse_node_from_bytes(dev.buffer()).expect("parse child");
                        walk(dev, &child, out);
                    }
                }
            }
        }

        let tree = ExtentTree::new(inode, BLOCK_SIZE);
        let root = tree.load_root_from_inode().unwrap();
        let mut out = std::vec::Vec::new();
        walk(dev, &root, &mut out);
        out.sort_unstable_by_key(|e| e.ee_block);
        out
    }

    #[test]
    fn remove_extent_root_leaf_no_degeneration() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();

        let exts = insert_n_extents_with_phys_gaps(&mut fs, &mut dev, &mut inode, 2);
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, exts[0], &mut dev).unwrap();
        }

        let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let root = tree.load_root_from_inode().unwrap();
        match root {
            ExtentNode::Leaf { header, entries } => {
                assert_eq!(header.eh_depth, 0);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].ee_block, 1);
            }
            _ => panic!("expected leaf root"),
        }
    }

    #[test]
    fn extent_metadata_accounting_preserves_huge_file_units() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();
        fs.superblock.s_feature_ro_compat |= Ext4Superblock::EXT4_FEATURE_RO_COMPAT_HUGE_FILE;
        let initial_sectors = (1_u64 << 48) + 8;
        inode
            .set_blocks_count(initial_sectors, BLOCK_SIZE as u32, true)
            .unwrap();

        insert_n_extents_with_phys_gaps(&mut fs, &mut dev, &mut inode, 5);

        let metadata_blocks = ExtentTree::new(&mut inode, BLOCK_SIZE)
            .external_node_blocks(&mut dev)
            .unwrap()
            .len() as u64;
        let expected = initial_sectors + (5 + metadata_blocks) * (BLOCK_SIZE as u64 / 512);
        assert_eq!(inode.blocks_count(BLOCK_SIZE as u32, true), expected);
        assert_ne!(inode.i_flags & Ext4Inode::EXT4_HUGE_FILE_FL, 0);
    }

    #[test]
    fn remove_extent_root_leaf_degeneration_to_empty() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();

        let exts = insert_n_extents_with_phys_gaps(&mut fs, &mut dev, &mut inode, 1);
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, exts[0], &mut dev).unwrap();
        }

        let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let root = tree.load_root_from_inode().unwrap();
        match root {
            ExtentNode::Leaf { header, entries } => {
                assert_eq!(header.eh_depth, 0);
                assert_eq!(entries.len(), 0);
            }
            _ => panic!("expected leaf root"),
        }
    }

    #[test]
    fn remove_extent_multilevel_to_root_promotion() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();

        let exts = insert_n_extents_with_phys_gaps(&mut fs, &mut dev, &mut inode, 5);

        {
            let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            let root = tree.load_root_from_inode().unwrap();
            match root {
                ExtentNode::Index { header, .. } => assert!(header.eh_depth > 0),
                _ => panic!("expected index root after split"),
            }
        }

        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, exts[2], &mut dev).unwrap();
            tree.remove_extent(&mut fs, exts[3], &mut dev).unwrap();
            tree.remove_extent(&mut fs, exts[4], &mut dev).unwrap();
        }

        let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let root = tree.load_root_from_inode().unwrap();
        match root {
            ExtentNode::Leaf { header, entries } => {
                assert_eq!(header.eh_depth, 0);
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].ee_block, 0);
                assert_eq!(entries[1].ee_block, 1);
            }
            _ => panic!("expected leaf root after promotion"),
        }
    }

    #[test]
    fn remove_extent_repeated_deletions_consistency() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();
        let exts = insert_n_extents_with_phys_gaps(&mut fs, &mut dev, &mut inode, 5);

        for ext in exts {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, ext, &mut dev).unwrap();

            let tree2 = ExtentTree::new(&mut inode, BLOCK_SIZE);
            assert!(tree2.load_root_from_inode().is_ok());
        }

        let tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
        let root = tree.load_root_from_inode().unwrap();
        match root {
            ExtentNode::Leaf { header, entries } => {
                assert_eq!(header.eh_depth, 0);
                assert_eq!(entries.len(), 0);
            }
            _ => panic!("expected empty leaf root"),
        }
    }

    #[test]
    fn remove_extent_frees_block_bitmap_bit() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();

        let phys = alloc_data_block(&mut fs, &mut dev);
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, phys));

        let ext = Ext4Extent::new(0, phys.raw(), 1);
        insert_data_extent(&mut fs, &mut dev, &mut inode, ext);

        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, ext, &mut dev).unwrap();
        }

        assert!(!bitmap_block_is_allocated(&mut fs, &mut dev, phys));
    }

    #[test]
    fn remove_extent_rejects_underaccounted_inode_before_freeing_data() {
        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let phys = alloc_data_block(&mut fs, &mut dev);
        let extent = Ext4Extent::new(0, phys.raw(), 1);
        ExtentTree::new(&mut inode, BLOCK_SIZE)
            .insert_extent(&mut fs, extent, &mut dev)
            .unwrap();

        let error = ExtentTree::new(&mut inode, BLOCK_SIZE)
            .remove_extent(&mut fs, extent, &mut dev)
            .unwrap_err();

        assert!(error.is_corruption());
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, phys));
        let extents = collect_extents_from_inode(&mut inode, &mut dev);
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].ee_block, extent.ee_block);
        assert_eq!(extents[0].ee_len, extent.ee_len);
        assert_eq!(extents[0].start_block(), extent.start_block());
    }

    #[test]
    fn removal_checks_the_retained_start_before_changing_the_leaf() {
        let limit = 1u64 << 48;
        let original = [
            Ext4Extent::new(4, limit - 3, 0x8006),
            Ext4Extent::new(12, 40, 1),
        ];

        // Both a left trim and a middle cut can wrap the suffix to block 0
        // or to a nonzero block that would look plausible after truncation.
        for cut in [4..7, 4..9, 5..7, 5..9] {
            let mut entries = original.to_vec();
            assert_eq!(
                rewrite_leaf_entry(&mut entries, 0, cut, 3),
                Err(Ext4Error::corrupted().with_operation("extent:physical_overflow"))
            );
            assert_eq!(entries, original);
        }

        let mut entries = original.to_vec();
        rewrite_leaf_entry(&mut entries, 0, 5..6, 3).unwrap();
        assert_eq!(
            entries,
            [
                Ext4Extent::new(4, limit - 3, 0x8001),
                Ext4Extent::new(6, limit - 1, 0x8004),
                original[1],
            ]
        );
    }

    #[test]
    fn full_inline_root_rejects_a_split_before_freeing_data_but_allows_a_trim() {
        use crate::endian::DiskFormat;

        let (mut dev, mut fs) = setup_fs(16 * 1024);
        let mut inode = new_extent_inode();
        let base = alloc_contiguous(&mut fs, &mut dev, 6);
        for (logical, offset, len) in [(0, 0, 3), (4, 3, 1), (6, 4, 1), (8, 5, 1)] {
            let extent = Ext4Extent::new(logical, base.checked_add(offset).unwrap().raw(), len);
            insert_data_extent(&mut fs, &mut dev, &mut inode, extent);
        }

        let snapshot = |inode: &Ext4Inode| {
            let mut bytes = [0; Ext4Inode::LARGE_INODE_SIZE as usize];
            inode.to_disk_bytes(&mut bytes);
            bytes
        };
        let before = snapshot(&inode);
        let middle = base.checked_add(1).unwrap();
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, middle));
        let result = ExtentTree::new(&mut inode, BLOCK_SIZE).remove_extent(
            &mut fs,
            Ext4Extent::new(1, 0, 1),
            &mut dev,
        );
        assert_eq!(
            result,
            Err(Ext4Error::corrupted().with_operation("extent:node_capacity"))
        );
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, middle));
        assert_eq!(snapshot(&inode), before);

        ExtentTree::new(&mut inode, BLOCK_SIZE)
            .remove_extent(&mut fs, Ext4Extent::new(0, 0, 1), &mut dev)
            .unwrap();
        assert!(!bitmap_block_is_allocated(&mut fs, &mut dev, base));
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, middle));
        let extents = collect_extents_from_inode(&mut inode, &mut dev);
        assert_eq!(extents[0], Ext4Extent::new(1, middle.raw(), 2));
    }

    #[test]
    fn remove_extent_partial_delete_splits_extent_and_updates_bitmap() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();

        let base = alloc_contiguous(&mut fs, &mut dev, 4);
        let ext = Ext4Extent::new(0, base.raw(), 4);
        insert_data_extent(&mut fs, &mut dev, &mut inode, ext);

        let del = Ext4Extent::new(1, 0, 2);
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, del, &mut dev).unwrap();
        }

        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, base));
        assert!(!bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base.checked_add(1).unwrap()
        ));
        assert!(!bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base.checked_add(2).unwrap()
        ));
        assert!(bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base.checked_add(3).unwrap()
        ));

        let exts = collect_extents_from_inode(&mut inode, &mut dev);
        assert_eq!(exts.len(), 2);
        assert_eq!(exts[0].ee_block, 0);
        assert_eq!(exts[0].len(), 1);
        assert_eq!(
            ((exts[0].ee_start_hi as u64) << 32) | (exts[0].ee_start_lo as u64),
            base.raw()
        );
        assert_eq!(exts[1].ee_block, 3);
        assert_eq!(exts[1].len(), 1);
        assert_eq!(
            ((exts[1].ee_start_hi as u64) << 32) | (exts[1].ee_start_lo as u64),
            base.checked_add(3).unwrap().raw()
        );
    }

    #[test]
    fn remove_extent_full_delete_single_extent_bitmap_and_metadata() {
        let (mut dev, mut fs) = setup_fs(32 * 1024);
        let mut inode = new_extent_inode();

        let base = alloc_contiguous(&mut fs, &mut dev, 2);
        let ext = Ext4Extent::new(0, base.raw(), 2);
        insert_data_extent(&mut fs, &mut dev, &mut inode, ext);

        let del = Ext4Extent::new(0, 0, 2);
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, del, &mut dev).unwrap();
        }

        assert!(!bitmap_block_is_allocated(&mut fs, &mut dev, base));
        assert!(!bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base.checked_add(1).unwrap()
        ));
        let exts = collect_extents_from_inode(&mut inode, &mut dev);
        assert_eq!(exts.len(), 0);
    }

    #[test]
    fn remove_extent_multi_extent_skip_hole_and_verify() {
        let (mut dev, mut fs) = setup_fs(64 * 1024);
        let mut inode = new_extent_inode();

        let base1 = alloc_contiguous(&mut fs, &mut dev, 2);
        let _gap1 = alloc_data_block(&mut fs, &mut dev);
        let _gap2 = alloc_data_block(&mut fs, &mut dev);
        let base2 = alloc_contiguous(&mut fs, &mut dev, 2);

        insert_data_extent(
            &mut fs,
            &mut dev,
            &mut inode,
            Ext4Extent::new(0, base1.raw(), 2),
        );
        insert_data_extent(
            &mut fs,
            &mut dev,
            &mut inode,
            Ext4Extent::new(4, base2.raw(), 2),
        );

        // delete 3 allocated blocks starting at lbn=1: deletes lbn=1, then skips hole [2..4), then deletes lbn=4 and lbn=5
        {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, Ext4Extent::new(1, 0, 3), &mut dev)
                .unwrap();
        }

        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, base1));
        assert!(!bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base1.checked_add(1).unwrap()
        ));
        assert!(!bitmap_block_is_allocated(&mut fs, &mut dev, base2));
        assert!(!bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base2.checked_add(1).unwrap()
        ));

        let exts = collect_extents_from_inode(&mut inode, &mut dev);
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].ee_block, 0);
        assert_eq!(exts[0].len(), 1);
        assert_eq!(
            ((exts[0].ee_start_hi as u64) << 32) | (exts[0].ee_start_lo as u64),
            base1.raw()
        );
    }

    #[test]
    fn remove_extent_over_length_errors_and_does_not_delete_unrelated() {
        let (mut dev, mut fs) = setup_fs(64 * 1024);
        let mut inode = new_extent_inode();

        let base1 = alloc_contiguous(&mut fs, &mut dev, 2);
        let base2 = alloc_contiguous(&mut fs, &mut dev, 1);
        insert_data_extent(
            &mut fs,
            &mut dev,
            &mut inode,
            Ext4Extent::new(0, base1.raw(), 2),
        );
        insert_data_extent(
            &mut fs,
            &mut dev,
            &mut inode,
            Ext4Extent::new(10, base2.raw(), 1),
        );

        let before_exts = collect_extents_from_inode(&mut inode, &mut dev);
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, base1));
        assert!(bitmap_block_is_allocated(
            &mut fs,
            &mut dev,
            base1.checked_add(1).unwrap()
        ));
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, base2));

        let res = {
            let mut tree = ExtentTree::new(&mut inode, BLOCK_SIZE);
            tree.remove_extent(&mut fs, Ext4Extent::new(0, 0, 10), &mut dev)
        };
        assert!(res.is_err());

        // Unrelated extent must remain allocated and metadata should remain unchanged.
        assert!(bitmap_block_is_allocated(&mut fs, &mut dev, base2));
        let after_exts = collect_extents_from_inode(&mut inode, &mut dev);
        assert_eq!(before_exts.len(), after_exts.len());
        for (a, b) in before_exts.iter().zip(after_exts.iter()) {
            assert_eq!(a.ee_block, b.ee_block);
            assert_eq!(a.ee_len, b.ee_len);
            assert_eq!(a.ee_start_hi, b.ee_start_hi);
            assert_eq!(a.ee_start_lo, b.ee_start_lo);
        }
    }
}
