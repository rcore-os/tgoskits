//! Models translation state without activating a table in the host process.

use core::cell::Cell;

use ax_memory_addr::{PhysAddr, VirtAddr};

use crate::arch::{
    barrier::synchronize_page_table_writes,
    paging::{HardwareAddressSpace, PagingResult},
};

std::thread_local! {
    static KERNEL_ROOT: Cell<PhysAddr> = const { Cell::new(PhysAddr::from_usize(0)) };
    static USER_ROOT: Cell<Option<PhysAddr>> = const { Cell::new(None) };
}

struct HostMmu;

// A host thread has no live translations for the modeled tables. The
// publication fence still orders its descriptor writes before completion.
crate::arch::paging::stage_one_invalidation::impl_trait! {
    impl StageOneInvalidation for HostMmu {
        fn flush(_addr: Option<VirtAddr>) {
            synchronize_page_table_writes();
        }

        fn flush_batch(_addrs: &[VirtAddr]) {
            synchronize_page_table_writes();
        }

        fn flush_leaf_batch(_addrs: &[VirtAddr]) {
            synchronize_page_table_writes();
        }

        fn prepare_break_before_make() -> PagingResult {
            Ok(())
        }

        fn flush_before_make(_addr: VirtAddr, _page_size: usize) -> PagingResult {
            synchronize_page_table_writes();
            Ok(())
        }

        fn flush_after_make(_addr: VirtAddr, _page_size: usize) -> PagingResult {
            synchronize_page_table_writes();
            Ok(())
        }

        fn complete_replaced_leaf(_addr: VirtAddr) {
            synchronize_page_table_writes();
        }

        fn publish_new_mapping(_addr: VirtAddr, _config: crate::arch::paging::MappingFlags) {
            synchronize_page_table_writes();
        }
    }
}

crate::arch::paging::kernel_mmu::impl_trait! {
    impl KernelMmu for HostMmu {
        fn read_kernel_page_table() -> PhysAddr {
            KERNEL_ROOT.get()
        }

        unsafe fn write_kernel_page_table(root: PhysAddr) {
            KERNEL_ROOT.set(root);
        }

        fn flush_tlb(_addr: Option<VirtAddr>) {
            synchronize_page_table_writes();
        }

        fn flush_tlb_range(_start: VirtAddr, _size: usize) {
            synchronize_page_table_writes();
        }

        fn address_space_tag_capacity() -> u32 {
            // The host model uses only the reserved, untagged translation state.
            1
        }

        fn update_mmu_cache(_addr: VirtAddr) {
            synchronize_page_table_writes();
        }

        fn flush_icache_all() {
            panic!("host test attempted a kernel instruction-cache flush");
        }
    }
}

crate::arch::paging::user_mmu::impl_trait! {
    impl UserMmu for HostMmu {
        fn offline_root() -> PhysAddr {
            KERNEL_ROOT.get()
        }

        fn read_user_page_table() -> PhysAddr {
            USER_ROOT.get().unwrap_or_else(|| KERNEL_ROOT.get())
        }

        unsafe fn install_address_space(
            next: HardwareAddressSpace,
            _current_root: PhysAddr,
            _same_space: bool,
        ) {
            synchronize_page_table_writes();
            USER_ROOT.set(Some(next.root()));
        }

        unsafe fn install_untagged_root(root: PhysAddr) {
            synchronize_page_table_writes();
            USER_ROOT.set(Some(root));
        }

        unsafe fn enter_lazy_kernel_address_space(_has_active_mm: bool) -> bool {
            // The host model keeps the selected software root in kernel mode.
            false
        }

        fn flush_user_tlb() {
            synchronize_page_table_writes();
        }
    }
}
