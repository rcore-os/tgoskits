//! Directory entry parsing and iteration helpers.

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(verus_only)]
use super::verification::entry_name;
#[cfg(verus_only)]
use crate::endian::verification::{le_u16_at, le_u32_at};
use crate::endian::{read_u16_le, read_u32_le};

/// Parsed directory entry view.
#[derive(Debug)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct Ext4DirEntryInfo<'a> {
    /// Inode number referenced by this directory entry.
    pub inode: u32,
    /// Raw `EXT4_FT_*` file-type code or zero when the type is unknown.
    pub file_type: u8,
    /// Entry name bytes without the terminating NUL padding.
    pub name: &'a [u8],
}

impl<'a> Ext4DirEntryInfo<'a> {
    /// Returns the entry name as UTF-8 when valid.
    pub fn name_str(&self) -> Option<&str> {
        core::str::from_utf8(self.name).ok()
    }

    /// Returns whether the entry is `"."`.
    pub fn is_dot(&self) -> bool {
        self.name == b"."
    }

    /// Returns whether the entry is `".."`.
    pub fn is_dotdot(&self) -> bool {
        self.name == b".."
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<'a> Ext4DirEntryInfo<'a> {
    /// Parses an ext4 directory entry from raw bytes.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                #[verifier::proof_note("directory_entry_parse_is_total")]
                super::verification::parse_from_bytes_ensures(data@, ret)
        )
    )]
    pub fn parse_from_bytes(data: &'a [u8]) -> Option<Self> {
        if data.len() < 8 {
            return None;
        }

        let inode = read_u32_le(data);
        if inode == 0 {
            return None;
        }

        let rec_len = read_u16_le(&data[4..6]);
        let name_len = data[6] as usize;
        let file_type = data[7];

        if rec_len < 8 || name_len > 255 || data.len() < 8 + name_len {
            return None;
        }

        let name = &data[8..8 + name_len];

        Some(Ext4DirEntryInfo {
            inode,
            file_type,
            name,
        })
    }
}

/// Iterator over directory entries in a directory block.
#[cfg_attr(feature = "verus", verus_verify)]
pub struct DirEntryIterator<'a> {
    pub(super) data: &'a [u8],
    pub(super) offset: usize,
}

