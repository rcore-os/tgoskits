//! Physical memory management.

pub use ax_memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr, VirtAddrRange, pa, va,
};
pub use ax_plat::mem::{
    CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, MemRegionFlags,
    PhysMemRegion, VirtualAddressSpaceError, VirtualAddressSpaceLayout, cpu_shared_memory_model,
    dcache_range, phys_ram_ranges, phys_to_virt, prepare_iomap, total_ram_size,
    user_aspace_needs_kernel_mappings, virt_to_phys, virtual_address_space,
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

/// Reports whether the selected platform backend executes data-cache
/// maintenance for [`dcache_range`] requests instead of a barrier alone.
///
/// The answer is forwarded from the dynamic platform selected for the build.
/// Host and unit-test builds have no running platform backend and report
/// `false` instead of claiming a capability nothing can execute.
///
/// The answer covers the maintenance backend only. It does not prove that a
/// device attached to the range is cache-incoherent, that the caller's address
/// is reachable by the issued instruction, that the caller owns every
/// intersected cache line, or that a virtual range maps to physically
/// contiguous memory; callers remain responsible for those transfer
/// preconditions.
pub fn has_dma_cache_maintenance() -> bool {
    #[cfg(any(test, feature = "host-test"))]
    {
        false
    }

    #[cfg(not(any(test, feature = "host-test")))]
    crate::platform::has_dma_cache_maintenance()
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
