#[cfg(feature = "verus")]
use vstd::prelude::*;

use crate::endian::{read_u16_le, read_u32_le};

/// Extent tree header.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct Ext4ExtentHeader {
    /// Extent-tree magic value, always [`Ext4ExtentHeader::EXT4_EXT_MAGIC`] on
    /// disk.
    pub eh_magic: u16,
    /// Number of valid index or leaf entries in this node.
    pub eh_entries: u16,
    /// Maximum number of entries that fit in this node.
    pub eh_max: u16,
    /// Tree depth; zero denotes a leaf node and larger values denote indexes.
    pub eh_depth: u16,
    /// Generation number stored for this extent-tree node.
    pub eh_generation: u32,
}

impl Default for Ext4ExtentHeader {
    fn default() -> Self {
        Self::new()
    }
}

impl Ext4ExtentHeader {
    /// Magic value identifying an ext4 extent-tree header (`0xF30A`).
    pub const EXT4_EXT_MAGIC: u16 = 0xF30A;

    /// Creates an empty, depth-zero extent-tree header with capacity for four
    /// entries.
    pub fn new() -> Self {
        Self {
            eh_magic: Self::EXT4_EXT_MAGIC,
            eh_entries: 0,
            eh_max: 4,
            eh_depth: 0,
            eh_generation: 0,
        }
    }
}

/// Extent tree index entry.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct Ext4ExtentIdx {
    /// First logical block covered by the referenced child subtree.
    pub ei_block: u32,
    /// Low 32 bits of the child block number.
    pub ei_leaf_lo: u32,
    /// High 16 bits of the child block number.
    pub ei_leaf_hi: u16,
    /// Reserved field that must be zero.
    pub ei_unused: u16,
}

/// Extent tree leaf entry.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct Ext4Extent {
    /// First logical block covered by this extent.
    pub ee_block: u32,
    /// Encoded length in blocks; values greater than `0x8000` denote
    /// unwritten extents with the low 15 bits holding the length.
    pub ee_len: u16,
    /// High 16 bits of the first physical block.
    pub ee_start_hi: u16,
    /// Low 32 bits of the first physical block.
    pub ee_start_lo: u32,
}

