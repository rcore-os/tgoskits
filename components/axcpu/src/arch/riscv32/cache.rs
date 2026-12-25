//! RV32 local instruction-cache maintenance.

pub use super::asm::flush_icache_all;

/// Completes ordinary coherent stores before instruction synchronization.
///
/// # Safety
/// The caller owns the mapped text range and excludes conflicting writes.
pub unsafe fn clean_dcache_range_to_pou(_range: crate::cache::CacheRange) {}
