//! Kani harnesses for the directory entry parse and the directory block walk: each is total, the
//! walk ends, and every name it returns lies inside its own record. Behind `#[cfg(kani)]`, so only
//! `cargo kani` compiles them.

use super::{DirEntryIterator, Ext4DirEntryInfo};

/// **`Ext4DirEntryInfo::parse_from_bytes` is total on every slice of up to 24 bytes**, and the
/// name it returns lies inside the slice, after the eight-byte entry header.
#[kani::proof]
#[kani::unwind(2)]
fn directory_entry_parse_is_total() {
    let storage: [u8; 24] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= storage.len());
    let data = &storage[..length];
    if let Some(entry) = Ext4DirEntryInfo::parse_from_bytes(data) {
        let start = data.as_ptr() as usize;
        let name = entry.name.as_ptr() as usize;
        assert!(name == start + 8);
        assert!(name + entry.name.len() <= start + data.len());
        assert_eq!(entry.name.len(), usize::from(data[6]));
        assert_eq!(entry.file_type, data[7]);
        assert!(entry.inode != 0);
    }
    kani::cover!(
        Ext4DirEntryInfo::parse_from_bytes(data).is_some(),
        "entry_parse_succeeds"
    );
}

/// **Walking a directory block of up to 24 bytes ends**, after at most one step per eight bytes,
/// and every entry it yields, name included, lies inside the record it was read from, and that
/// record inside the block.
#[kani::proof]
#[kani::unwind(5)]
#[kani::solver(cadical)]
fn directory_block_walk_ends_inside_its_block() {
    let storage: [u8; 24] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= storage.len());
    let block = &storage[..length];
    let start = block.as_ptr() as usize;
    let mut steps = 0usize;
    let mut previous_offset = None;
    let mut first_twelve = false;
    let mut two_twelve_byte_records = false;
    for (entry, offset) in DirEntryIterator::new(block) {
        steps += 1;
        assert!(steps <= block.len() / 8);
        assert!(previous_offset.is_none_or(|previous| offset >= previous + 8));
        previous_offset = Some(offset);
        let rec_len = usize::from(u16::from_le_bytes([block[offset + 4], block[offset + 5]]));
        assert!(offset + rec_len <= block.len());
        let name = entry.name.as_ptr() as usize;
        assert!(name == start + offset + 8);
        assert!(name + entry.name.len() <= start + offset + rec_len);
        if steps == 1 && offset == 0 && rec_len == 12 && entry.name.len() == 1 {
            first_twelve = true;
        }
        if first_twelve && steps == 2 && offset == 12 && rec_len == 12 && entry.name.len() == 1 {
            two_twelve_byte_records = true;
        }
    }
    kani::cover!(steps >= 2, "walk_yields_multiple_entries");
    kani::cover!(two_twelve_byte_records, "two_twelve_byte_records");
}

/// **A 24-byte block holding two valid 12-byte records yields exactly offsets 0 and 12, then
/// stops.** The two records each have a non-zero inode and a one-byte name, and neither record is
/// skipped nor repeated.
#[kani::proof]
#[kani::unwind(3)]
fn directory_block_yields_two_twelve_byte_records() {
    let storage: [u8; 24] = kani::any();
    kani::assume(u32::from_le_bytes([storage[0], storage[1], storage[2], storage[3]]) != 0);
    kani::assume(u32::from_le_bytes([storage[12], storage[13], storage[14], storage[15]]) != 0);
    let mut block = storage;
    block[4..6].copy_from_slice(&12u16.to_le_bytes());
    block[6] = 1;
    block[16..18].copy_from_slice(&12u16.to_le_bytes());
    block[18] = 1;

    let mut iterator = DirEntryIterator::new(&block);
    let (first, first_offset) = iterator.next().expect("first record must parse");
    assert_eq!(first_offset, 0);
    assert_eq!(
        first.inode,
        u32::from_le_bytes(block[0..4].try_into().unwrap())
    );
    assert_eq!(first.file_type, block[7]);
    assert_eq!(first.name, &block[8..9]);

    let (second, second_offset) = iterator.next().expect("second record must parse");
    assert_eq!(second_offset, 12);
    assert_eq!(
        second.inode,
        u32::from_le_bytes(block[12..16].try_into().unwrap())
    );
    assert_eq!(second.file_type, block[19]);
    assert_eq!(second.name, &block[20..21]);

    assert!(iterator.next().is_none());
    assert!(iterator.next().is_none());
}
