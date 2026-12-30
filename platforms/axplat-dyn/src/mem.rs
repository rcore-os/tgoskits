use ax_lazyinit::OnceLock;
use ax_plat::mem::{
    CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, MemIf, MemRegionFlags,
    PhysAddr, PhysMemRegion, StageOneTlbDomain, VirtAddr, VirtAddrRange, VirtualAddressSpaceError,
    VirtualAddressSpaceLayout,
};
use heapless::Vec;
use someboot::{
    ArchTrait,
    mem::{MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType},
};

const MAX_PHYS_MEMORY_REGIONS: usize = someboot::mem::MAX_PHYS_MEMORY_REGIONS;
static REGIONS: OnceLock<Vec<PhysMemRegion, MAX_PHYS_MEMORY_REGIONS>> = OnceLock::new();
static VIRTUAL_ADDRESS_SPACE: OnceLock<
    Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError>,
> = OnceLock::new();

/// Dynamic memory layout, mappings, and cache maintenance.
pub struct Memory;

fn region_flags(descriptor: &MemoryDescriptor) -> MemRegionFlags {
    let usage = match descriptor.memory_type {
        MemoryType::KImage => MemRegionFlags::KERNEL_IMAGE,
        MemoryType::PerCpuData => MemRegionFlags::PER_CPU,
        _ => MemRegionFlags::empty(),
    };
    let MemoryMapping::Mapped {
        cache,
        writable,
        executable,
    } = descriptor.mapping
    else {
        return usage | MemRegionFlags::RESERVED | MemRegionFlags::NO_MAP;
    };
    let mut flags = usage | MemRegionFlags::READ;
    flags.set(MemRegionFlags::WRITE, writable);
    flags.set(MemRegionFlags::EXECUTE, executable);
    flags.set(MemRegionFlags::DEVICE, cache == MemoryCache::Device);
    flags.set(MemRegionFlags::UNCACHED, cache == MemoryCache::Uncached);
    flags.set(
        MemRegionFlags::FREE,
        descriptor.memory_type == MemoryType::Free,
    );
    flags.set(
        MemRegionFlags::RESERVED,
        descriptor.memory_type != MemoryType::Free,
    );
    flags.set(
        MemRegionFlags::RECLAIMABLE,
        descriptor.memory_type == MemoryType::ReclaimableInitramfs,
    );
    flags
}

fn runtime_memory_regions() -> Vec<PhysMemRegion, MAX_PHYS_MEMORY_REGIONS> {
    let mut output: Vec<PhysMemRegion, MAX_PHYS_MEMORY_REGIONS> = Vec::new();
    for descriptor in somehal::mem::memory_map() {
        let start = descriptor.physical_start;
        let end = start
            .checked_add(descriptor.size_in_bytes)
            .expect("memory range overflows");
        if start == end {
            continue;
        }
        let flags = region_flags(descriptor);
        let name = if flags.contains(MemRegionFlags::DEVICE) {
            "mmio"
        } else if flags.contains(MemRegionFlags::FREE) {
            "free memory"
        } else {
            "reserved"
        };
        output
            .push(PhysMemRegion {
                paddr: PhysAddr::from_usize(start),
                size: end - start,
                flags,
                name,
            })
            .expect("physical memory inventory capacity exceeded");
    }
    for region in &mut output {
        if region.flags.contains(MemRegionFlags::FREE) {
            let start = region.paddr.as_usize();
            let end = (start + region.size) & !(ax_plat::mem::PAGE_SIZE_4K - 1);
            let aligned = start
                .checked_next_multiple_of(ax_plat::mem::PAGE_SIZE_4K)
                .expect("RAM alignment overflows");
            region.paddr = PhysAddr::from_usize(aligned);
            region.size = end.saturating_sub(aligned);
        }
    }
    output.retain(|region| region.size != 0);
    ax_plat::mem::check_sorted_ranges_overlap(
        output
            .iter()
            .map(|region| (region.paddr.as_usize(), region.size)),
    )
    .expect("physical memory regions overlap");
    output
}

