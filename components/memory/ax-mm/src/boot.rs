//! Policy for switching from the boot mappings to the kernel's private root.

use alloc::vec::Vec;

use ax_memory_addr::{MemoryAddr, PhysAddr, PhysAddrRange, VirtAddrRange};
use ax_plat::mem::{MemRegionFlags, PhysMemRegion, memory_regions, phys_to_virt};
use page_table_generic::{FrameAllocator, PageTable, PageTableEntry, PageTableRef, TableMeta};

use crate::{
    AddrSpace, MmError, MmResult, boot_direct_map_max_leaf_size, checked_align_up_4k,
    paging::MappingFlags, reg_flag_to_map_flag,
};

/// Only these live mappings can be inherited. The physical inventory supplies
/// the backing and permissions, and the platform selects the final alias.
pub(super) struct RequiredMapping {
    range: VirtAddrRange,
    physical: PhysAddr,
    flags: MappingFlags,
}

const REQUIRED: MemRegionFlags = MemRegionFlags::KERNEL_IMAGE.union(MemRegionFlags::PER_CPU);

pub(super) fn map_runtime_memory(space: &mut AddrSpace) -> MmResult<Vec<RequiredMapping>> {
    let excluded = excluded_pages()?;
    let mut required = Vec::new();
    for region in memory_regions().filter(|r| !r.flags.contains(MemRegionFlags::NO_MAP)) {
        for_each_allowed_range(region, &excluded, |pages| {
            if let Some(mapping) = map_region(space, pages, region.flags)? {
                required.try_reserve(1).map_err(|_| MmError::NoMemory)?;
                required.push(mapping);
            }
            Ok(())
        })?;
    }
    Ok(required)
}

fn excluded_pages() -> MmResult<Vec<PhysAddrRange>> {
    let mut excluded = Vec::new();
    for region in
        memory_regions().filter(|r| r.size != 0 && r.flags.contains(MemRegionFlags::NO_MAP))
    {
        if region.flags.intersects(REQUIRED) {
            return Err(MmError::BadState("required boot memory is excluded"));
        }
        excluded.try_reserve(1).map_err(|_| MmError::NoMemory)?;
        excluded.push(page_cover(region)?);
    }
    Ok(excluded)
}

fn page_cover(region: PhysMemRegion) -> MmResult<PhysAddrRange> {
    let end = region
        .paddr
        .as_usize()
        .checked_add(region.size)
        .ok_or(MmError::InvalidInput("boot physical range overflows"))?;
    Ok(PhysAddrRange::new(
        region.paddr.align_down_4k(),
        checked_align_up_4k(end)?,
    ))
}

/// A byte-granular exclusion wins over either neighbour's page rounding.
/// The platform inventory is sorted, so rounded exclusions stay in order.
fn for_each_allowed_range(
    region: PhysMemRegion,
    excluded: &[PhysAddrRange],
    mut visit: impl FnMut(PhysAddrRange) -> MmResult,
) -> MmResult {
    if region.size == 0 {
        return Ok(());
    }
    let mut pages = page_cover(region)?;
    for deny in &excluded[excluded.partition_point(|r| r.end <= pages.start)..] {
        if deny.start >= pages.end {
            break;
        }
        if region.flags.intersects(REQUIRED) {
            return Err(MmError::BadState(
                "required boot page overlaps an exclusion",
            ));
        }
        if deny.start > pages.start {
            visit(PhysAddrRange::new(pages.start, deny.start))?;
        }
        if deny.end >= pages.end {
            return Ok(());
        }
        pages.start = pages.start.max(deny.end);
    }
    visit(pages)
}

