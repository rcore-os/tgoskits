//! Processor ordering operations used by the kernel.

/// Publishes translation-table updates and orders local memory accesses.
#[trait_ffi::def_extern_trait(mod_path = "arch::barrier", gen_caller)]
pub trait ProcessorBarriers {
    /// Publishes page-table writes before a subsequent translation invalidation.
    fn synchronize_page_table_writes();

    /// Completes prior memory accesses before subsequent accesses.
    fn data_fence();
}
