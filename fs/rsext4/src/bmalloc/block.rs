use super::*;
use crate::{
    bitmap::ops::{
        allocate_bitmap, allocate_range_bitmap, find_contiguous_free_bitmap,
        find_first_free_bitmap, free_bitmap, free_range_bitmap,
    },
    error::{Ext4Error, Ext4ErrorKind, Ext4Result},
};

/// Result of a block allocation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct BlockAlloc {
    /// Block group index.
    pub group_idx: BGIndex,
    /// Block index inside the group.
    pub block_in_group: RelativeBN,
    /// Absolute filesystem block number.
    pub global_block: AbsoluteBN,
}

/// Allocates and frees data blocks inside ext4 block groups.
#[cfg_attr(feature = "verus", verus_verify)]
pub struct BlockAllocator {
    blocks_per_group: u32,
    first_data_block: u32,
}

#[cfg(feature = "verus")]
verus! {
    impl BlockAllocator {
        /// Verus view of the configured blocks per group.
        pub closed spec fn capacity(&self) -> u32 {
            self.blocks_per_group
        }

        /// Verus view of the first data block number.
        pub closed spec fn first_data(&self) -> u32 {
            self.first_data_block
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl BlockAllocator {
    /// Create a block allocator from the superblock layout.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                ret.capacity() == sb.s_blocks_per_group,
                ret.first_data() == sb.s_first_data_block
        )
    )]
    pub fn new(sb: &Ext4Superblock) -> Self {
        Self {
            blocks_per_group: sb.s_blocks_per_group,
            first_data_block: sb.s_first_data_block,
        }
    }

    /// Allocate one block from the given block group.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.capacity() <= 17,
                self.first_data() == 0,
                group_idx.raw_spec() == 0,
                old(bitmap_data)@.len() <= 2,
            ensures
                #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
                super::verification::alloc_block_ensures(
                    old(bitmap_data)@,
                    self.capacity(),
                    group_idx.raw_spec(),
                    super::verification::group_desc_reported_free(group_desc),
                    ret,
                    final(bitmap_data)@,
                )
        )
    )]
    pub fn alloc_block_in_group(
        &self,
        bitmap_data: &mut [u8],
        group_idx: BGIndex,
        group_desc: &Ext4GroupDesc,
    ) -> Ext4Result<BlockAlloc> {
        let reported_free = group_desc.free_blocks_count() != 0;
        #[cfg(verus_only)]
        proof! {
            assert(reported_free == super::verification::group_desc_reported_free(group_desc));
        }
        // Refuse the request early when the group has no free blocks left.
        if !reported_free {
            return Err(Ext4Error::new(Ext4ErrorKind::NoSpace));
        }

        // Scan the group bitmap for the first free slot.
        let found = find_first_free_bitmap(&*bitmap_data, self.blocks_per_group);
        #[cfg(verus_only)]
        proof! {
            assert(super::verification::find_free_block_ensures(
                old(bitmap_data)@,
                self.capacity(),
                Ok(found),
            ));
        }
        let block_in_group = match found {
            Some(value) => value,
            None => return Err(Ext4Error::new(Ext4ErrorKind::NoSpace)),
        };
        #[cfg(verus_only)]
        proof! {
            crate::bitmap::verification::lemma_first_free_allocate_ok(
                old(bitmap_data)@,
                self.capacity(),
                block_in_group,
            );
        }

        // Mark the chosen block as allocated in the bitmap.
        let alloc_result =
            allocate_bitmap(&mut *bitmap_data, self.blocks_per_group, block_in_group);
        #[cfg(verus_only)]
        proof! {
            assert(alloc_result == Ok(()));
        }
        alloc_result.map_err(super::map_bitmap_error)?;

        // Translate the group-local index into a filesystem-wide block number.
        let block_in_group = RelativeBN::new(block_in_group);
        let global_block = self.block_to_global(group_idx, block_in_group);

        Ok(BlockAlloc {
            group_idx,
            block_in_group,
            global_block,
        })
    }

    /// Allocate a contiguous range of blocks from the given block group.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.capacity() <= 17,
                self.first_data() == 0,
                group_idx.raw_spec() == 0,
                old(bitmap_data)@.len() <= 2,
            ensures
                #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
                super::verification::alloc_contiguous_ensures(
                    old(bitmap_data)@,
                    self.capacity(),
                    group_idx.raw_spec(),
                    count,
                    ret,
                    final(bitmap_data)@,
                )
        )
    )]
    pub fn alloc_contiguous_blocks(
        &self,
        bitmap_data: &mut [u8],
        group_idx: BGIndex,
        count: u32,
    ) -> Ext4Result<BlockAlloc> {
        if count == 0 {
            return Err(Ext4Error::new(Ext4ErrorKind::InvalidInput));
        }

        // Look for the first contiguous free range with the requested length.
        let found = find_contiguous_free_bitmap(&*bitmap_data, self.blocks_per_group, count);
        #[cfg(verus_only)]
        proof! {
            assert(super::verification::find_contiguous_free_blocks_ensures(
                old(bitmap_data)@,
                self.capacity(),
                count,
                Ok(found),
            ));
        }
        let block_in_group = match found {
            Some(value) => value,
            None => return Err(Ext4Error::new(Ext4ErrorKind::NoSpace)),
        };
        #[cfg(verus_only)]
        proof! {
            crate::bitmap::verification::lemma_contiguous_implies_allocate_ok(
                old(bitmap_data)@,
                self.capacity(),
                block_in_group,
                count,
            );
        }

        // Mark the full range as allocated in one pass.
        let alloc_result = allocate_range_bitmap(
            &mut *bitmap_data,
            self.blocks_per_group,
            block_in_group,
            count,
        );
        #[cfg(verus_only)]
        proof! {
            assert(alloc_result == Ok(()));
        }
        alloc_result.map_err(super::map_bitmap_error)?;

        let block_in_group = RelativeBN::new(block_in_group);
        let global_block = self.block_to_global(group_idx, block_in_group);

        Ok(BlockAlloc {
            group_idx,
            block_in_group,
            global_block,
        })
    }

    /// Free one block in the given block group bitmap.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.capacity() <= 17,
                self.first_data() == 0,
                old(bitmap_data)@.len() <= 2,
            ensures
                #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
                super::verification::free_block_ensures(
                    old(bitmap_data)@,
                    self.capacity(),
                    block_in_group.raw_spec(),
                    ret,
                    final(bitmap_data)@,
                )
        )
    )]
    pub fn free_block(&self, bitmap_data: &mut [u8], block_in_group: RelativeBN) -> Ext4Result<()> {
        free_bitmap(
            &mut *bitmap_data,
            self.blocks_per_group,
            block_in_group.raw(),
        )
        .map_err(super::map_bitmap_error)
    }

    /// Free a contiguous range of blocks.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.capacity() <= 17,
                self.first_data() == 0,
                old(bitmap_data)@.len() <= 2,
            ensures
                #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
                super::verification::free_blocks_ensures(
                    old(bitmap_data)@,
                    self.capacity(),
                    start_block.raw_spec(),
                    count,
                    ret,
                    final(bitmap_data)@,
                )
        )
    )]
    pub fn free_blocks(
        &self,
        bitmap_data: &mut [u8],
        start_block: RelativeBN,
        count: u32,
    ) -> Ext4Result<()> {
        free_range_bitmap(
            &mut *bitmap_data,
            self.blocks_per_group,
            start_block.raw(),
            count,
        )
        .map_err(super::map_bitmap_error)
    }

    /// Convert a group-local block index into an absolute block number.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.capacity() <= 17,
                self.first_data() == 0,
                group_idx.raw_spec() == 0,
                block_in_group.raw_spec() <= self.capacity(),
            ensures
                #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
                super::verification::block_to_global_ensures(block_in_group.raw_spec(), ret)
        )
    )]
    fn block_to_global(&self, group_idx: BGIndex, block_in_group: RelativeBN) -> AbsoluteBN {
        group_idx.absolute_block(block_in_group, self.first_data_block, self.blocks_per_group)
    }
}