impl Default for Ext4Extent {
    fn default() -> Self {
        Self {
            ee_block: 0,
            ee_len: Self::EXT_INIT_MAX_LEN,
            ee_start_hi: 0,
            ee_start_lo: 0,
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4Extent {
    /// Largest physical start representable by the 16+32 bit on-disk fields.
    pub const MAX_PHYSICAL_START: u64 = 0x0000_FFFF_FFFF_FFFF;

    /// Packs a raw record without validation, for compatibility and malformed
    /// test fixtures. Only the low 48 bits of `start_phy_block` are retained;
    /// `len` is the raw `ee_len` field, not a decoded block count.
    ///
    /// Use [`Self::try_new`] for new mappings and [`Self::with_range`] for slices.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            crate::verification::extent_constructed(
                ret,
                logic_start,
                start_phy_block,
                len,
            )
        )
    )]
    pub fn new(logic_start: u32, start_phy_block: u64, len: u16) -> Self {
        let high = ((start_phy_block / 0x1_0000_0000) % 0x1_0000) as u16;
        let low = (start_phy_block % 0x1_0000_0000) as u32;
        let record = Self {
            ee_block: logic_start,
            ee_len: len,
            ee_start_hi: high,
            ee_start_lo: low,
        };
        #[cfg(verus_only)]
        proof! {
            if start_phy_block <= Self::MAX_PHYSICAL_START {
                crate::verification::lemma_constructed_physical_start(record, start_phy_block);
            }
        }
        record
    }

    /// Checks the start before packing either half of the physical address.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_physical_start_codec")]
            crate::verification::encode_start_result(logical, physical, raw_len, ret)
        )
    )]
    fn encode_start(logical: u32, physical: u64, raw_len: u16) -> Option<Self> {
        if physical > Self::MAX_PHYSICAL_START {
            return None;
        }
        Some(Self::new(logical, physical, raw_len))
    }

    /// Creates a mapping, rejecting an unrepresentable physical start or a
    /// block count that cannot be encoded in the requested state. Device and
    /// full-range validation are separate from record encoding.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_physical_start_codec")]
            crate::verification::checked_extent_result(logical, physical, len, unwritten, ret)
        )
    )]
    pub fn try_new(logical: u32, physical: u64, len: u32, unwritten: bool) -> Option<Self> {
        let raw_len = Self::encode_len(len, unwritten);
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_encode_len_properties(len, unwritten, raw_len);
        }
        Self::encode_start(logical, physical, raw_len?)
    }

    /// Returns a replacement with this extent's initialization state, or
    /// `None` if the new start or length cannot be encoded. Leaves `self` intact.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_physical_start_codec")]
            crate::verification::checked_extent_result(
                logical, physical, len, crate::verification::extent_is_unwritten(*self), ret,
            )
        )
    )]
    pub fn with_range(&self, logical: u32, physical: u64, len: u32) -> Option<Self> {
        Self::try_new(logical, physical, len, self.is_unwritten())
    }

    /// Creates an unwritten extent, rejecting starts above [`Self::MAX_PHYSICAL_START`]
    /// and lengths outside `1..=32767`.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            crate::verification::extent_new_unwritten_result(
                logic_start,
                start_phy_block,
                len,
                ret,
            )
        )
    )]
    pub fn new_unwritten(logic_start: u32, start_phy_block: u64, len: u32) -> Option<Self> {
        Self::try_new(logic_start, start_phy_block, len, true)
    }

    /// Returns whether the extent length decodes to zero.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether this extent is marked unwritten.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            (ret == crate::verification::extent_raw_is_unwritten(self.ee_len))
        )
    )]
    pub fn is_unwritten(&self) -> bool {
        self.ee_len > Self::EXT_UNWRITTEN_FLAG
    }

    /// Returns whether the encoded length is not marked unwritten.
    pub fn is_initialized(&self) -> bool {
        !self.is_unwritten()
    }

    /// Encodes a logical block count into an ext4 extent length field.
    ///
    /// Returns `None` when `len` is zero or exceeds the maximum for the selected
    /// initialization state.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            crate::verification::encode_len_result(len, unwritten, ret)
        )
    )]
    pub fn encode_len(len: u32, unwritten: bool) -> Option<u16> {
        if len == 0 {
            return None;
        }

        if unwritten {
            if len > Self::EXT_UNINIT_MAX_LEN as u32 {
                return None;
            }
            Some((len as u16) + Self::EXT_UNWRITTEN_FLAG)
        } else {
            if len > Self::EXT_INIT_MAX_LEN as u32 {
                return None;
            }
            Some(if len == Self::EXT_INIT_MAX_LEN as u32 {
                Self::EXT_INIT_MAX_LEN
            } else {
                len as u16
            })
        }
    }

    /// Encodes a new length using this extent's initialized or unwritten state.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            crate::verification::encode_len_result(
                len,
                crate::verification::extent_raw_is_unwritten(self.ee_len),
                ret,
            )
        )
    )]
    pub fn build_len_like(&self, len: u32) -> Option<u16> {
        Self::encode_len(len, self.is_unwritten())
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4ExtentHeader {
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires bytes@.len() >= 12,
            ensures
                #[verifier::proof_note("extent_records_decode_reads_only_twelve_bytes")]
                super::verification::header_decode_matches(bytes@, ret)
        )
    )]
    pub(crate) fn decode_disk_bytes(bytes: &[u8]) -> Self {
        Self {
            eh_magic: read_u16_le(&bytes[0..2]),
            eh_entries: read_u16_le(&bytes[2..4]),
            eh_max: read_u16_le(&bytes[4..6]),
            eh_depth: read_u16_le(&bytes[6..8]),
            eh_generation: read_u32_le(&bytes[8..12]),
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4ExtentIdx {
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires bytes@.len() >= 12,
            ensures
                #[verifier::proof_note("extent_records_decode_reads_only_twelve_bytes")]
                super::verification::idx_decode_matches(bytes@, ret)
        )
    )]
    pub(crate) fn decode_disk_bytes(bytes: &[u8]) -> Self {
        Self {
            ei_block: read_u32_le(&bytes[0..4]),
            ei_leaf_lo: read_u32_le(&bytes[4..8]),
            ei_leaf_hi: read_u16_le(&bytes[8..10]),
            ei_unused: read_u16_le(&bytes[10..12]),
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4Extent {
    /// Maximum initialized extent length in filesystem blocks.
    pub const EXT_INIT_MAX_LEN: u16 = 32768;
    /// Maximum unwritten extent length in filesystem blocks.
    pub const EXT_UNINIT_MAX_LEN: u16 = 32767;
    /// High-bit marker added to unwritten lengths. The value `0x8000` itself
    /// encodes an initialized extent of 32768 blocks.
    pub const EXT_UNWRITTEN_FLAG: u16 = 0x8000;

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            requires bytes@.len() >= 12,
            ensures
                #[verifier::proof_note("extent_records_decode_reads_only_twelve_bytes")]
                super::verification::extent_decode_matches(bytes@, ret)
        )
    )]
    pub(crate) fn decode_disk_bytes(bytes: &[u8]) -> Self {
        Self {
            ee_block: read_u32_le(&bytes[0..4]),
            ee_len: read_u16_le(&bytes[4..6]),
            ee_start_hi: read_u16_le(&bytes[6..8]),
            ee_start_lo: read_u32_le(&bytes[8..12]),
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4Extent {
    /// Returns the 48-bit physical block number where this extent starts.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            (ret == crate::verification::extent_physical_raw(*self))
        )
    )]
    pub fn start_block(&self) -> u64 {
        u64::from(self.ee_start_hi) * 0x1_0000_0000 + u64::from(self.ee_start_lo)
    }

    /// Returns the logical length encoded by ext4's initialized/unwritten extent format.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            (ret == crate::verification::decode_extent_len(self.ee_len))
        )
    )]
    pub fn len(&self) -> u32 {
        Self::decode_len(self.ee_len)
    }

    /// Decodes an ext4 extent length field into a logical block count.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            #[verifier::proof_note("extent_format_codec")]
            (ret == crate::verification::decode_extent_len(raw_len))
        )
    )]
    pub fn decode_len(raw_len: u16) -> u32 {
        if raw_len == Self::EXT_INIT_MAX_LEN {
            Self::EXT_INIT_MAX_LEN as u32
        } else if raw_len > Self::EXT_UNWRITTEN_FLAG {
            u32::from(raw_len - Self::EXT_UNWRITTEN_FLAG)
        } else {
            u32::from(raw_len)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Ext4Extent;

    #[test]
    fn physical_start_codec_rejects_high_bits_before_packing() {
        let limit = 1u64 << 48;
        let original = Ext4Extent::new_unwritten(4, limit - 1, 2).unwrap();
        assert_eq!(original.start_block(), limit - 1);
        assert_eq!(original.ee_len, 0x8002);
        for physical in [limit, limit + 37] {
            assert_eq!(Ext4Extent::try_new(5, physical, 1, false), None);
            assert_eq!(Ext4Extent::new_unwritten(5, physical, 1), None);
            assert_eq!(original.with_range(5, physical, 1), None);
        }
        assert_eq!(original.with_range(4, limit - 1, 1).unwrap().ee_len, 0x8001);
    }

    #[test]
    fn extent_length_codec_matches_linux_unwritten_boundaries() {
        assert_eq!(Ext4Extent::encode_len(1, false), Some(1));
        assert_eq!(
            Ext4Extent::encode_len(Ext4Extent::EXT_INIT_MAX_LEN.into(), false),
            Some(0x8000)
        );
        assert_eq!(Ext4Extent::decode_len(0x8000), 32768);

        assert_eq!(Ext4Extent::encode_len(1, true), Some(0x8001));
        assert_eq!(Ext4Extent::decode_len(0x8001), 1);
        assert_eq!(Ext4Extent::encode_len(32767, true), Some(0xffff));
        assert_eq!(Ext4Extent::decode_len(0xffff), 32767);
        assert_eq!(Ext4Extent::encode_len(0, true), None);
        assert_eq!(Ext4Extent::encode_len(32768, true), None);

        let initialized_max = Ext4Extent::new(0, 1, 0x8000);
        assert!(initialized_max.is_initialized());
        let unwritten = Ext4Extent::new_unwritten(0, 1, 1).expect("valid unwritten extent");
        assert!(unwritten.is_unwritten());
    }
}
