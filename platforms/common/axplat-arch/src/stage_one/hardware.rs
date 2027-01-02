//! Hardware translation operations for the active stage-one tables.

use ax_cpu::{PhysAddr, VirtAddr};
use ax_plat::arch::paging::{MappingFlags, PagingResult};
#[cfg(target_arch = "aarch64")]
use page_table_generic::PagingError;
use page_table_generic::TableMeta;

use super::{NativeMeta, OfficialStageOne};

ax_plat::arch::paging::stage_one_invalidation::impl_trait! {
    impl StageOneInvalidation for OfficialStageOne {
        fn flush(addr: Option<VirtAddr>) {
            NativeMeta::flush(addr);
        }

        fn flush_batch(addrs: &[VirtAddr]) {
            NativeMeta::flush_batch(addrs);
        }

        fn flush_leaf_batch(addrs: &[VirtAddr]) {
            NativeMeta::flush_leaf_batch(addrs);
        }

        fn prepare_break_before_make() -> PagingResult {
            #[cfg(target_arch = "aarch64")]
            {
                prepare_inner_shareable_flush()
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                NativeMeta::prepare_break_before_make()
            }
        }

        fn flush_before_make(addr: VirtAddr, page_size: usize) -> PagingResult {
            #[cfg(target_arch = "aarch64")]
            {
                flush_inner_shareable(addr, page_size)
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                NativeMeta::flush_before_make(addr, page_size)
            }
        }

        fn flush_after_make(addr: VirtAddr, page_size: usize) -> PagingResult {
            #[cfg(target_arch = "aarch64")]
            {
                flush_inner_shareable(addr, page_size)
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                NativeMeta::flush_after_make(addr, page_size)
            }
        }

        fn complete_replaced_leaf(addr: VirtAddr) {
            NativeMeta::complete_replaced_leaf(addr);
        }

        fn publish_new_mapping(addr: VirtAddr, config: MappingFlags) {
            NativeMeta::publish_new_mapping(addr, config);
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn prepare_inner_shareable_flush() -> PagingResult {
    match ax_plat::mem::stage_one_tlb_domain() {
        ax_plat::mem::StageOneTlbDomain::InnerShareable => Ok(()),
        ax_plat::mem::StageOneTlbDomain::Unavailable => {
            Err(PagingError::BreakBeforeMakeDomainUnavailable)
        }
    }
}

#[cfg(target_arch = "aarch64")]
fn flush_inner_shareable(addr: VirtAddr, page_size: usize) -> PagingResult {
    prepare_inner_shareable_flush()?;
    crate::KernelMmu::flush_tlb_inner_shareable(
        (page_size == NativeMeta::PAGE_SIZE).then_some(addr),
    );
    Ok(())
}

ax_plat::arch::paging::kernel_mmu::impl_trait! {
    impl KernelMmu for OfficialStageOne {
        fn read_kernel_page_table() -> PhysAddr {
            crate::KernelMmu::read_kernel_page_table()
        }

        unsafe fn write_kernel_page_table(root: PhysAddr) {
            // SAFETY: the caller retains the root and mappings through invalidation.
            unsafe { crate::KernelMmu::write_kernel_page_table(root) };
        }

        fn flush_tlb(addr: Option<VirtAddr>) {
            crate::KernelMmu::flush_tlb(addr);
        }

        fn flush_tlb_range(start: VirtAddr, size: usize) {
            crate::KernelMmu::flush_tlb_range(start, size);
        }

        fn address_space_tag_capacity() -> u32 {
            crate::KernelMmu::address_space_tag_capacity()
        }

        fn update_mmu_cache(addr: VirtAddr) {
            ax_cpu::mmu::update_mmu_cache(addr);
        }

        fn flush_icache_all() {
            ax_cpu::cache::flush_icache_all();
        }
    }
}
