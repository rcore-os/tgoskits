//! Physical memory management.

pub use ax_memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr, VirtAddrRange, pa, va,
};
pub use ax_plat::mem::{
    CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, MemRegionFlags,
    PhysMemRegion, VirtualAddressSpaceError, VirtualAddressSpaceLayout, cpu_shared_memory_model,
    dcache_range, dma_coherent_after_mapping_update, dma_coherent_before_map_uncached,
    dma_coherent_before_unmap_uncached, phys_ram_ranges, phys_to_virt, prepare_iomap,
    total_ram_size, user_aspace_needs_kernel_mappings, virt_to_phys, virtual_address_space,
};

/// Returns an iterator over the platform's physical memory inventory.
pub fn memory_regions() -> impl Iterator<Item = PhysMemRegion> {
    ax_plat::mem::phys_memory_regions().iter().copied()
}

/// Returns the virtual base and byte length of `cpu_id`'s reserved boot stack.
///
/// Host-test builds report a zero-length range. Platform builds panic if the
/// requested CPU has no published boot-stack metadata.
pub fn boot_stack_bounds(cpu_id: usize) -> (VirtAddr, usize) {
    #[cfg(any(test, feature = "host-test"))]
    {
        let _ = cpu_id;
        (va!(0), 0)
    }

    #[cfg(not(any(test, feature = "host-test")))]
    crate::platform::boot_stack_bounds(cpu_id)
}

/// Fills the `.bss` section with zeros.
///
/// It requires the symbols `_sbss` and `_ebss` to be defined in the linker script.
///
/// # Safety
///
/// This function is unsafe because it writes `.bss` section directly.
pub unsafe fn clear_bss() {
    unsafe {
        core::slice::from_raw_parts_mut(
            _sbss as *mut u8,
            (_ebss as *mut u8).offset_from_unsigned(_sbss as *mut u8),
        )
        .fill(0);
    }
}

#[allow(dead_code)]
unsafe extern "C" {
    fn _stext();
    fn _etext();
    fn _srodata();
    fn _erodata();
    fn _sdata();
    fn _edata();
    fn _sbss();
    fn _ebss();
    fn _skernel();
    fn _ekernel();
    fn boot_stack();
    fn boot_stack_top();
}
