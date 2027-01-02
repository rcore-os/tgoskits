//! Stable identities for serialized build inputs, independent of map iteration order.
use serde::Serialize;
use sha2::{Digest, Sha256};

pub(crate) fn signature(value: &impl Serialize) -> anyhow::Result<String> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(sha256_hex(&serde_json::to_vec(&value)?))
}

/// Encode every SHA-256 byte as two lowercase hexadecimal digits.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
