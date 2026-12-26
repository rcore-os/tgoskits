//! Initial and late transfers of exclusive boot RAM to the global allocator.

use core::num::NonZeroUsize;

use ax_hal::mem::{PAGE_SIZE_4K, PhysAddr, phys_to_virt};

/// Adds one complete section. A nonzero managed size transfers the entire
/// physical interval; `None` and errors leave ownership with the caller.
///
/// # Safety
/// The caller must exclusively own this RAM, disjoint from all managed regions,
/// with a contiguous writable direct mapping for the allocator lifetime.
pub(crate) unsafe fn add_boot_memory(
    start: PhysAddr,
    size: usize,
) -> ax_alloc::AllocResult<Option<NonZeroUsize>> {
    if size == 0
        || size > isize::MAX as usize
        || !size.is_multiple_of(PAGE_SIZE_4K)
        || !start.as_usize().is_multiple_of(PAGE_SIZE_4K)
        || start.as_usize().checked_add(size).is_none()
    {
        return Err(ax_alloc::AllocError::InvalidParam);
    }
    let address = phys_to_virt(start).as_usize();
    if address == 0 || !address.is_multiple_of(PAGE_SIZE_4K) || address.checked_add(size).is_none()
    {
        return Err(ax_alloc::AllocError::InvalidParam);
    }
    // SAFETY: the caller supplies exclusive, permanently mapped RAM. The
    // checks above bound both the physical span and the direct-map slice.
    unsafe { ax_alloc::global_add_memory_compact(address, size) }.map(NonZeroUsize::new)
}

pub(crate) fn init_allocator() {
    use ax_hal::mem::{MemRegionFlags, memory_regions};

    info!("Initialize global memory allocator...");
    info!("  use {} allocator.", ax_alloc::global_allocator().name());

    // Seed the allocator with the largest region. Both page and slab allocations
    // can subsequently use every added section; compact insertion preserves
    // page-aligned fragments reclaimed from earlier boot stages.
    let mut max_region_size = 0;
    let mut max_region_paddr = 0.into();

    for region in memory_regions() {
        if region.flags.contains(MemRegionFlags::FREE) && region.size > max_region_size {
            max_region_size = region.size;
            max_region_paddr = region.paddr;
        }
    }

    for region in memory_regions() {
        if region.flags.contains(MemRegionFlags::FREE) && region.paddr == max_region_paddr {
            ax_alloc::global_init(phys_to_virt(region.paddr).as_usize(), region.size)
                .expect("initialize global allocator failed");
            break;
        }
    }

    for region in memory_regions() {
        if region.flags.contains(MemRegionFlags::FREE) && region.paddr != max_region_paddr {
            // SAFETY: the platform lists exclusive Free RAM before any user of
            // the global allocator runs. These regions do not overlap the seed.
            let managed = unsafe { add_boot_memory(region.paddr, region.size) }
                .expect("add heap memory region failed");
            if managed.is_none() {
                warn!(
                    "heap region at {:#x} too small for allocator metadata",
                    region.paddr.as_usize()
                );
            }
        }
    }
}

/// Transfers inherited pages only after the receiver replaces its CPU state.
#[cfg(all(feature = "paging", not(any(test, feature = "host-test"))))]
pub(crate) fn reclaim_kexec_memory() {
    // SAFETY: this primary CPU has bound its own stack, vectors, page tables
    // and CPU-local state. The scheduler and secondary CPUs have not started.
    unsafe { ax_hal::boot::complete_kexec_boot_takeover(reclaim_range) };
}

#[cfg(all(feature = "paging", not(any(test, feature = "host-test"))))]
fn reclaim_range(range: ax_hal::boot::PhysicalRange) -> bool {
    let paddr = ax_hal::mem::PhysAddr::from(range.start as usize);
    let vaddr = ax_hal::mem::phys_to_virt(paddr);
    // SAFETY: the takeover offers each disjoint mapped range once, after
    // verifying that it was excluded from the receiver's initial allocator.
    match unsafe { ax_alloc::global_add_memory_compact(vaddr.as_usize(), range.len as usize) } {
        Ok(managed) if managed != 0 => {
            info!(
                "kexec admitted {managed} of {} bytes at {:#x}",
                range.len, range.start
            );
            true
        }
        Ok(_) => {
            warn!(
                "kexec retained {:#x}+{:#x}: allocator metadata does not fit",
                range.start, range.len
            );
            false
        }
        Err(error) => {
            warn!(
                "kexec retained {:#x}+{:#x}: {error:?}",
                range.start, range.len
            );
            false
        }
    }
}
