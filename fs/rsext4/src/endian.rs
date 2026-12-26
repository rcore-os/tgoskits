//! Endian conversion helpers for ext4 disk structures.
//!
//! ext4 metadata is stored in little-endian byte order on disk. These helpers
//! bridge the in-memory representation and the serialized on-disk layout.

use core::mem::size_of;

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(feature = "verus")]
pub(crate) mod verification;

/// Reads a `u16` from little-endian bytes.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires bytes@.len() >= 2,
        ensures ret == verification::le_u16_at(bytes@, 0)
    )
)]
pub fn read_u16_le(bytes: &[u8]) -> u16 {
    (bytes[0] as u16) | ((bytes[1] as u16) << 8)
}

/// Reads a `u32` from little-endian bytes.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires bytes@.len() >= 4,
        ensures ret == verification::le_u32_at(bytes@, 0)
    )
)]
pub fn read_u32_le(bytes: &[u8]) -> u32 {
    (bytes[0] as u32)
        | ((bytes[1] as u32) << 8)
        | ((bytes[2] as u32) << 16)
        | ((bytes[3] as u32) << 24)
}

/// Reads a `u64` from little-endian bytes.
#[inline]
#[cfg_attr(
    feature = "verus",
    verus_spec(ret =>
        requires bytes@.len() >= 8,
        ensures ret == verification::le_u64_at(bytes@, 0)
    )
)]
pub fn read_u64_le(bytes: &[u8]) -> u64 {
    (bytes[0] as u64)
        | ((bytes[1] as u64) << 8)
        | ((bytes[2] as u64) << 16)
        | ((bytes[3] as u64) << 24)
        | ((bytes[4] as u64) << 32)
        | ((bytes[5] as u64) << 40)
        | ((bytes[6] as u64) << 48)
        | ((bytes[7] as u64) << 56)
}

/// Writes a `u16` as little-endian bytes.
#[inline]
pub fn write_u16_le(value: u16, bytes: &mut [u8]) {
    let le_bytes = value.to_le_bytes();
    bytes[0] = le_bytes[0];
    bytes[1] = le_bytes[1];
}

/// Writes a `u32` as little-endian bytes.
#[inline]
pub fn write_u32_le(value: u32, bytes: &mut [u8]) {
    let le_bytes = value.to_le_bytes();
    bytes[0..4].copy_from_slice(&le_bytes);
}

/// Writes a `u64` as little-endian bytes.
#[inline]
pub fn write_u64_le(value: u64, bytes: &mut [u8]) {
    let le_bytes = value.to_le_bytes();
    bytes[0..8].copy_from_slice(&le_bytes);
}

/// Trait for types that can be serialized to and from on-disk byte slices.
pub trait DiskFormat: Sized {
    /// Deserializes from on-disk bytes.
    fn from_disk_bytes(bytes: &[u8]) -> Self;

    /// Serializes into on-disk bytes.
    fn to_disk_bytes(&self, bytes: &mut [u8]);

    /// Returns the serialized on-disk size in bytes.
    fn disk_size() -> usize {
        size_of::<Self>()
    }
}