impl BlockAllocator {
    /// Convert an absolute block number into `(group_idx, block_in_group)`.
    pub fn global_to_group(&self, global_block: AbsoluteBN) -> Ext4Result<(BGIndex, RelativeBN)> {
        global_block.to_group(self.first_data_block, self.blocks_per_group)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn test_block_allocator_single() {
        let sb = Ext4Superblock {
            s_blocks_per_group: 1024,
            s_first_data_block: 0,
            ..Default::default()
        };

        let allocator = BlockAllocator::new(&sb);

        let mut bitmap_data = vec![0u8; 128]; // 1024 bits
        let gd = Ext4GroupDesc {
            bg_free_blocks_count_lo: 1024,
            ..Default::default()
        };

        let result = allocator.alloc_block_in_group(&mut bitmap_data, BGIndex::new(0), &gd);
        assert!(result.is_ok());

        let alloc = result.unwrap();
        assert_eq!(alloc.group_idx, BGIndex::new(0));
        assert_eq!(alloc.block_in_group, RelativeBN::new(0));
        assert_eq!(alloc.global_block, AbsoluteBN::new(0));
    }

    #[test]
    fn test_block_allocator_contiguous() {
        let sb = Ext4Superblock {
            s_blocks_per_group: 1024,
            s_first_data_block: 0,
            ..Default::default()
        };

        let allocator = BlockAllocator::new(&sb);

        let mut bitmap_data = vec![0u8; 128];

        let result = allocator.alloc_contiguous_blocks(&mut bitmap_data, BGIndex::new(0), 5);
        assert!(result.is_ok());

        let alloc = result.unwrap();
        assert_eq!(alloc.block_in_group, RelativeBN::new(0));
    }
}
