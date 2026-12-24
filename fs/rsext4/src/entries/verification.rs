//! Verus specifications and lemmas for directory entry parsing and iteration.

use vstd::prelude::*;

#[cfg(verus_only)]
use super::iterator::{DirEntryIterator, Ext4DirEntryInfo};
#[cfg(verus_only)]
use crate::endian::verification::{le_u16_at, le_u32_at};

verus! {

/// The name bytes a directory entry header selects from `data`.
pub open spec fn entry_name(data: Seq<u8>) -> Seq<u8> {
    if data.len() < 8 {
        Seq::empty()
    } else {
        data.subrange(8, 8 + data[6] as int)
    }
}

/// Whether `parse_from_bytes` accepts `data`: a full eight-byte header, a nonzero
/// inode, a record length of at least eight, and a name that fits in the slice.
pub open spec fn entry_parse_ok(data: Seq<u8>) -> bool {
    if data.len() < 8 {
        false
    } else {
        le_u32_at(data, 0) != 0
            && le_u16_at(data, 4) >= 8
            && data.len() >= 8 + data[6] as int
    }
}

/// Contract of `Ext4DirEntryInfo::parse_from_bytes`.
pub open spec fn parse_from_bytes_ensures<'a>(
    data: Seq<u8>,
    ret: Option<Ext4DirEntryInfo<'a>>,
) -> bool {
    &&& (ret is Some) <==> entry_parse_ok(data)
    &&& ret is Some ==> {
        let entry = ret->0;
        &&& data.len() >= 8
        &&& entry.inode == le_u32_at(data, 0)
        &&& entry.inode != 0
        &&& entry.file_type == data[7]
        &&& entry.name@ == entry_name(data)
        &&& entry.name@.len() == data[6] as int
        &&& 8 + entry.name@.len() <= data.len()
    }
}

/// Record length of the record starting at `offset`.
pub open spec fn record_len_at(data: Seq<u8>, offset: int) -> int {
    le_u16_at(data, offset + 4) as int
}

/// Whether `offset` starts a complete, parseable directory record.
pub open spec fn valid_record_at(data: Seq<u8>, offset: int) -> bool {
    &&& 0 <= offset
    &&& offset + 8 <= data.len()
    &&& record_len_at(data, offset) >= 8
    &&& record_len_at(data, offset) <= data.len() - offset
    &&& entry_parse_ok(data.subrange(offset, offset + record_len_at(data, offset)))
}

pub open spec fn next_entry_offset(ret: Option<(Ext4DirEntryInfo, usize)>) -> int {
    match ret {
        Some(pair) => pair.1 as int,
        None => -1,
    }
}

/// Contract of `DirEntryIterator::next`: the iterator consumes whole records,
/// every accepted record and name lies inside the block, and the cursor only
/// moves forward within the block.
pub open spec fn next_post<'a>(
    old_data: Seq<u8>,
    old_offset: int,
    new_data: Seq<u8>,
    new_offset: int,
    ret: Option<(Ext4DirEntryInfo<'a>, usize)>,
) -> bool {
    &&& new_data == old_data
    &&& old_offset <= new_offset
    &&& (old_offset <= old_data.len() ==> new_offset <= old_data.len())
    &&& (old_offset > old_data.len() ==> new_offset == old_offset)
    &&& (valid_record_at(old_data, old_offset) ==> {
        &&& ret is Some
        &&& next_entry_offset(ret) == old_offset
    })
    &&& ret is Some ==> {
        let pair = ret->0;
        let entry = pair.0;
        let entry_offset = pair.1 as int;
        let rec_len = record_len_at(old_data, entry_offset);
        &&& old_offset <= entry_offset
        &&& entry_offset + 8 <= old_data.len()
        &&& rec_len >= 8
        &&& rec_len <= old_data.len() - entry_offset
        &&& new_offset == entry_offset + rec_len
        &&& entry.inode == le_u32_at(old_data, entry_offset)
        &&& entry.inode != 0
        &&& entry.file_type == old_data[entry_offset + 7]
        &&& entry.name@ == entry_name(old_data.subrange(entry_offset, entry_offset + rec_len))
        &&& entry.name@.len() == old_data[entry_offset + 6] as int
        &&& entry_offset + 8 + entry.name@.len() <= entry_offset + rec_len
    }
}