impl<'a> DirEntryIterator<'a> {
    /// Creates a new iterator over a directory block.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<'a> Iterator for DirEntryIterator<'a> {
    type Item = (Ext4DirEntryInfo<'a>, usize);

    #[cfg_attr(
        feature = "verus",
        verus_spec(ret =>
            ensures
                #[verifier::proof_note("directory_block_walk_ends_inside_its_block")]
                super::verification::next_ensures(old(self), final(self), ret),
                #[verifier::proof_note("directory_block_yields_two_twelve_byte_records")]
                super::verification::next_ensures(old(self), final(self), ret)
        )
    )]
    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.data.len() {
            #[cfg(verus_only)]
            proof! {
                let old_data = old(self).data@;
                let old_offset = old(self).offset as int;
                let cur_offset = self.offset as int;
                assert(self.data@ == old_data);
                assert(old_offset == cur_offset);
                assert(!super::verification::valid_record_at(old_data, old_offset));
                assert(super::verification::next_post(
                    old_data, old_offset, old_data, cur_offset, None
                ));
                super::verification::lemma_next_ensures(
                    old(self), self, None, old_data, old_offset, old_data, cur_offset
                );
            }
            return None;
        }
        #[cfg_attr(
            all(feature = "verus", verus_only),
            verus_spec(
                invariant
                    self.data@ == old(self).data@,
                    old(self).offset <= self.offset,
                    self.offset <= self.data@.len(),
                    old(self).offset as int == self.offset as int
                        || !super::verification::valid_record_at(
                            old(self).data@,
                            old(self).offset as int,
                        ),
                decreases self.data@.len() - self.offset
            )
        )]
        while self.offset < self.data.len() {
            let remaining = &self.data[self.offset..];
            if remaining.len() < 8 {
                #[cfg(verus_only)]
                proof! {
                    let old_data = old(self).data@;
                    let old_offset = old(self).offset as int;
                    let cur_offset = self.offset as int;
                    assert(self.data@ == old_data);
                    assert(old_offset <= cur_offset);
                    assert(cur_offset <= old_data.len());
                    assert(!super::verification::valid_record_at(old_data, old_offset));
                    assert(super::verification::next_post(
                        old_data, old_offset, old_data, cur_offset, None
                    ));
                    super::verification::lemma_next_ensures(
                        old(self), self, None, old_data, old_offset, old_data, cur_offset
                    );
                }
                return None;
            }

            let rec_len = read_u16_le(&remaining[4..6]);
            if rec_len < 8 || rec_len as usize > remaining.len() {
                #[cfg(verus_only)]
                proof! {
                    let old_data = old(self).data@;
                    let old_offset = old(self).offset as int;
                    let cur_offset = self.offset as int;
                    assert(self.data@ == old_data);
                    assert(old_offset <= cur_offset);
                    assert(cur_offset <= old_data.len());
                    assert(!super::verification::valid_record_at(old_data, old_offset));
                    assert(super::verification::next_post(
                        old_data, old_offset, old_data, cur_offset, None
                    ));
                    super::verification::lemma_next_ensures(
                        old(self), self, None, old_data, old_offset, old_data, cur_offset
                    );
                }
                return None;
            }

            let entry_offset = self.offset;
            let entry_data = &remaining[..rec_len as usize];
            self.offset += rec_len as usize;

            let parsed = Ext4DirEntryInfo::parse_from_bytes(entry_data);
            if let Some(entry_info) = &parsed {
                #[cfg(verus_only)]
                proof! {
                    let old_data = old(self).data@;
                    let old_offset = old(self).offset as int;
                    let entry_offset_i = entry_offset as int;
                    let rec_len_i = rec_len as int;
                    assert(self.data@ == old_data);
                    assert(self.offset == entry_offset + rec_len as usize);
                    assert(remaining@ == old_data.subrange(entry_offset_i, old_data.len() as int));
                    assert(rec_len_i == le_u16_at(old_data, entry_offset_i + 4) as int);
                    assert(entry_data@ == old_data.subrange(entry_offset_i, entry_offset_i + rec_len_i));
                    assert(entry_info.inode == le_u32_at(old_data, entry_offset_i));
                    assert(entry_info.file_type == old_data[entry_offset_i + 7]);
                    assert(entry_info.name@ == entry_name(entry_data@));
                    assert(entry_info.name@.len() == old_data[entry_offset_i + 6] as int);
                    assert(super::verification::next_post(
                        old_data,
                        old_offset,
                        self.data@,
                        self.offset as int,
                        Some((
                            Ext4DirEntryInfo {
                                inode: entry_info.inode,
                                file_type: entry_info.file_type,
                                name: entry_info.name,
                            },
                            entry_offset,
                        )),
                    ));
                    super::verification::lemma_next_ensures(
                        old(self),
                        self,
                        Some((
                            Ext4DirEntryInfo {
                                inode: entry_info.inode,
                                file_type: entry_info.file_type,
                                name: entry_info.name,
                            },
                            entry_offset,
                        )),
                        old_data,
                        old_offset,
                        self.data@,
                        self.offset as int,
                    );
                }
                return Some((
                    Ext4DirEntryInfo {
                        inode: entry_info.inode,
                        file_type: entry_info.file_type,
                        name: entry_info.name,
                    },
                    entry_offset,
                ));
            }
            #[cfg(verus_only)]
            proof! {
                let old_data = old(self).data@;
                let old_offset = old(self).offset as int;
                let entry_offset_i = entry_offset as int;
                assert(!super::verification::entry_parse_ok(entry_data@));
                if entry_offset_i == old_offset {
                    assert(!super::verification::valid_record_at(old_data, old_offset));
                }
            }
        }

        #[cfg(verus_only)]
        proof! {
            let old_data = old(self).data@;
            let old_offset = old(self).offset as int;
            let cur_offset = self.offset as int;
            assert(self.data@ == old_data);
            assert(old_offset <= cur_offset);
            assert(cur_offset <= old_data.len());
            assert(!super::verification::valid_record_at(old_data, old_offset));
            assert(super::verification::next_post(
                old_data, old_offset, old_data, cur_offset, None
            ));
            super::verification::lemma_next_ensures(
                old(self), self, None, old_data, old_offset, old_data, cur_offset
            );
        }
        None
    }
}
