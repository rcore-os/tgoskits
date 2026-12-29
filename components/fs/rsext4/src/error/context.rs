//! Structured context carried alongside an ext4 domain error.

use core::fmt;

#[cfg(feature = "verus")]
use vstd::prelude::*;

/// Structured details explaining where an ext4 operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum ErrorContext {
    /// A block index was outside the supported filesystem block range.
    BlockRange {
        /// Block index that was rejected.
        block_id: u32,
        /// Exclusive upper bound on valid block indices.
        max_blocks: u64,
    },
    /// A block size did not match a required size.
    BlockSize {
        /// Block size supplied by the caller.
        size: usize,
        /// Block size required by the operation.
        expected: usize,
    },
    /// A caller-provided buffer was too small for an operation.
    BufferSize {
        /// Number of bytes available in the buffer.
        provided: usize,
        /// Minimum number of bytes required.
        required: usize,
    },
    /// An offset did not satisfy an alignment requirement.
    Alignment {
        /// Byte offset that failed validation.
        offset: u64,
        /// Required alignment in bytes.
        alignment: u32,
    },
    /// Identifies the operation that reported the error.
    Operation {
        /// Stable operation name used in diagnostics.
        op: &'static str,
    },
    /// An unsupported or incompatible on-disk feature bit was encountered.
    Feature {
        /// Feature category containing the offending bits.
        set: FeatureSet,
        /// Raw feature bits that are unsupported.
        bits: u32,
    },
    /// A required runtime capability was not provided by the host.
    Capability {
        /// Name of the missing capability.
        name: &'static str,
    },
    /// A completed transaction boundary requires lock-external progress.
    JournalProgress,
    /// A fixed-offset disk-format write hit an output buffer shorter than the
    /// field requires. `site` names the field or serialization region.
    BadSlice {
        site: &'static str,
        need: usize,
        got: usize,
    },
    /// A computed byte range fell outside the available buffer.
    BadRange {
        site: &'static str,
        start: usize,
        end: usize,
        len: usize,
    },
}

/// Identifies which ext4 superblock feature word contains unsupported bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum FeatureSet {
    /// Incompatible feature bits that prevent safe access.
    Incompatible,
    /// Read-only-compatible feature bits that prevent read-write mounting.
    ReadOnlyCompatible,
}

impl fmt::Display for ErrorContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorContext::BlockRange {
                block_id,
                max_blocks,
            } => write!(f, "block_id={block_id}, max_blocks={max_blocks}"),
            ErrorContext::BlockSize { size, expected } => {
                write!(f, "size={size}, expected={expected}")
            }
            ErrorContext::BufferSize { provided, required } => {
                write!(f, "provided={provided}, required={required}")
            }
            ErrorContext::Alignment { offset, alignment } => {
                write!(f, "offset={offset}, alignment={alignment}")
            }
            ErrorContext::Operation { op } => write!(f, "op={op}"),
            ErrorContext::Feature { set, bits } => write!(f, "set={set:?}, bits={bits:#x}"),
            ErrorContext::Capability { name } => write!(f, "capability={name}"),
            ErrorContext::JournalProgress => write!(f, "journal requires lock-external progress"),
            ErrorContext::BadSlice { site, need, got } => {
                write!(f, "bad_slice site={site} need={need} got={got}")
            }
            ErrorContext::BadRange {
                site,
                start,
                end,
                len,
            } => write!(f, "bad_range site={site} range={start}..{end} len={len}"),
        }
    }
}
