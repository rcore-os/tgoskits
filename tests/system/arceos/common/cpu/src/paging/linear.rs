//! Repeated linear mappings must preserve live blocks but repair missing leaves.

use ax_mm::{AddrSpace, MmError, paging::MappingFlags};
use ax_plat::mem::{self, MemoryAddr, PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddrRange};

const RW: MappingFlags = MappingFlags::READ.union(MappingFlags::WRITE);
const BLOCK: usize = 2 * 1024 * 1024;

pub(super) fn run() {
    // This root is private to the test. The physical addresses below are only
    // descriptor inputs; no CPU or device accesses them through it.
    let mut space = ax_mm::new_kernel_aspace().expect("isolated kernel aspace");
    repair_missing_leaf(&mut space);
    preserve_boot_block(&mut space);
    drop(space);

    // A repeated non-page-aligned iomap must reuse the live MMIO page and
    // apply the in-page offset exactly once.
    let device = mem::memory_regions()
        .find(|region| region.flags.contains(mem::DEFAULT_MMIO_FLAGS) && region.size >= PAGE)
        .expect("a mapped MMIO page");
    let offset = device.paddr + 0x34;
    let mapped = ax_mm::iomap(offset, 4).expect("map a slice of the MMIO page");
    assert_eq!(mapped, mem::phys_to_virt(offset));
    let kernel = ax_mm::kernel_aspace().lock_irqsave();
    assert_eq!(kernel.translate(mapped), Ok(offset));
    assert_eq!(
        kernel.mapping_attributes(mapped).map(|(_, size)| size),
        Ok(PAGE)
    );
}

fn repair_missing_leaf(space: &mut AddrSpace) {
    let base = space
        .find_free_area(
            space.base(),
            3 * PAGE,
            VirtAddrRange::new(space.base(), space.end()),
        )
        .expect("a free virtual range");
    let origin = PhysAddr::from_usize(0x4000_0000);
    let zero = PhysAddr::from_usize(0);
    let pages = [origin, zero, zero + PAGE];
    space
        .map_linear_pages(base, &pages, RW)
        .expect("map three linear pages");
    let middle = base + PAGE;

    // Keep the VMA set intact while withdrawing the middle leaf. On AArch64
    // an empty mapping of physical page zero is entirely unused, so the
    // second protect updates the VMA flags and skips that missing leaf,
    // matching a partial unmap after its TLB gather completed.
    space
        .protect(middle, PAGE, MappingFlags::empty())
        .expect("withdraw the middle leaf");
    space
        .protect(middle, PAGE, RW)
        .expect("restore only the VMA flags");
    assert!(space.can_access_range(middle, 2 * PAGE, RW));
    assert_eq!(space.translate(middle), Err(MmError::BadAddress));
    assert_eq!(space.translate(base), Ok(origin));
    assert_eq!(space.translate(base + 2 * PAGE), Ok(zero + PAGE));

    // The middle and following area form one linear run, but the middle leaf
    // is missing. A metadata-only check would accept this request.
    space
        .map_linear_overwrite(middle, zero, 2 * PAGE, RW)
        .expect("replace a metadata-covered mapping with a missing leaf");
    assert_eq!(space.translate(base), Ok(origin));
    assert_eq!(space.translate(middle), Ok(zero));
    assert_eq!(space.translate(base + 2 * PAGE), Ok(zero + PAGE));
    assert_eq!(space.mapping_attributes(middle), Ok((RW, PAGE)));
    assert_eq!(space.mapping_attributes(base + 2 * PAGE), Ok((RW, PAGE)));
}

fn preserve_boot_block(space: &mut AddrSpace) {
    let frame = mem::phys_ram_ranges()
        .find_map(|(start, size)| {
            let aligned = PhysAddr::from_usize(start).align_up(BLOCK);
            (aligned.as_usize() + BLOCK <= start + size).then_some(aligned)
        })
        .expect("a complete direct-mapped RAM block");
    let pa = frame + PAGE;
    let va = mem::phys_to_virt(pa);
    assert_eq!(space.mapping_attributes(va), Ok((RW, BLOCK)));

    // Rebuilding this request would split the block into base pages. A
    // successful overwrite must retain the live block without unmapping it.
    space
        .map_linear_overwrite(va, pa, PAGE, RW)
        .expect("reuse the live boot block");
    assert_eq!(space.translate(va), Ok(pa));
    assert_eq!(space.mapping_attributes(va), Ok((RW, BLOCK)));
}
