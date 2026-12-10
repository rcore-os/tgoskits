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

/// Transfers ranges inherited from a previous kexec execution context.
///
/// The hot receiver marks the outgoing image, stack and page tables as
/// `BootReclaimable`, so the boot allocator never used them. They become normal
/// RAM only after this kernel installed its own stack, page tables and CPU-local
/// state.
#[cfg(all(feature = "paging", not(any(test, feature = "host-test"))))]
pub(crate) fn reclaim_kexec_memory() {
    for range in ax_hal::boot::kexec_reclaim_ranges() {
        if range.len == 0 {
            continue;
        }
        let paddr = ax_hal::mem::PhysAddr::from(range.start as usize);
        let vaddr = ax_hal::mem::phys_to_virt(paddr);
        // SAFETY: `enter_uspace` snapshotted exactly the ranges still reachable
        // by the stopped caller, and the receiver replaced every active one
        // before reaching this point.
        match unsafe { ax_alloc::global_add_memory_compact(vaddr.as_usize(), range.len as usize) } {
            Ok(managed) => info!(
                "kexec reclaimed {managed} of {} bytes at {:#x}",
                range.len, range.start
            ),
            Err(error) => error!(
                "kexec retained {:#x}+{:#x}: {error:?}",
                range.start, range.len
            ),
        }
    }
}
