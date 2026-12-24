//! Contiguous memory-area bookkeeping and page-table mapping composition.
#![cfg_attr(not(test), no_std)]
#![cfg_attr(verus_only, feature(proc_macro_hygiene))]
#![doc = include_str!("../README.md")]

#[cfg(feature = "verus")]
use vstd::prelude::verus_verify;

extern crate alloc;

mod area;
mod backend;
mod gaps;
mod set;
#[cfg(verus_only)]
pub mod verification;

#[cfg(verus_only)]
pub use self::area::{
    area_backend, area_end, area_end_value, area_flags, area_max_flags, area_range,
    area_reported_flags, area_same_metadata, area_size, area_start, area_start_value,
    area_subrange, area_valid,
};

#[cfg(test)]
mod tests;

pub use self::{area::MemoryArea, backend::MappingBackend, set::MemorySet};

/// Error type for memory mapping operations.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum MappingError {
    /// Invalid parameter (e.g., `addr`, `size`, `flags`, etc.)
    #[error("invalid mapping parameter")]
    InvalidParam,
    /// The given range overlaps with an existing mapping.
    #[error("mapping already exists")]
    AlreadyExists,
    /// The backend page table is in a bad state.
    #[error("mapping backend is in a bad state")]
    BadState,
    /// A fallible operation changed part of the materialized page table but
    /// could not prove that its inverse restored every preimage.  Callers must
    /// quarantine the address-space range and repair it before reuse.
    #[error("mapping operation requires repair")]
    NeedsRepair,
}

/// A [`Result`] type with [`MappingError`] as the error type.
pub type MappingResult<T = ()> = Result<T, MappingError>;
