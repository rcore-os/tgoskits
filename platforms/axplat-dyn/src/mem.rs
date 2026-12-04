use ax_lazyinit::OnceLock;
use ax_plat::mem::{
    CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, MemIf, PhysAddr,
    RawRange, StageOneTlbDomain, VirtAddr, VirtAddrRange, VirtualAddressSpaceError,
    VirtualAddressSpaceLayout,
};
use heapless::Vec;
use someboot::ArchTrait;
use somehal::mem::{MemoryType, NoMapRegions, reserved_ram_regions};

// Each fixed range can introduce two new boundaries in the normalized map.
#[cfg(target_arch = "x86_64")]
const FIXED_RANGES: usize = X86_RESERVED_RAM_RANGES.len() + X86_FIXED_MMIO_RANGES.len();
#[cfg(target_arch = "loongarch64")]
const FIXED_RANGES: usize = LOONGARCH_RESERVED_RAM_RANGES.len();
#[cfg(not(any(target_arch = "x86_64", target_arch = "loongarch64")))]
const FIXED_RANGES: usize = 0;

/// Capacity for the physical memory inventory consumed by ArceOS.
pub const MAX_PHYS_MEMORY_REGIONS: usize =
    someboot::mem::MAX_PHYS_MEMORY_REGIONS + 2 * FIXED_RANGES;
static RAM_LIST: OnceLock<Vec<RawRange, MAX_PHYS_MEMORY_REGIONS>> = OnceLock::new();
static RESERVED_LIST: OnceLock<Vec<RawRange, MAX_PHYS_MEMORY_REGIONS>> = OnceLock::new();
static MMIO_LIST: OnceLock<Vec<RawRange, MAX_PHYS_MEMORY_REGIONS>> = OnceLock::new();
static VIRTUAL_ADDRESS_SPACE: OnceLock<
    Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError>,
> = OnceLock::new();

#[cfg(target_arch = "x86_64")]
const X86_FIXED_MMIO_RANGES: &[RawRange] = &[
    (0xfec0_0000, 0x1000), // IOAPIC
    (0xfed0_0000, 0x1000), // HPET
    (0xfee0_0000, 0x1000), // LAPIC
];

#[cfg(target_arch = "x86_64")]
const X86_RESERVED_RAM_RANGES: &[RawRange] = &[
    // Match the static q35 platform: the low 2 MiB contains legacy holes and
    // boot-time data such as the AP trampoline, and must not enter the heap.
    (0, 0x20_0000),
];

#[cfg(target_arch = "loongarch64")]
const LOONGARCH_RESERVED_RAM_RANGES: &[RawRange] = &[
    // Keep the low RAM identity-mappable for passthrough DMA used by the
    // LoongArch QEMU virt machine.
    (0, 0x1000_0000),
];

struct MemIfImpl;

fn push_non_overlapping<const N: usize>(list: &mut Vec<RawRange, N>, range: RawRange) {
    let (mut start, size) = range;
    if size == 0 {
        return;
    }

    let mut end = start.saturating_add(size);
    // Replace overlapping entries with their union. Keeping interior boundaries
    // would make a single fixed reservation consume one slot per gap it spans.
    list.retain(|&(base, len)| {
        let limit = base.saturating_add(len);
        if limit <= start || end <= base {
            return true;
        }
        start = start.min(base);
        end = end.max(limit);
        false
    });
    list.push((start, end - start)).unwrap();
    list.sort_unstable_by_key(|&(base, _)| base);
}

#[impl_plat_interface]
impl MemIf for MemIfImpl {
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

    fn phys_ram_ranges() -> &'static [RawRange] {
        RAM_LIST.call_once(|| {
            let mut list = Vec::new();
            let excluded = NoMapRegions::current().expect("invalid FDT no-map exclusions");
            for r in somehal::mem::memory_map() {
                if matches!(r.memory_type, MemoryType::Free) {
                    let end = r
                        .physical_start
                        .checked_add(r.size_in_bytes)
                        .expect("RAM range overflows");
                    for fragment in excluded
                        .subtract(r.physical_start..end)
                        .expect("invalid RAM mapping")
                    {
                        list.push((fragment.start, fragment.len()))
                            .expect("RAM mapping capacity exceeded");
                    }
                }
            }
            if let Some(archive) = somehal::initramfs_range().filter(|range| range.reclaimable) {
                excluded
                    .ensure_mappable(archive.start..archive.end)
                    .expect("archive overlaps FDT no-map pages");
                // The archive is RAM, but the reserved list still excludes it
                // from the boot allocator until unpacking has finished.
                push_non_overlapping(&mut list, (archive.start, archive.end - archive.start));
            }
            list
        })
    }

    fn reserved_phys_ram_ranges() -> &'static [RawRange] {
        RESERVED_LIST.call_once(|| {
            let excluded = NoMapRegions::current().expect("invalid FDT no-map exclusions");
            let list = reserved_ram_regions(somehal::mem::memory_map(), &excluded)
                .expect("invalid required RAM mapping");
            #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
            let mut list = list;
            #[cfg(target_arch = "x86_64")]
            for &range in X86_RESERVED_RAM_RANGES {
                for fragment in excluded
                    .subtract(
                        range.0
                            ..range
                                .0
                                .checked_add(range.1)
                                .expect("fixed RAM range overflows"),
                    )
                    .expect("invalid fixed RAM mapping")
                {
                    push_non_overlapping(&mut list, (fragment.start, fragment.len()));
                }
            }
            #[cfg(target_arch = "loongarch64")]
            if !someboot::handoff::takeover_completed() {
                for &range in LOONGARCH_RESERVED_RAM_RANGES {
                    for fragment in excluded
                        .subtract(
                            range.0
                                ..range
                                    .0
                                    .checked_add(range.1)
                                    .expect("fixed RAM range overflows"),
                        )
                        .expect("invalid fixed RAM mapping")
                    {
                        push_non_overlapping(&mut list, (fragment.start, fragment.len()));
                    }
                }
            }
            list
        })
    }

    fn mmio_ranges() -> &'static [RawRange] {
        MMIO_LIST.call_once(|| {
            let mut list = Vec::new();
            for r in somehal::mem::memory_map() {
                if matches!(r.memory_type, MemoryType::Mmio) {
                    push_non_overlapping(&mut list, (r.physical_start, r.size_in_bytes));
                }
            }
            #[cfg(target_arch = "x86_64")]
            for &range in X86_FIXED_MMIO_RANGES {
                // QEMU/OVMF does not always report fixed PC chipset MMIO holes.
                push_non_overlapping(&mut list, range);
            }
            list
        })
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
        somehal::cache::dcache_range(to_somehal_dcache_op(op), addr.as_usize() as *const u8, size);
    }

    fn dma_coherent_before_map_uncached(addr: VirtAddr, size: usize) {
        somehal::cache::dma_coherent_before_map_uncached(addr.as_usize() as *const u8, size);
    }

    fn dma_coherent_before_unmap_uncached(addr: VirtAddr, size: usize) {
        somehal::cache::dma_coherent_before_unmap_uncached(addr.as_usize() as *const u8, size);
    }

    fn dma_coherent_after_mapping_update() {
        somehal::cache::dma_coherent_after_mapping_update();
    }
}

fn to_somehal_dcache_op(op: DCacheOp) -> somehal::cache::DCacheOp {
    match op {
        DCacheOp::Clean => somehal::cache::DCacheOp::Clean,
        DCacheOp::Invalidate => somehal::cache::DCacheOp::Invalidate,
        DCacheOp::CleanInvalidate => somehal::cache::DCacheOp::CleanInvalidate,
    }
}