fn map_region(
    space: &mut AddrSpace,
    pages: PhysAddrRange,
    usage: MemRegionFlags,
) -> MmResult<Option<RequiredMapping>> {
    let start = phys_to_virt(pages.start);
    let range = VirtAddrRange::try_from_start_size(start, pages.size())
        .ok_or(MmError::InvalidInput("boot virtual range overflows"))?;
    if !space.contains_range(start, pages.size()) {
        // Hardware windows such as the LoongArch DMW bypass the walker.
        // The kernel image itself must always be page-table backed.
        if usage.contains(MemRegionFlags::KERNEL_IMAGE) {
            return Err(MmError::BadState("kernel image outside kernel page table"));
        }
        return Ok(None);
    }
    let flags = reg_flag_to_map_flag(usage);
    space.map_boot_linear(
        start,
        pages.start,
        pages.size(),
        flags,
        boot_direct_map_max_leaf_size(usage),
    )?;
    Ok(usage.intersects(REQUIRED).then_some(RequiredMapping {
        range,
        physical: pages.start,
        flags,
    }))
}

/// All other boot aliases, including temporary identity mappings, stay private
/// to the boot table. An occupied root can still have holes below it.
pub(super) fn preserve_boot_mappings<T: TableMeta, A: FrameAllocator>(
    table: &mut PageTable<T, A>,
    source: &PageTableRef<T, A>,
    required: &[RequiredMapping],
) -> MmResult {
    let span = table
        .mapping_size_for_level(PageTableRef::<T, A>::table_levels())
        .ok_or(MmError::BadState("missing page-table root level"))?;
    for mapping in required {
        let mut start = mapping.range.start;
        while start < mapping.range.end {
            let remaining = span - start.as_usize() % span;
            let size = remaining.min(mapping.range.end - start);
            if size == span && table.root_entry_is_unused(start) {
                table.clone_missing_root_entries_from(source, start, size)?;
            } else {
                table.copy_missing_leaves_from(source, start, size)?;
            }
            start += size;
        }
    }
    Ok(())
}

