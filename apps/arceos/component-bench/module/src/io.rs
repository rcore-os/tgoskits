//! Private in-memory Cursor: write, seek and read back through the real ax-io.
#![cfg_attr(not(test), no_std, no_main)]

#[cfg(not(test))]
mod runtime;

use core::hint::black_box;

use ax_io::{Cursor, Read, Seek, SeekFrom, Write};

#[cfg(not(test))]
const ABI: [u8; 8] = *b"AXIO0001";

const CAPACITY: usize = 32;
const SENTINEL: u8 = 0xa5;
const LEFT: core::ops::Range<usize> = 0..4;
const GAP: core::ops::Range<usize> = 4..8;
const MIDDLE: core::ops::Range<usize> = 8..12;
const PADDING: core::ops::Range<usize> = 12..28;
const TAIL: core::ops::Range<usize> = 28..32;

struct State {
    buffer: [u8; CAPACITY],
}

impl State {
    fn new() -> Self {
        Self {
            buffer: [SENTINEL; CAPACITY],
        }
    }
}

fn probe(state: &mut State, first: u32, second: u32) -> Option<u64> {
    if first == 0 || first >= second {
        return None;
    }
    state.buffer = [SENTINEL; CAPACITY];
    let left = black_box(first).to_le_bytes();
    let middle = black_box(second).to_le_bytes();
    let tail = (black_box(first) ^ black_box(second)).to_le_bytes();

    let mut cursor = Cursor::new(black_box(&mut state.buffer[..]));
    if cursor.write(black_box(&left)).ok()? != left.len() || cursor.position() != LEFT.end as u64 {
        return None;
    }
    if cursor.seek(SeekFrom::Current(4)).ok()? != MIDDLE.start as u64
        || cursor.position() != MIDDLE.start as u64
        || cursor.stream_position().ok()? != MIDDLE.start as u64
    {
        return None;
    }
    cursor.write_all(black_box(&middle)).ok()?;
    if cursor.position() != MIDDLE.end as u64 {
        return None;
    }
    if cursor.seek(SeekFrom::End(-4)).ok()? != TAIL.start as u64
        || cursor.position() != TAIL.start as u64
    {
        return None;
    }
    cursor.write_all(black_box(&tail)).ok()?;
    if cursor.position() != CAPACITY as u64 || cursor.stream_len().ok()? != CAPACITY as u64 {
        return None;
    }
    if cursor.seek(SeekFrom::Start(0)).ok()? != 0 || cursor.position() != 0 {
        return None;
    }
    let mut readback = [0_u8; CAPACITY];
    cursor.read_exact(&mut readback).ok()?;
    if cursor.position() != CAPACITY as u64 {
        return None;
    }

    let mut expected = [SENTINEL; CAPACITY];
    expected[LEFT].copy_from_slice(&left);
    expected[MIDDLE].copy_from_slice(&middle);
    expected[TAIL].copy_from_slice(&tail);
    if black_box(readback) != expected
        || state.buffer[GAP] != [SENTINEL; 4]
        || state.buffer[PADDING] != [SENTINEL; 16]
        || state.buffer != expected
    {
        return None;
    }
    Some((u64::from(first) << 32) | u64::from(second))
}

#[test]
fn cursor_positions_and_round_content_survive_read_back() {
    let mut state = State::new();
    assert_eq!(probe(&mut state, 0, 31), None);
    assert_eq!(probe(&mut state, 31, 31), None);
    assert_eq!(probe(&mut state, 32, 31), None);
    for round in 1..=31_u32 {
        let second = round + 31;
        assert_eq!(
            probe(&mut state, round, second),
            Some(u64::from(round) << 32 | u64::from(second))
        );
        let mut expected = [SENTINEL; CAPACITY];
        expected[LEFT].copy_from_slice(&round.to_le_bytes());
        expected[MIDDLE].copy_from_slice(&second.to_le_bytes());
        expected[TAIL].copy_from_slice(&(round ^ second).to_le_bytes());
        assert_eq!(state.buffer, expected);
    }
}
