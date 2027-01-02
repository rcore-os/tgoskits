// SPDX-License-Identifier: Apache-2.0 AND MPL-2.0
// T-Head cache maintenance migrated from someboot (周睿).
//! Local cache operations.

pub use super::asm::flush_icache_all;

/// Completes data-side preparation for subsequent local instruction synchronization.
/// This architecture needs no separate data-cache clean for coherent CPU stores;
/// callers must still perform `flush_icache_all` before executing modified text.
///
/// # Safety
/// The range must remain mapped; the caller coordinates concurrent text writes
/// and execution, including the subsequent instruction synchronization.
#[inline]
pub unsafe fn clean_dcache_range_to_pou(_range: crate::cache::CacheRange) {}

/// T-Head physical-address data-cache operation.
#[cfg(feature = "riscv-thead-mae")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TheadDataCacheOperation {
    /// Writes dirty data back without discarding the line.
    Clean,
    /// Discards complete aligned lines without writing them back.
    ///
    /// Partial edge lines are cleaned and invalidated (`dcache.cipa`) so
    /// adjacent dirty bytes sharing the same cache line are preserved.
    Invalidate,
    /// Writes dirty data back and discards the line.
    CleanInvalidate,
}

/// Data-cache line size in bytes for the T-Head C906-series cores targeted by
/// `riscv-thead-mae`.
#[cfg(feature = "riscv-thead-mae")]
pub const THEAD_DCACHE_LINE_SIZE: usize = 64;

/// Reports whether invalidating `range` on T-Head must clean partial edge
/// lines (`dcache.cipa`), so callers can order prior CPU stores first.
#[cfg(feature = "riscv-thead-mae")]
pub fn thead_invalidate_needs_clean(range: crate::cache::PhysicalCacheRange) -> bool {
    range
        .plan_invalidate(THEAD_DCACHE_LINE_SIZE)
        .into_iter()
        .flatten()
        .any(|region| region.action == crate::cache::InvalidateAction::CleanInvalidate)
}

/// Maintains physical cache lines and completes with T-Head sync.is.
/// Platform DMA fences, direction and alias ownership remain caller policy.
///
/// # Safety
/// Execute on a CPU implementing the T-Head cache instructions and the C906
/// [`THEAD_DCACHE_LINE_SIZE`] line width. The caller owns every intersecting
/// physical line and must exclude
/// conflicting CPU/device writes until the operation completes.
#[cfg(feature = "riscv-thead-mae")]
pub unsafe fn maintain_thead_dcache(
    operation: TheadDataCacheOperation,
    range: crate::cache::PhysicalCacheRange,
) {
    if range.is_empty() {
        return;
    }
    match operation {
        TheadDataCacheOperation::Clean | TheadDataCacheOperation::CleanInvalidate => {
            range.for_each_line(THEAD_DCACHE_LINE_SIZE, |line| {
                // SAFETY: the owner supplied a checked physical range on supported hardware.
                unsafe { thead_dcache_line(operation, line) };
            });
        }
        TheadDataCacheOperation::Invalidate => {
            for region in range
                .plan_invalidate(THEAD_DCACHE_LINE_SIZE)
                .into_iter()
                .flatten()
            {
                let line_op = match region.action {
                    crate::cache::InvalidateAction::Invalidate => {
                        TheadDataCacheOperation::Invalidate
                    }
                    crate::cache::InvalidateAction::CleanInvalidate => {
                        TheadDataCacheOperation::CleanInvalidate
                    }
                };
                let subrange = crate::cache::PhysicalCacheRange::new(
                    crate::PhysAddr::from_usize(region.start),
                    region.len,
                )
                .expect("planned cache sub-region fits in the original physical range");
                subrange.for_each_line(THEAD_DCACHE_LINE_SIZE, |line| {
                    // SAFETY: partial edge lines are cleaned before invalidation so
                    // adjacent dirty bytes sharing the line are preserved.
                    unsafe { thead_dcache_line(line_op, line) };
                });
            }
        }
    }
    // SAFETY: complete the implemented vendor cache instructions before return.
    unsafe {
        core::arch::asm!(".long 0x01b0000b", options(nostack));
    }
}

/// Issues one T-Head physical-address cache instruction for a single 64-byte line.
///
/// # Safety
///
/// Call on a CPU implementing the T-Head cache instructions with a line-aligned
/// physical address owned by the caller.
#[cfg(feature = "riscv-thead-mae")]
unsafe fn thead_dcache_line(operation: TheadDataCacheOperation, line: usize) {
    // SAFETY: caller upholds T-Head hardware and ownership preconditions.
    unsafe {
        match operation {
            // T-Head dcache.cpa: clean by physical address.
            TheadDataCacheOperation::Clean => {
                core::arch::asm!(".long 0x0295000b", in("a0") line, options(nostack))
            }
            // T-Head dcache.ipa: invalidate by physical address.
            TheadDataCacheOperation::Invalidate => {
                core::arch::asm!(".long 0x02a5000b", in("a0") line, options(nostack))
            }
            // T-Head dcache.cipa: clean then invalidate by physical address.
            TheadDataCacheOperation::CleanInvalidate => {
                core::arch::asm!(".long 0x02b5000b", in("a0") line, options(nostack))
            }
        }
    }
}
