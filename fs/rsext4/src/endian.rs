//! Endian conversion helpers for ext4 disk structures.
//!
//! ext4 metadata is stored in little-endian byte order on disk. These helpers
//! bridge the in-memory representation and the serialized on-disk layout.

use core::mem::size_of;

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(feature = "verus")]
pub(crate) mod verification;

use crate::error::{Ext4Error, Ext4Result};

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

    /// Minimum destination length that [`to_disk_bytes`](Self::to_disk_bytes) writes
    /// without panicking. Defaults to [`disk_size`](Self::disk_size); override where
    /// a writer legitimately emits a shorter record.
    fn min_disk_bytes() -> usize {
        Self::disk_size()
    }

    /// Serializes into `bytes`, returning a typed error instead of panicking when
    /// `bytes` is shorter than [`min_disk_bytes`](Self::min_disk_bytes).
    fn to_disk_bytes_checked(&self, bytes: &mut [u8]) -> Ext4Result<()> {
        let need = Self::min_disk_bytes();
        if bytes.len() < need {
            return Err(Ext4Error::bad_slice(core::any::type_name::<Self>(), need, bytes.len()));
        }
        self.to_disk_bytes(bytes);
        Ok(())
    }
}

/// Records a rejected short destination buffer instead of panicking on write.
///
/// Retains the `fix7b` `[DFMT]` breadcrumb (counted, rate-limited to the first
/// few hits) so the wild-writer hunt still sees the short-buffer texture that
/// previously reached `to_disk_bytes`'s unguarded slice writes.
pub(crate) fn reject_short(site: &'static str, need: usize, got: usize, bytes: &[u8]) {
    use core::sync::atomic::{AtomicU32, Ordering};
    static HITS: AtomicU32 = AtomicU32::new(0);
    let hits = HITS.fetch_add(1, Ordering::Relaxed);
    if hits < 8 {
        let n = bytes.len().min(16);
        log::warn!("[DFMT] SHORT-BUF-REJECT site={} need={} got={} buf_ptr={:p} head={:02x?} hits={}", site, need, got, bytes.as_ptr(), &bytes[..n], hits + 1);
    }
}
