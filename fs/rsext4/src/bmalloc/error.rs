//! Bitmap allocation error mapping helpers.

#[cfg(feature = "verus")]
use vstd::prelude::*;

use crate::{
    bitmap::BitmapError,
    error::{Ext4Error, Ext4ErrorKind},
};

#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        ensures
            #[verifier::proof_note("block_allocator_scans_and_updates_bitmap")]
            super::verification::map_bitmap_error_ensures(err, ret)
    )
)]
pub(crate) fn map_bitmap_error(err: BitmapError) -> Ext4Error {
    Ext4Error::new(match err {
        BitmapError::IndexOutOfRange => Ext4ErrorKind::InvalidInput,
        BitmapError::AlreadyAllocated => Ext4ErrorKind::AlreadyExists,
        BitmapError::AlreadyFree => Ext4ErrorKind::NotFound,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_errors_map_to_ext4_errno() {
        assert_eq!(
            map_bitmap_error(BitmapError::IndexOutOfRange).kind(),
            crate::Ext4ErrorKind::InvalidInput
        );
        assert_eq!(
            map_bitmap_error(BitmapError::AlreadyAllocated).kind(),
            crate::Ext4ErrorKind::AlreadyExists
        );
        assert_eq!(
            map_bitmap_error(BitmapError::AlreadyFree).kind(),
            crate::Ext4ErrorKind::NotFound
        );
    }
}
