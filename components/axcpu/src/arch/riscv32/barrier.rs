//! RV32 memory ordering.

/// Orders page-table writes before any later platform invalidation.
pub fn synchronize_page_table_writes() {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

/// Orders ordinary memory accesses before a platform handoff.
pub fn data_fence() {
    // SAFETY: FENCE changes ordering only on the current hart.
    unsafe { core::arch::asm!("fence rw, rw", options(nostack)) }
}
