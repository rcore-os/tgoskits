//! Metadata only. There is no page table to modify in this private MemorySet.
#![cfg_attr(not(test), no_std, no_main)]

#[cfg(not(test))]
mod runtime;

use core::hint::black_box;

use ax_memory_set::{MappingBackend, MappingError, MemoryArea, MemorySet};

#[cfg(not(test))]
const ABI: [u8; 8] = *b"AXMS0001";
type State = MemorySet<Intervals>;

#[derive(Clone)]
struct Intervals;

impl MappingBackend for Intervals {
    type Addr = usize;
    type Flags = u32;
    type MutationContext = ();
    type PageTable = ();

    fn map(&self, _: usize, _: usize, _: u32, _: &mut (), _: &mut ()) -> bool {
        false
    }
    fn unmap(&self, _: usize, _: usize, _: &mut (), _: &mut ()) -> bool {
        false
    }
    fn protect(&self, _: usize, _: usize, _: u32, _: &mut (), _: &mut ()) -> bool {
        false
    }
    fn split(&mut self, _: usize) -> Option<Self> {
        None
    }
}

fn probe(set: &mut State, first: u32, second: u32) -> Option<u64> {
    const PAGE: usize = 4096;
    let start = first as usize * PAGE;
    let other = second as usize * PAGE;
    for (addr, tag) in [(start, first), (other, second)] {
        let area = MemoryArea::try_new(addr, 2 * PAGE, tag, Intervals).ok()?;
        set.insert_prepared_area(area).ok()?;
    }
    let overlap = MemoryArea::try_new(black_box(start + PAGE), 2 * PAGE, 0, Intervals).ok()?;
    if set.insert_prepared_area(overlap) != Err(MappingError::AlreadyExists)
        || set.len() != 2
        || set.find(black_box(start + 2 * PAGE)).is_some()
    {
        return None;
    }
    let left = set.find(black_box(start + PAGE))?;
    let right = set.find(black_box(other + 2 * PAGE - 1))?;
    (left.start() == start && right.start() == other)
        .then(|| u64::from(left.flags()) << 32 | u64::from(right.flags()))
}

#[test]
fn overlapping_insertion_preserves_both_original_intervals() {
    let mut set = State::new();
    assert_eq!(probe(&mut set, 2, 5), Some(2 << 32 | 5));
    assert_eq!(set.len(), 2);
    assert!(set.find(4 * 4096).is_none());
    assert_eq!(set.find(3 * 4096).unwrap().flags(), 2);
    assert_eq!(probe(&mut State::new(), 2, 3), None);
}
