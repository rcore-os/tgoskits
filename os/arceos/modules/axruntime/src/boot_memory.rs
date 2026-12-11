//! Early global allocator construction.

pub(crate) fn init_allocator() {
    use ax_hal::mem::{MemRegionFlags, memory_regions, phys_to_virt};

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
            unsafe {
                ax_alloc::global_add_memory_compact(
                    phys_to_virt(region.paddr).as_usize(),
                    region.size,
                )
            }
            .expect("add heap memory region failed");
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
                "kexec reclaimed {managed} of {} bytes at {:#x}",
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
