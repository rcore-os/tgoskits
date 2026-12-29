//! Private CpuMask bookkeeping: set, combine, traverse and clear bits.
//! It never reads or changes the CPU that actually runs this code.
#![cfg_attr(not(test), no_std, no_main)]

#[cfg(not(test))]
mod runtime;

use core::hint::black_box;

use ax_cpumask::CpuMask;

#[cfg(not(test))]
const ABI: [u8; 8] = *b"AXCM0001";
const SIZE: usize = 64;
type State = CpuMask<SIZE>;

fn sorted(a: usize, b: usize, c: usize) -> [usize; 3] {
    let mut values = [a, b, c];
    if values[0] > values[1] {
        values.swap(0, 1);
    }
    if values[1] > values[2] {
        values.swap(1, 2);
    }
    if values[0] > values[1] {
        values.swap(0, 1);
    }
    values
}

fn probe(mask: &mut State, first: u32, second: u32) -> Option<u64> {
    *mask = State::new();
    let low = black_box(first) as usize;
    let high = black_box(second) as usize;
    let extra = low ^ high;
    // Two distinct in-range indices plus a third that is neither of them.
    if low == 0 || low >= high || high >= SIZE || extra >= SIZE || extra == low || extra == high {
        return None;
    }
    // set() reports the previous value, and both bits start cleared.
    if mask.set(low, true) || mask.set(high, true) || !mask.set(low, true) {
        return None;
    }
    // Counts, membership and all four scan directions must agree with the
    // two bits that were really stored.
    let stored = black_box(*mask);
    if stored.len() != 2
        || stored.is_empty()
        || stored.is_full()
        || !stored.get(low)
        || !stored.get(high)
        || stored.get(extra)
        || stored.first_index()? != low
        || stored.next_index(low)? != high
        || stored.last_index()? != high
        || stored.prev_index(high)? != low
    {
        return None;
    }
    let mut other = State::new();
    if other.set(high, true) || other.set(extra, true) {
        return None;
    }
    let other = black_box(other);
    // Union, intersection and symmetric difference of the two real masks.
    let union = black_box(stored | other);
    let both = black_box(stored & other);
    let either = black_box(stored ^ other);
    let order = sorted(low, high, extra);
    if union.len() != 3
        || both.len() != 1
        || either.len() != 2
        || both.first_index()? != high
        || both.last_index()? != high
        || either.first_index()? != low.min(extra)
        || either.last_index()? != low.max(extra)
    {
        return None;
    }
    // Traverse the union forwards and backwards through the real iterator.
    let reversed = [order[2], order[1], order[0]];
    let mut forwards = [usize::MAX; 3];
    let mut count = 0_usize;
    for bit in black_box(&union) {
        if count >= 3 || bit != order[count] {
            return None;
        }
        forwards[count] = bit;
        count += 1;
    }
    if count != 3 || forwards != order {
        return None;
    }
    let mut backwards = [usize::MAX; 3];
    let mut count = 0_usize;
    for bit in black_box(&union).into_iter().rev() {
        if count >= 3 || bit != reversed[count] {
            return None;
        }
        backwards[count] = bit;
        count += 1;
    }
    if count != 3 || backwards != reversed {
        return None;
    }
    // Clear the low bit: the previous value must be true and the live mask
    // must then hold exactly the high bit.
    if !mask.set(low, false) || mask.len() != 1 || mask.get(low) || !mask.get(high) {
        return None;
    }
    let cleared = black_box(*mask);
    // What the union lost is the cleared bit plus the extra bit that only
    // the second mask carried.
    let removed = black_box(union & !cleared);
    let only_cleared = black_box(removed & !other);
    if removed.len() != 2
        || only_cleared.len() != 1
        || cleared.last_index()? != high
        || only_cleared.first_index()? != low
    {
        return None;
    }
    let lower = u32::try_from(only_cleared.first_index()?).ok()?;
    let upper = u32::try_from(cleared.last_index()?).ok()?;
    Some(u64::from(lower) << 32 | u64::from(upper))
}

#[test]
fn dynamic_bits_are_set_combined_traversed_and_cleared() {
    let mut mask = State::new();
    assert_eq!(probe(&mut mask, 0, 1), None);
    assert_eq!(probe(&mut mask, 1, 1), None);
    assert_eq!(probe(&mut mask, 32, 64), None);
    for round in 1..=31_u32 {
        let second = round + 31;
        assert_eq!(
            probe(&mut mask, round, second),
            Some(u64::from(round) << 32 | u64::from(second))
        );
        assert_eq!(mask.len(), 1);
        assert!(!mask.get(round as usize));
        assert!(mask.get(second as usize));
        assert_eq!(mask.first_index(), Some(second as usize));
    }
}
