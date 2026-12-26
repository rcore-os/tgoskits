//! Specifications for little-endian reads from byte slices.

use vstd::prelude::*;

verus! {

/// Little-endian `u16` at `offset`, matching [`super::read_u16_le`].
pub open spec fn le_u16_at(bytes: Seq<u8>, offset: int) -> u16
    recommends
        0 <= offset && offset + 2 <= bytes.len(),
{
    (bytes[offset] as u16) | ((bytes[offset + 1] as u16) << 8)
}

/// Little-endian `u32` at `offset`, matching [`super::read_u32_le`].
pub open spec fn le_u32_at(bytes: Seq<u8>, offset: int) -> u32
    recommends
        0 <= offset && offset + 4 <= bytes.len(),
{
    (bytes[offset] as u32)
        | ((bytes[offset + 1] as u32) << 8)
        | ((bytes[offset + 2] as u32) << 16)
        | ((bytes[offset + 3] as u32) << 24)
}

/// Little-endian `u64` at `offset`, matching [`super::read_u64_le`].
pub open spec fn le_u64_at(bytes: Seq<u8>, offset: int) -> u64
    recommends
        0 <= offset && offset + 8 <= bytes.len(),
{
    (bytes[offset] as u64)
        | ((bytes[offset + 1] as u64) << 8)
        | ((bytes[offset + 2] as u64) << 16)
        | ((bytes[offset + 3] as u64) << 24)
        | ((bytes[offset + 4] as u64) << 32)
        | ((bytes[offset + 5] as u64) << 40)
        | ((bytes[offset + 6] as u64) << 48)
        | ((bytes[offset + 7] as u64) << 56)
}

/// The little-endian bytes of `value`, as `read_u16_le` reconstructs them.
pub open spec fn u16_le_bytes(value: u16) -> Seq<u8> {
    seq![(value & 0xff) as u8, ((value >> 8) & 0xff) as u8]
}

/// The little-endian bytes of `value`, as `read_u32_le` reconstructs them.
pub open spec fn u32_le_bytes(value: u32) -> Seq<u8> {
    seq![
        (value & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        ((value >> 16) & 0xff) as u8,
        ((value >> 24) & 0xff) as u8,
    ]
}

/// The little-endian bytes of `value`, as `read_u64_le` reconstructs them.
pub open spec fn u64_le_bytes(value: u64) -> Seq<u8> {
    seq![
        (value & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        ((value >> 16) & 0xff) as u8,
        ((value >> 24) & 0xff) as u8,
        ((value >> 32) & 0xff) as u8,
        ((value >> 40) & 0xff) as u8,
        ((value >> 48) & 0xff) as u8,
        ((value >> 56) & 0xff) as u8,
    ]
}

} // verus!