impl MemIf for Memory {
    fn cpu_shared_memory_model() -> CpuSharedMemoryModel {
        // All architectures supported by the dynamic platform require their
        // firmware/interconnect to establish coherent cacheable RAM before
        // secondary CPUs enter the generic runtime.
        #[cfg(any(
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "riscv64",
            target_arch = "x86_64"
        ))]
        {
            CpuSharedMemoryModel::Coherent
        }

        #[cfg(not(any(
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "riscv64",
            target_arch = "x86_64"
        )))]
        {
            CpuSharedMemoryModel::Unsupported
        }
    }

    fn stage_one_tlb_domain() -> StageOneTlbDomain {
        #[cfg(target_arch = "aarch64")]
        {
            // Linux-compatible AArch64 SMP boot requires all CPUs that may run
            // the kernel to receive maintenance in one coherent domain. Ports
            // must also place shared stage-one users in one Inner Shareable domain.
            StageOneTlbDomain::InnerShareable
        }

        #[cfg(not(target_arch = "aarch64"))]
        {
            StageOneTlbDomain::Unavailable
        }
    }

    fn phys_memory_regions() -> &'static [PhysMemRegion] {
        REGIONS.call_once(runtime_memory_regions).as_slice()
    }

    fn prepare_iomap(
        addr: PhysAddr,
        size: usize,
        attrs: IomapAttrs,
    ) -> Result<IomapDecision, IomapError> {
        if size == 0 {
            return Err(IomapError::InvalidInput);
        }
        let paddr: PhysAddr =
            <someboot::arch::Arch as ArchTrait>::canonicalize_paddr(addr.as_usize()).into();
        if attrs == IomapAttrs::DEVICE
            && let Some(vaddr) =
                <someboot::arch::Arch as ArchTrait>::ioremap_device(paddr.as_usize(), size)
        {
            return Ok(IomapDecision::Mapped((vaddr as usize).into()));
        }
        Ok(IomapDecision::UseGeneric(paddr))
    }

    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
        (somehal::mem::phys_to_virt(paddr.as_usize()) as usize).into()
    }

    fn virt_to_phys(vaddr: VirtAddr) -> PhysAddr {
        somehal::mem::virt_to_phys(vaddr.as_ptr()).into()
    }

    fn virtual_address_space() -> Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError> {
        *VIRTUAL_ADDRESS_SPACE.call_once(|| {
            let source = somehal::mem::virtual_address_space().map_err(|error| match error {
                someboot::mem::VirtualAddressSpaceError::InvalidRange => {
                    VirtualAddressSpaceError::InvalidRange
                }
                someboot::mem::VirtualAddressSpaceError::OverlappingRanges => {
                    VirtualAddressSpaceError::OverlappingRanges
                }
                someboot::mem::VirtualAddressSpaceError::UnsupportedAddressWidth { valen } => {
                    VirtualAddressSpaceError::UnsupportedAddressWidth { valen }
                }
            })?;
            let user = VirtAddrRange::try_from(source.user())
                .map_err(|()| VirtualAddressSpaceError::InvalidRange)?;
            let kernel = VirtAddrRange::try_from(source.kernel())
                .map_err(|()| VirtualAddressSpaceError::InvalidRange)?;
            VirtualAddressSpaceLayout::try_new(user, kernel)
        })
    }

    fn user_aspace_needs_kernel_mappings() -> bool {
        <someboot::arch::Arch as ArchTrait>::user_aspace_needs_kernel_mappings()
    }

    fn dcache_range(op: DCacheOp, addr: VirtAddr, size: usize) {
        #[cfg(target_arch = "aarch64")]
        if op == DCacheOp::Invalidate {
            invalidate_aarch64_range(addr.as_usize(), size);
            return;
        }
        somehal::cache::dcache_range(to_somehal_dcache_op(op), addr.as_usize() as *const u8, size);
    }

    fn boot_stack_bounds(cpu_id: usize) -> (VirtAddr, usize) {
        let meta = somehal::smp::cpu_meta(cpu_id)
            .unwrap_or_else(|| panic!("missing somehal PerCpuMeta for cpu_id {cpu_id}"));
        let stack_size = somehal::mem::stack_size();
        (VirtAddr::from(meta.stack_top_virt - stack_size), stack_size)
    }

    fn has_dma_cache_maintenance() -> bool {
        // Other platforms only perform a fence for these maintenance requests.
        cfg!(any(
            target_arch = "aarch64",
            all(target_arch = "riscv64", feature = "thead-mae")
        ))
    }
}

#[cfg(target_arch = "aarch64")]
fn invalidate_aarch64_range(start: usize, size: usize) {
    for (op, addr, len) in invalidate_regions(start, size, aarch64_dcache_line_size())
        .into_iter()
        .flatten()
    {
        somehal::cache::dcache_range(to_somehal_dcache_op(op), addr as *const u8, len);
    }
}

#[cfg(target_arch = "aarch64")]
fn aarch64_dcache_line_size() -> usize {
    let ctr: usize;
    // SAFETY: `CTR_EL0` is readable at the platform's kernel exception level.
    unsafe {
        core::arch::asm!(
            "mrs {ctr}, ctr_el0",
            ctr = out(reg) ctr,
            options(nomem, nostack, preserves_flags),
        );
    }
    4usize << ((ctr >> 16) & 0xf)
}

#[cfg(any(target_arch = "aarch64", test))]
fn invalidate_regions(
    start: usize,
    size: usize,
    line_size: usize,
) -> [Option<(DCacheOp, usize, usize)>; 3] {
    assert!(line_size.is_power_of_two());
    if size == 0 {
        return [None; 3];
    }
    let end = start.checked_add(size).expect("cache range is checked");
    let mask = line_size - 1;
    let first_line = start & !mask;
    let last_line = (end - 1) & !mask;
    let first_full = if start & mask == 0 {
        start
    } else {
        first_line + line_size
    };
    let last_full_end = end & !mask;
    let mut regions = [None; 3];
    if start & mask != 0 {
        regions[0] = Some((DCacheOp::CleanInvalidate, first_line, line_size));
    }
    if first_full < last_full_end {
        regions[1] = Some((DCacheOp::Invalidate, first_full, last_full_end - first_full));
    }
    if end & mask != 0 && (start & mask == 0 || first_line != last_line) {
        regions[2] = Some((DCacheOp::CleanInvalidate, last_line, line_size));
    }
    regions
}

fn to_somehal_dcache_op(op: DCacheOp) -> somehal::cache::DCacheOp {
    match op {
        DCacheOp::Clean => somehal::cache::DCacheOp::Clean,
        DCacheOp::Invalidate => somehal::cache::DCacheOp::Invalidate,
        DCacheOp::CleanInvalidate => somehal::cache::DCacheOp::CleanInvalidate,
    }
}

#[cfg(test)]
mod tests {
    use super::{DCacheOp, invalidate_regions};

    #[test]
    fn invalidation_preserves_partial_cache_line_edges() {
        assert_eq!(
            invalidate_regions(0x1003, 0xC5, 64),
            [
                Some((DCacheOp::CleanInvalidate, 0x1000, 64)),
                Some((DCacheOp::Invalidate, 0x1040, 0x80)),
                Some((DCacheOp::CleanInvalidate, 0x10C0, 64)),
            ]
        );
        assert_eq!(
            invalidate_regions(0x1003, 4, 64),
            [Some((DCacheOp::CleanInvalidate, 0x1000, 64)), None, None]
        );
    }
}
