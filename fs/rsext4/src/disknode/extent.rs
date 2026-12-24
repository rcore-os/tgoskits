/// Extent tree header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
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
#[derive(Debug, Clone, Copy)]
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
#[derive(Debug, Clone, Copy)]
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

impl Ext4Extent {
    /// Maximum initialized extent length in filesystem blocks.
    pub const EXT_INIT_MAX_LEN: u16 = 32768;
    /// Maximum unwritten extent length in filesystem blocks.
    pub const EXT_UNINIT_MAX_LEN: u16 = 32767;
    /// High-bit marker added to unwritten lengths. The value `0x8000` itself
    /// encodes an initialized extent of 32768 blocks.
    pub const EXT_UNWRITTEN_FLAG: u16 = 0x8000;

    /// Constructs an extent record packing `len` blocks starting at
    /// `logic_start` and mapping to `start_phy_block`.
    ///
    /// `len` is stored as the raw `ee_len` encoding. Use [`Self::encode_len`]
    /// or [`Self::new_unwritten`] when length bounds and written state must be
    /// validated.
    pub fn new(logic_start: u32, start_phy_block: u64, len: u16) -> Self {
        let high = (start_phy_block >> 32) as u16;
        let low = (start_phy_block & 0xffff_ffff) as u32;
        Self {
            ee_block: logic_start,
            ee_len: len,
            ee_start_hi: high,
            ee_start_lo: low,
        }
    }

    /// Creates an unwritten extent of `len` blocks, returning `None` when the
    /// length is zero or exceeds [`Self::EXT_UNINIT_MAX_LEN`].
    pub fn new_unwritten(logic_start: u32, start_phy_block: u64, len: u32) -> Option<Self> {
        let mut extent = Self::new(logic_start, start_phy_block, 1);
        extent.ee_len = Self::encode_len(len, true)?;
        Some(extent)
    }

    /// Returns the 48-bit physical block number where this extent starts.
    pub fn start_block(&self) -> u64 {
        (self.ee_start_hi as u64) << 32 | self.ee_start_lo as u64
    }

    /// Returns the logical length encoded by ext4's initialized/unwritten extent format.
    pub fn len(&self) -> u32 {
        Self::decode_len(self.ee_len)
    }

    /// Returns whether the extent length decodes to zero.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether this extent is marked unwritten.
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
    pub fn encode_len(len: u32, unwritten: bool) -> Option<u16> {
        if len == 0 {
            return None;
        }

        if unwritten {
            if len > Self::EXT_UNINIT_MAX_LEN as u32 {
                return None;
            }
            Some((len as u16) | Self::EXT_UNWRITTEN_FLAG)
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

    /// Decodes an ext4 extent length field into a logical block count.
    pub fn decode_len(raw_len: u16) -> u32 {
        if raw_len == Self::EXT_INIT_MAX_LEN {
            Self::EXT_INIT_MAX_LEN as u32
        } else {
            (raw_len & !Self::EXT_UNWRITTEN_FLAG) as u32
        }
    }

    /// Encodes a new length using this extent's initialized or unwritten state.
    pub fn build_len_like(&self, len: u32) -> Option<u16> {
        Self::encode_len(len, self.is_unwritten())
    }
}

#[cfg(test)]
mod tests {
    use super::Ext4Extent;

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