pub closed spec fn next_ensures<'a>(
    old_it: &DirEntryIterator<'a>,
    new_it: &DirEntryIterator<'a>,
    ret: Option<(Ext4DirEntryInfo<'a>, usize)>,
) -> bool {
    next_post(
        old_it.data@,
        old_it.offset as int,
        new_it.data@,
        new_it.offset as int,
        ret,
    )
}

pub(super) proof fn lemma_next_ensures<'a>(
    old_it: &DirEntryIterator<'a>,
    new_it: &DirEntryIterator<'a>,
    ret: Option<(Ext4DirEntryInfo<'a>, usize)>,
    old_data: Seq<u8>,
    old_offset: int,
    new_data: Seq<u8>,
    new_offset: int,
)
    requires
        old_it.data@ == old_data,
        old_it.offset as int == old_offset,
        new_it.data@ == new_data,
        new_it.offset as int == new_offset,
        next_post(old_data, old_offset, new_data, new_offset, ret),
    ensures
        next_ensures(old_it, new_it, ret),
{
    assert(next_ensures(old_it, new_it, ret));
}


/// The iterator contract below proves the directory walk bounds directly; the
/// prophetic iterator laws are deliberately not claimed.
#[cfg(verus_only)]
impl<'a> vstd::std_specs::iter::IteratorSpecImpl for DirEntryIterator<'a> {
    open spec fn obeys_prophetic_iter_laws(&self) -> bool {
        false
    }

    #[verifier::prophetic]
    open spec fn remaining(&self) -> Seq<Self::Item> {
        Seq::empty()
    }

    #[verifier::prophetic]
    open spec fn produces(&self) -> Seq<bool> {
        Seq::empty()
    }

    open spec fn decrease(&self) -> Option<nat> {
        None
    }

    #[verifier::prophetic]
    open spec fn peek(&self, index: int) -> Option<Self::Item> {
        None
    }
}


pub proof fn directory_entry_parse_is_total(data: Seq<u8>)
    ensures
        entry_parse_ok(data) ==> {
            &&& data.len() >= 8
            &&& data[6] as int <= 255
            &&& 8 + data[6] as int <= data.len()
        },
{
    if entry_parse_ok(data) {
        assert(data.len() >= 8);
        assert(data[6] as int <= 255);
    }
}

pub proof fn witness_entry_parse_succeeds()
    ensures
        entry_parse_ok(seq![1u8, 0u8, 0u8, 0u8, 12u8, 0u8, 1u8, 2u8, 97u8, 0u8, 0u8, 0u8]),
{
    assert(entry_parse_ok(seq![1u8, 0u8, 0u8, 0u8, 12u8, 0u8, 1u8, 2u8, 97u8, 0u8, 0u8, 0u8])) by (compute_only);
}

pub open spec fn witness_two_twelve_block() -> Seq<u8> {
    seq![
        1u8, 0u8, 0u8, 0u8, 12u8, 0u8, 1u8, 2u8, 97u8, 0u8, 0u8, 0u8,
        2u8, 0u8, 0u8, 0u8, 12u8, 0u8, 1u8, 3u8, 98u8, 0u8, 0u8, 0u8
    ]
}

pub proof fn directory_block_walk_ends_inside_its_block(
    old_data: Seq<u8>, old_offset: int, new_offset: int,
    ret: Option<(Ext4DirEntryInfo, usize)>,
)
    requires next_post(old_data, old_offset, old_data, new_offset, ret),
    ensures
        old_offset <= new_offset,
        old_offset <= old_data.len() ==> new_offset <= old_data.len(),
        ret is Some ==> {
            let pair = ret->0;
            let entry_offset = pair.1 as int;
            &&& old_offset <= entry_offset
            &&& entry_offset + 8 <= old_data.len()
            &&& new_offset == entry_offset + record_len_at(old_data, entry_offset)
            &&& 8 + pair.0.name@.len() <= record_len_at(old_data, entry_offset)
        },
{
}

