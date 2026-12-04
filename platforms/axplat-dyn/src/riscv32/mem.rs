use ax_memory_addr::{PhysAddr, VirtAddr, VirtAddrRange};
use ax_plat::mem::{
    CpuSharedMemoryModel, DCacheOp, IomapAttrs, IomapDecision, IomapError, RawRange,
    StageOneTlbDomain, VirtualAddressSpaceError, VirtualAddressSpaceLayout,
};

use super::Machine;
#[ax_plat::impl_plat_interface]
impl ax_plat::mem::MemIf for Machine {
    fn cpu_shared_memory_model() -> CpuSharedMemoryModel {
        CpuSharedMemoryModel::Coherent
    }
    fn stage_one_tlb_domain() -> StageOneTlbDomain {
        StageOneTlbDomain::Unavailable
    }
    fn phys_ram_ranges() -> &'static [RawRange] {
        somehal::arch::ram()
    }
    fn reserved_phys_ram_ranges() -> &'static [RawRange] {
        somehal::arch::reserved_ram()
    }
    fn mmio_ranges() -> &'static [RawRange] {
        somehal::arch::MMIO_RANGES
    }
    fn prepare_iomap(
        addr: PhysAddr,
        size: usize,
        attrs: IomapAttrs,
    ) -> Result<IomapDecision, IomapError> {
        let start = addr.as_usize();
        if attrs == IomapAttrs::DEVICE
            && size != 0
            && Self::mmio_ranges().iter().any(|&(base, len)| {
                start >= base && start.checked_add(size).is_some_and(|end| end <= base + len)
            })
        {
            Ok(IomapDecision::Mapped(VirtAddr::from_usize(start)))
        } else {
            Err(IomapError::Unsupported)
        }
    }
    fn phys_to_virt(addr: PhysAddr) -> VirtAddr {
        VirtAddr::from_usize(addr.as_usize())
    }
    fn virt_to_phys(addr: VirtAddr) -> PhysAddr {
        PhysAddr::from_usize(addr.as_usize())
    }
    fn virtual_address_space() -> Result<VirtualAddressSpaceLayout, VirtualAddressSpaceError> {
        let (start, size) = Self::phys_ram_ranges()[0];
        VirtualAddressSpaceLayout::try_new(
            VirtAddrRange::from_start_size(0.into(), 0),
            VirtAddrRange::from_start_size(start.into(), size),
        )
    }
    fn user_aspace_needs_kernel_mappings() -> bool {
        false
    }
    // Internal HP SRAM is uncached in this machine-mode image.
    fn dcache_range(_op: DCacheOp, _addr: VirtAddr, _size: usize) {
        ax_cpu::barrier::data_fence();
    }
    fn dma_coherent_before_map_uncached(_addr: VirtAddr, _size: usize) {
        ax_cpu::barrier::data_fence();
    }
    fn dma_coherent_before_unmap_uncached(_addr: VirtAddr, _size: usize) {
        ax_cpu::barrier::data_fence();
    }
    fn dma_coherent_after_mapping_update() {
        ax_cpu::barrier::data_fence();
    }
}
