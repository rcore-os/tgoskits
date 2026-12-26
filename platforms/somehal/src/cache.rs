//! Data-cache maintenance helpers exposed through SomeHAL.

pub use someboot::DCacheOp;

/// Maintains a data-cache range using the active platform implementation.
pub fn dcache_range(op: DCacheOp, addr: *const u8, size: usize) {
    someboot::mem::dcache_range(op, addr, size);
}