pub proof fn witness_walk_yields_multiple_entries()
    ensures
        witness_two_twelve_block().len() == 24,
        valid_record_at(witness_two_twelve_block(), 0),
        valid_record_at(witness_two_twelve_block(), 12),
        entry_parse_ok(witness_two_twelve_block().subrange(0, 12)),
        entry_parse_ok(witness_two_twelve_block().subrange(12, 24)),
        forall|ret: Option<(Ext4DirEntryInfo, usize)>|
            next_post(witness_two_twelve_block(), 0, witness_two_twelve_block(), 12, ret)
                ==> ret is Some && next_entry_offset(ret) == 0,
        forall|ret: Option<(Ext4DirEntryInfo, usize)>|
            next_post(witness_two_twelve_block(), 12, witness_two_twelve_block(), 24, ret)
                ==> ret is Some && next_entry_offset(ret) == 12,
{
    assert(witness_two_twelve_block().len() == 24) by (compute_only);
    assert(valid_record_at(witness_two_twelve_block(), 0)) by (compute_only);
    assert(valid_record_at(witness_two_twelve_block(), 12)) by (compute_only);
    assert(entry_parse_ok(witness_two_twelve_block().subrange(0, 12))) by (compute_only);
    assert(entry_parse_ok(witness_two_twelve_block().subrange(12, 24))) by (compute_only);
}

pub proof fn witness_two_twelve_byte_records()
    ensures
        witness_two_twelve_block().len() == 24,
        le_u16_at(witness_two_twelve_block(), 4) == 12,
        le_u16_at(witness_two_twelve_block(), 16) == 12,
        witness_two_twelve_block()[6] == 1,
        witness_two_twelve_block()[18] == 1,
        valid_record_at(witness_two_twelve_block(), 0),
        valid_record_at(witness_two_twelve_block(), 12),
        entry_parse_ok(witness_two_twelve_block().subrange(0, 12)),
        entry_parse_ok(witness_two_twelve_block().subrange(12, 24)),
        forall|ret: Option<(Ext4DirEntryInfo, usize)>|
            next_post(witness_two_twelve_block(), 0, witness_two_twelve_block(), 12, ret)
                ==> ret is Some && next_entry_offset(ret) == 0,
        forall|ret: Option<(Ext4DirEntryInfo, usize)>|
            next_post(witness_two_twelve_block(), 12, witness_two_twelve_block(), 24, ret)
                ==> ret is Some && next_entry_offset(ret) == 12,
{
    assert(witness_two_twelve_block().len() == 24) by (compute_only);
    assert(le_u16_at(witness_two_twelve_block(), 4) == 12) by (compute_only);
    assert(le_u16_at(witness_two_twelve_block(), 16) == 12) by (compute_only);
    assert(witness_two_twelve_block()[6] == 1) by (compute_only);
    assert(witness_two_twelve_block()[18] == 1) by (compute_only);
    assert(valid_record_at(witness_two_twelve_block(), 0)) by (compute_only);
    assert(valid_record_at(witness_two_twelve_block(), 12)) by (compute_only);
    assert(entry_parse_ok(witness_two_twelve_block().subrange(0, 12))) by (compute_only);
    assert(entry_parse_ok(witness_two_twelve_block().subrange(12, 24))) by (compute_only);
}

pub proof fn directory_block_yields_two_twelve_byte_records(
    block: Seq<u8>,
)
    requires
        block.len() == 24,
        le_u32_at(block, 0) != 0,
        le_u32_at(block, 12) != 0,
        le_u16_at(block, 4) == 12,
        block[6] == 1,
        le_u16_at(block, 16) == 12,
        block[18] == 1,
    ensures
        entry_parse_ok(block.subrange(0, 12)),
        entry_parse_ok(block.subrange(12, 24)),
        valid_record_at(block, 0),
        valid_record_at(block, 12),
        forall|ret: Option<(Ext4DirEntryInfo, usize)>|
            next_post(block, 0, block, 12, ret)
                ==> ret is Some && next_entry_offset(ret) == 0,
        forall|ret: Option<(Ext4DirEntryInfo, usize)>|
            next_post(block, 12, block, 24, ret)
                ==> ret is Some && next_entry_offset(ret) == 12,
{
    assert(entry_parse_ok(block.subrange(0, 12)));
    assert(entry_parse_ok(block.subrange(12, 24)));
    assert(valid_record_at(block, 0));
    assert(valid_record_at(block, 12));
}

} // verus!