pub(super) fn validate_kernel_mappings<T: TableMeta, A: FrameAllocator>(
    table: &PageTableRef<T, A>,
    source: &PageTableRef<T, A>,
    required: &[RequiredMapping],
) -> MmResult
where
    T::P: PageTableEntry<PteConfig = MappingFlags>,
{
    for mapping in required {
        let mut va = mapping.range.start;
        while va < mapping.range.end {
            let expected = mapping.physical + (va - mapping.range.start);
            let (old_pa, _, old_size) = source.query(va)?;
            let (pa, flags, size) = table.query(va)?;
            if old_pa != expected || pa != expected {
                return Err(MmError::BadState(
                    "critical boot mapping changed physical address",
                ));
            }
            if flags != mapping.flags {
                return Err(MmError::BadState(
                    "critical boot mapping has incorrect permissions",
                ));
            }
            // Both leaves are linear only up to the next boundary in either table.
            let stride = size.min(old_size);
            va += (stride - va.as_usize() % stride).min(mapping.range.end - va);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;

    use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr};

    use super::*;

    // Real native descriptors, with no privileged TLB instructions on the host.
    #[derive(Clone, Copy)]
    struct Host;

    impl TableMeta for Host {
        type P = ax_cpu::paging::Pte;
        const PAGE_SIZE: usize = PAGE_SIZE_4K;
        const LEVEL_BITS: &[usize] = &[9, 9, 9];
        const MAX_BLOCK_LEVEL: usize = 2;
        fn flush(_: Option<VirtAddr>) {}
    }

    #[repr(align(4096))]
    struct Page {
        _bytes: [u8; PAGE_SIZE_4K],
    }

    impl FrameAllocator for Host {
        fn alloc_frame(&self) -> Option<PhysAddr> {
            let page = Box::new(Page {
                _bytes: [0; PAGE_SIZE_4K],
            });
            Some((Box::into_raw(page) as usize).into())
        }

        fn dealloc_frame(&self, pa: PhysAddr) {
            // SAFETY: only the table owning this frame releases the aligned
            // Box transferred by alloc_frame, once, after detaching it.
            unsafe { drop(Box::from_raw(pa.as_usize() as *mut Page)) };
        }

        fn phys_to_virt(&self, pa: PhysAddr) -> *mut u8 {
            pa.as_usize() as *mut u8
        }
    }

    #[test]
    fn takeover_preserves_only_the_requested_pages_across_root_boundaries() {
        let mut source = PageTable::<Host, Host>::new(Host).unwrap();
        let mut target = PageTable::<Host, Host>::new(Host).unwrap();
        let boundary = 1 << 30;
        let base = boundary - 2 * PAGE_SIZE_4K;
        let pa = PhysAddr::from_usize(0x80_0000);
        let rx = MappingFlags::READ | MappingFlags::EXECUTE;
        source
            .map_linear_pages(base.into(), pa, 5 * PAGE_SIZE_4K, rx, false)
            .unwrap();
        // A more restrictive runtime leaf already occupies the first root.
        target
            .map_page(base.into(), pa, PAGE_SIZE_4K, MappingFlags::READ)
            .unwrap();
        let required = [RequiredMapping {
            range: VirtAddrRange::from_start_size((base + PAGE_SIZE_4K).into(), 2 * PAGE_SIZE_4K),
            physical: pa + PAGE_SIZE_4K,
            flags: rx,
        }];
        preserve_boot_mappings(&mut target, &source, &required).unwrap();
        assert_eq!(target.query(base.into()).unwrap().1, MappingFlags::READ);
        assert!(target.query((boundary + PAGE_SIZE_4K).into()).is_err());
        validate_kernel_mappings(&target, &source, &required).unwrap();
        target
            .protect_page(boundary.into(), MappingFlags::READ)
            .unwrap();
        assert!(validate_kernel_mappings(&target, &source, &required).is_err());

        let mut conflict = PageTable::<Host, Host>::new(Host).unwrap();
        conflict
            .map_page(boundary.into(), pa, PAGE_SIZE_4K, rx)
            .unwrap();
        preserve_boot_mappings(&mut conflict, &source, &required).unwrap();
        assert!(validate_kernel_mappings(&conflict, &source, &required).is_err());
        assert_eq!(
            source.translate_phys(boundary.into()),
            Ok(pa + 2 * PAGE_SIZE_4K)
        );
    }

    #[test]
    fn a_larger_runtime_block_cannot_hide_a_wrong_boot_frame() {
        let mut source = PageTable::<Host, Host>::new(Host).unwrap();
        let mut target = PageTable::<Host, Host>::new(Host).unwrap();
        let start = VirtAddr::from_usize(1 << 30);
        let pa = PhysAddr::from_usize(0x80_0000);
        let flags = MappingFlags::READ;
        target.map_page(start, pa, 2 * 1024 * 1024, flags).unwrap();
        source.map_page(start, pa, PAGE_SIZE_4K, flags).unwrap();
        source
            .map_page(
                start + PAGE_SIZE_4K,
                pa + 2 * PAGE_SIZE_4K,
                PAGE_SIZE_4K,
                flags,
            )
            .unwrap();
        let required = [RequiredMapping {
            range: VirtAddrRange::from_start_size(start, 2 * PAGE_SIZE_4K),
            physical: pa,
            flags,
        }];
        preserve_boot_mappings(&mut target, &source, &required).unwrap();
        assert!(matches!(
            validate_kernel_mappings(&target, &source, &required),
            Err(MmError::BadState(_))
        ));
        assert_eq!(
            target.translate_phys(start + PAGE_SIZE_4K),
            Ok(pa + PAGE_SIZE_4K)
        );
    }

    #[test]
    fn partial_page_exclusion_splits_ram_and_rejects_required_pages() {
        let excluded = page_cover(PhysMemRegion::new_reserved(0x2fff, 2, "excluded")).unwrap();
        let mut region = PhysMemRegion::new_reserved(0x1000, 0x4000, "ram");
        let mut allowed = Vec::new();
        for_each_allowed_range(region, &[excluded], |pages| {
            allowed.push(pages);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            allowed,
            [
                PhysAddrRange::new(0x1000.into(), 0x2000.into()),
                PhysAddrRange::new(0x4000.into(), 0x5000.into()),
            ]
        );
        region.flags |= MemRegionFlags::KERNEL_IMAGE;
        assert!(for_each_allowed_range(region, &[excluded], |_| panic!("excluded image")).is_err());
    }
}
