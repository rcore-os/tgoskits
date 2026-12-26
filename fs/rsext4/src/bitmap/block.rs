//! Block bitmap wrappers.
#[cfg(feature = "verus")]
use vstd::prelude::*;

use crate::bitmap::BitmapError;

/// Block bitmap view with allocation helpers.
#[derive(Debug)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct BlockBitmap<'a> {
    pub(super) data: &'a mut [u8],
    pub(super) blocks_per_group: u32,
}

#[cfg(feature = "verus")]
verus! {
    impl<'a> BlockBitmap<'a> {
        /// Independent view of the stored bitmap bytes.
        pub closed spec fn view_data(&self) -> Seq<u8> {
            self.data@
        }

        /// Declared block capacity of the group.
        pub closed spec fn capacity(&self) -> u32 {
            self.blocks_per_group
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<'a> BlockBitmap<'a> {
    /// Creates a new block bitmap view.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                ret.view_data() == old(data)@,
                ret.capacity() == blocks_per_group
        )
    )]
    pub fn new(data: &'a mut [u8], blocks_per_group: u32) -> Self {
        Self {
            data,
            blocks_per_group,
        }
    }

    /// Returns whether the block is allocated.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.view_data().len() <= 2,
                self.capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_queries_match_readable_view")]
                super::verification::expected_allocated_ensures(
                    self.view_data(),
                    self.capacity(),
                    block_idx,
                    ret,
                )
        )
    )]
    pub fn is_allocated(&self, block_idx: u32) -> Option<bool> {
        super::ops::is_allocated_bitmap(self.data, self.blocks_per_group, block_idx)
    }

    /// Returns whether the block is free.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.view_data().len() <= 2,
                self.capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_queries_match_readable_view")]
                super::verification::expected_free_ensures(
                    self.view_data(),
                    self.capacity(),
                    block_idx,
                    ret,
                )
        )
    )]
    pub fn is_free(&self, block_idx: u32) -> Option<bool> {
        match self.is_allocated(block_idx) {
            Some(true) => Some(false),
            Some(false) => Some(true),
            None => None,
        }
    }

    /// Returns the first free block index in the group.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.view_data().len() <= 2,
                self.capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_queries_match_readable_view")]
                super::verification::first_free_is(
                    self.view_data(),
                    super::verification::readable_bits(
                        self.view_data().len() as int,
                        self.capacity(),
                    ),
                    ret,
                )
        )
    )]
    pub fn find_first_free(&self) -> Option<u32> {
        super::ops::find_first_free_bitmap(self.data, self.blocks_per_group)
    }

    /// Returns the first contiguous free range of `count` blocks.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.view_data().len() <= 2,
                self.capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_queries_match_readable_view")]
                super::verification::contiguous_free_is(
                    self.view_data(),
                    super::verification::readable_bits(
                        self.view_data().len() as int,
                        self.capacity(),
                    ),
                    count,
                    ret,
                )
        )
    )]
    pub fn find_contiguous_free(&self, count: u32) -> Option<u32> {
        super::ops::find_contiguous_free_bitmap(self.data, self.blocks_per_group, count)
    }

    /// Counts free blocks in the group.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.view_data().len() <= 2,
                self.capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_queries_match_readable_view")]
                super::verification::count_free_ensures(
                    self.view_data(),
                    self.capacity(),
                    ret,
                )
        )
    )]
    pub fn count_free(&self) -> u32 {
        let readable = self.readable_bits();
        #[cfg(verus_only)]
        proof! {
            assert(readable <= 16u64);
            assert(readable as int == super::verification::readable_bits(
                old(self.data)@.len() as int,
                self.blocks_per_group,
            ));
        }
        let mut cursor = 0u64;
        let mut count = 0u32;
        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    cursor <= readable,
                    readable <= 16u64,
                    readable as int == super::verification::readable_bits(
                        self.data@.len() as int,
                        self.blocks_per_group,
                    ),
                    self.data@.len() <= 2,
                    self.blocks_per_group <= 17,
                    count as int == super::verification::free_count_prefix(
                        self.data@,
                        cursor as nat,
                    ) as int,
                    (count as int) <= cursor as int,
                decreases readable - cursor
            )
        )]
        while cursor < readable {
            let free = self.is_free(cursor as u32);
            #[cfg(verus_only)]
            proof! {
                assert(cursor <= u32::MAX);
                assert(free == super::verification::expected_free(
                    self.data@,
                    self.blocks_per_group,
                    cursor as u32,
                ));
                assert((cursor as u32) as int == cursor as int);
                assert((cursor as int) < super::verification::readable_bits(
                    self.data@.len() as int,
                    self.blocks_per_group,
                ));
                assert(super::verification::expected_free(
                    self.data@,
                    self.blocks_per_group,
                    cursor as u32,
                ) == Some(!super::verification::bit_at(self.data@, cursor as int)));
            }
            if free == Some(true) {
                #[cfg(verus_only)]
                proof! {
                    assert(count < u32::MAX);
                }
                count += 1;
            }
            cursor += 1;
            #[cfg(verus_only)]
            proof! {
                assert(super::verification::free_count_prefix(
                    self.data@,
                    cursor as nat,
                ) == super::verification::free_count_prefix(
                    self.data@,
                    (cursor - 1) as nat,
                ) + (if super::verification::bit_at(
                    self.data@,
                    cursor as int - 1,
                ) {
                    0nat
                } else {
                    1nat
                }));
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(cursor as int == super::verification::readable_bits(
                old(self.data)@.len() as int,
                self.blocks_per_group,
            ));
            assert((count as int) <= cursor as int);
        }
        count
    }

    /// Counts allocated blocks in the group.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.view_data().len() <= 2,
                self.capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_queries_match_readable_view")]
                super::verification::count_allocated_ensures(
                    self.view_data(),
                    self.capacity(),
                    ret,
                )
        )
    )]
    pub fn count_allocated(&self) -> u32 {
        let free = self.count_free();
        #[cfg(verus_only)]
        proof! {
            assert(free <= self.blocks_per_group);
        }
        self.blocks_per_group - free
    }

    /// Marks a block as allocated.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                old(self).view_data().len() <= 2,
                old(self).capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_single_updates_commit_or_leave_bytes")]
                super::verification::single_update_ensures(
                    old(self).view_data(),
                    old(self).capacity(),
                    block_idx,
                    true,
                    ret,
                    final(self).view_data(),
                )
        )
    )]
    pub fn allocate(&mut self, block_idx: u32) -> Result<(), BitmapError> {
        super::ops::allocate_bitmap(&mut *self.data, self.blocks_per_group, block_idx)
    }

    /// Marks a block as free.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                old(self).view_data().len() <= 2,
                old(self).capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_single_updates_commit_or_leave_bytes")]
                super::verification::single_update_ensures(
                    old(self).view_data(),
                    old(self).capacity(),
                    block_idx,
                    false,
                    ret,
                    final(self).view_data(),
                )
        )
    )]
    pub fn free(&mut self, block_idx: u32) -> Result<(), BitmapError> {
        super::ops::free_bitmap(&mut *self.data, self.blocks_per_group, block_idx)
    }

    /// Returns the number of declared block bits stored in `data`.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                self.data@.len() <= 2,
                self.capacity() <= 17,
            ensures
                ret as int == super::verification::readable_bits(
                    self.view_data().len() as int,
                    self.capacity(),
                )
        )
    )]
    fn readable_bits(&self) -> u64 {
        u64::from(self.blocks_per_group).min((self.data.len() as u64).saturating_mul(8))
    }

    /// Marks a contiguous block range as allocated.
    ///
    /// A zero-length request succeeds without changing the bitmap. Any other
    /// request either marks every requested bit and returns `Ok(())`, or returns
    /// the first error in block-index order without changing any byte. A conflict
    /// before an unreadable index takes precedence over `IndexOutOfRange`.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                old(self).view_data().len() <= 2,
                old(self).capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_batch_updates_commit_or_leave_bytes")]
                super::verification::batch_update_ensures(
                    old(self).view_data(),
                    old(self).capacity(),
                    start_idx,
                    count,
                    true,
                    ret,
                    final(self).view_data(),
                )
        )
    )]
    pub fn allocate_range(&mut self, start_idx: u32, count: u32) -> Result<(), BitmapError> {
        super::ops::allocate_range_bitmap(&mut *self.data, self.blocks_per_group, start_idx, count)
    }

    /// Marks a contiguous block range as free.
    ///
    /// A zero-length request succeeds without changing the bitmap. Any other
    /// request either clears every requested bit and returns `Ok(())`, or returns
    /// the first error in block-index order without changing any byte. A conflict
    /// before an unreadable index takes precedence over `IndexOutOfRange`.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires
                old(self).view_data().len() <= 2,
                old(self).capacity() <= 17,
            ensures
                #[verifier::proof_note("block_bitmap_batch_updates_commit_or_leave_bytes")]
                super::verification::batch_update_ensures(
                    old(self).view_data(),
                    old(self).capacity(),
                    start_idx,
                    count,
                    false,
                    ret,
                    final(self).view_data(),
                )
        )
    )]
    pub fn free_range(&mut self, start_idx: u32, count: u32) -> Result<(), BitmapError> {
        super::ops::free_range_bitmap(&mut *self.data, self.blocks_per_group, start_idx, count)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn test_block_bitmap_basic() {
        let mut data = vec![0u8; 128];
        data[0] = 0b10101010;

        let bitmap = BlockBitmap::new(&mut data, 1024);

        assert_eq!(bitmap.is_allocated(0), Some(false));
        assert_eq!(bitmap.is_allocated(1), Some(true));
        assert_eq!(bitmap.is_allocated(2), Some(false));
        assert_eq!(bitmap.is_allocated(3), Some(true));
    }

    #[test]
    fn test_block_bitmap_find_free() {
        let mut data = vec![0xFFu8; 128];
        data[10] = 0b11111101;

        let bitmap = BlockBitmap::new(&mut data, 1024);

        assert_eq!(bitmap.find_first_free(), Some(10 * 8 + 1));
    }

    #[test]
    fn test_block_bitmap_mut_allocate() {
        let mut data = vec![0u8; 128];
        let mut bitmap = BlockBitmap::new(&mut data, 1024);

        assert!(bitmap.allocate(5).is_ok());
        assert_eq!(bitmap.is_allocated(5), Some(true));
        assert_eq!(bitmap.allocate(5), Err(BitmapError::AlreadyAllocated));
    }
}
