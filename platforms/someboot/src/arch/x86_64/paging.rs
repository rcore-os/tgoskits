use ax_cpu::paging::{DescriptorFlags, Pte};
use page_table_generic::{MapConfig, TableMeta, VirtAddr};
use ranges_ext::RangeOp;
use x86::msr::rdmsr;

use crate::{
    arch::addrspace::{KERNEL_BASE, PERCPU_BASE, PHYS_VIRT_OFFSET},
    mem::{
        __kimage_va, BootMapView, BootMappingMemory, MemAttributes, MemoryDescriptor, NoMapError,
        NoMapRegions, PageTableInfo, PteConfig, cpu_area_phys_to_virt, page_size,
    },
};

/// Boot mapping policy over the CPU-owned native descriptor.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Entry(Pte);

impl page_table_generic::PageTableEntry for Entry {
    type PteConfig = PteConfig;

    fn new_page(
        paddr: page_table_generic::PhysAddr,
        config: Self::PteConfig,
        is_huge: bool,
    ) -> Self {
        let mut flags = DescriptorFlags::PRESENT | DescriptorFlags::ACCESSED;
        flags.set(DescriptorFlags::WRITABLE, config.writable);
        flags.set(DescriptorFlags::USER, config.lower);
        flags.set(DescriptorFlags::DIRTY, config.dirty);
        flags.set(DescriptorFlags::GLOBAL, config.global);
        flags.set(DescriptorFlags::HUGE_PAGE, is_huge);
        if matches!(
            config.mem_attr,
            MemAttributes::Device | MemAttributes::Uncached
        ) {
            flags |= DescriptorFlags::NO_CACHE | DescriptorFlags::WRITE_THROUGH;
        }
        flags.set(DescriptorFlags::NO_EXECUTE, !config.executable);
        Self(Pte::from_parts(paddr, flags))
    }

    fn new_table(paddr: page_table_generic::PhysAddr) -> Self {
        Self(Pte::from_parts(
            paddr,
            DescriptorFlags::PRESENT | DescriptorFlags::WRITABLE | DescriptorFlags::ACCESSED,
        ))
    }

    fn paddr(&self, is_dir: bool) -> page_table_generic::PhysAddr {
        self.0.paddr(is_dir)
    }

    fn config(&self, _is_dir: bool) -> Self::PteConfig {
        let flags = self.0.flags();
        let mem_attr =
            if flags.intersects(DescriptorFlags::NO_CACHE | DescriptorFlags::WRITE_THROUGH) {
                MemAttributes::Device
            } else {
                MemAttributes::Normal
            };
        PteConfig {
            read: flags.contains(DescriptorFlags::PRESENT),
            writable: flags.contains(DescriptorFlags::WRITABLE),
            executable: !flags.contains(DescriptorFlags::NO_EXECUTE),
            lower: flags.contains(DescriptorFlags::USER),
            dirty: flags.contains(DescriptorFlags::DIRTY),
            global: flags.contains(DescriptorFlags::GLOBAL),
            mem_attr,
        }
    }

    fn present(&self) -> bool {
        self.0.present()
    }

    fn huge(&self, is_dir: bool) -> bool {
        self.0.huge(is_dir)
    }

    fn unused(&self) -> bool {
        self.0.unused()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

#[derive(Clone, Copy)]
pub struct Generic;

impl TableMeta for Generic {
    type P = Entry;

    const PAGE_SIZE: usize = 0x1000;
    const LEVEL_BITS: &'static [usize] = &[9, 9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 2;

    fn flush(vaddr: Option<VirtAddr>) {
        ax_cpu::mmu::flush_tlb(vaddr);
    }
}

pub fn enable_mmu(memory: BootMappingMemory) -> ! {
    if let Err(err) = setup_page_table(memory) {
        panic!("failed to setup x86_64 page table: {err:?}");
    }

    let v_sp = crate::smp::primary_stack_top_virtual()
        .expect("primary reserved stack must be addressable before final per-CPU initialization");
    let v_entry = __kimage_va(super::entry::mmu_entry as *const () as usize) as usize;

    super::relocate::reset();

    // SAFETY: the final high-half mapping and reserved primary stack are live.
    unsafe { ax_cpu::boot::jump_to(v_entry, v_sp) }
}

fn for_each_boot_alias<E: From<NoMapError>>(
    excluded: &crate::mem::NoMapRegions,
    range: core::ops::Range<usize>,
    mut visit: impl FnMut(usize, usize, usize) -> Result<(), E>,
) -> Result<(), E> {
    for fragment in excluded.subtract(range)? {
        let start = fragment.start;
        visit(start, start, fragment.len())?;
        let alias = start
            .checked_add(PHYS_VIRT_OFFSET)
            .ok_or(NoMapError::InvalidRange)?;
        visit(alias, start, fragment.len())?;
    }
    Ok(())
}

pub(crate) fn visit_boot_mappings<E: From<NoMapError>>(
    map: BootMapView<'_>,
    inputs: &crate::mem::mmu::MappingInputs<'_>,
    mut visit: impl FnMut(crate::mem::mmu::MappingPurpose, MapConfig<PteConfig>) -> Result<(), E>,
) -> Result<(), E> {
    use crate::mem::mmu::MappingPurpose;
    let excluded = inputs.excluded;
    let kernel = inputs.kernel.clone();
    let percpu = inputs.percpu.clone();
    let mut request = |name, vaddr, paddr, size, pte, allow_huge| {
        visit(
            MappingPurpose::Memory(name),
            MapConfig {
                vaddr: VirtAddr::from_usize(vaddr),
                paddr: page_table_generic::PhysAddr::from_usize(paddr),
                size,
                pte,
                allow_huge,
                flush: false,
            },
        )
    };
    for region in map.iter() {
        let size = region
            .size_in_bytes
            .checked_next_multiple_of(page_size())
            .ok_or(NoMapError::InvalidRange)?;
        if size == 0 {
            continue;
        }
        let name = region.memory_type;
        let crate::mem::MemoryMapping::Mapped {
            cache,
            writable,
            executable,
        } = region.mapping
        else {
            continue;
        };
        let pte = PteConfig {
            read: true,
            writable,
            executable,
            global: true,
            mem_attr: match cache {
                crate::mem::MemoryCache::Normal => MemAttributes::Normal,
                crate::mem::MemoryCache::Device => MemAttributes::Device,
                crate::mem::MemoryCache::Uncached => MemAttributes::Uncached,
            },
            ..Default::default()
        };

        let end = region
            .physical_start
            .checked_add(size)
            .ok_or(crate::mem::NoMapError::InvalidRange)?;
        for_each_boot_alias(
            excluded,
            region.physical_start..end,
            |vaddr, paddr, size| request(name, vaddr, paddr, size, pte, true),
        )?;
    }

    let pte = PteConfig {
        read: true,
        writable: true,
        executable: true,
        global: true,
        mem_attr: MemAttributes::Normal,
        ..Default::default()
    };
    request(
        crate::mem::MemoryType::KImage,
        inputs.kernel_va,
        kernel.start,
        kernel.len(),
        pte,
        true,
    )?;
    request(
        crate::mem::MemoryType::PerCpuData,
        cpu_area_phys_to_virt(percpu.start) as usize,
        percpu.start,
        percpu.len(),
        pte,
        true,
    )
}

pub(crate) fn lapic_address() -> usize {
    // SAFETY: the boot CPU is in CPL0 and owns the APIC configuration.
    (unsafe { rdmsr(x86::msr::IA32_APIC_BASE) } as usize) & !(page_size() - 1)
}

pub(crate) fn reserve_fixed_resources(
    map: &mut crate::mem::MemoryMap,
    excluded: &NoMapRegions,
    lapic: usize,
    cpu_count: usize,
) -> Result<(), NoMapError> {
    use crate::mem::{MemoryCache, MemoryMapping, MemoryType, reserve_platform_region};

    let page = crate::consts::PAGE_SIZE;
    if cpu_count > 1 {
        // Claim the SIPI page before the low-memory policy hides which RAM
        // was free. A pre-existing reservation belongs to another owner.
        let start = super::power::AP_TRAMPOLINE_PADDR;
        let range = start..start + page;
        excluded.ensure_mappable(range.clone())?;
        if !map.iter().any(|entry| {
            entry.memory_type == MemoryType::Free
                && entry.physical_start <= start
                && range.end <= entry.range().end
                && matches!(
                    entry.mapping,
                    MemoryMapping::Mapped {
                        cache: MemoryCache::Normal,
                        writable: true,
                        ..
                    }
                )
        }) {
            return Err(NoMapError::ReservationConflict);
        }
        // The BSP writes through the direct map and the AP executes the
        // identity alias after enabling paging. Free RAM starts out NX.
        reserve_platform_region(
            map,
            MemoryDescriptor {
                mapping: super::power::AP_TRAMPOLINE_MAPPING,
                ..MemoryDescriptor::new_with_range(range, MemoryType::BootData)
            },
        )?;
    }
    reserve_platform_region(
        map,
        MemoryDescriptor::new_with_range(0..0x20_0000, MemoryType::Reserved),
    )?;
    // IOAPIC and HPET use their PC windows. The local APIC comes from
    // IA32_APIC_BASE and can be relocated by firmware.
    for start in [0xfec0_0000, 0xfed0_0000, lapic] {
        let end = start.checked_add(page).ok_or(NoMapError::InvalidRange)?;
        excluded.ensure_mappable(start..end)?;
        reserve_platform_region(
            map,
            MemoryDescriptor::new_with_range(start..end, MemoryType::Mmio),
        )?;
    }
    Ok(())
}

fn setup_page_table(memory: BootMappingMemory) -> anyhow::Result<()> {
    let table = memory.mappings.build()?;
    let root = table.root_paddr();
    crate::mem::mmu::set_boot_table(table);
    // The boot page tables contain NX leaf mappings. Enable NXE before
    // loading them, otherwise x86_64 treats the NX bit as reserved.
    // SAFETY: early CPL0 boot owns NX-capable page tables.
    unsafe { ax_cpu::boot::enable_execute_disable() };
    println!("x86_64 switching CR3 and resetting relocations before high-half jump");
    // SAFETY: the boot CPU owns the console and local IRQs are masked.
    unsafe { crate::entry::begin_mmu_switch(Ok(())) };
    super::trap::set_cr3(root);
    // SAFETY: the new boot tables are installed before tasks or IRQs exist.
    unsafe { ax_cpu::boot::configure_paging() };
    Ok(())
}

pub fn current_table() -> PageTableInfo {
    PageTableInfo {
        asid: 0,
        addr: super::trap::current_cr3().as_usize(),
    }
}

pub fn set_table(info: PageTableInfo) {
    super::trap::set_cr3(info.addr.into());
}

pub fn virt_to_phys(vaddr: *const u8) -> usize {
    let vaddr = vaddr as usize;
    if crate::smp::cpu_area_virtual_region().contains(&vaddr) {
        vaddr - PERCPU_BASE
    } else if vaddr >= KERNEL_BASE {
        crate::mem::__kimage_va_to_pa(vaddr as *const u8)
    } else if vaddr >= PHYS_VIRT_OFFSET {
        vaddr - PHYS_VIRT_OFFSET
    } else {
        vaddr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_resources_precede_arena_selection_and_preserve_exclusions() {
        use crate::mem::{MemoryMap, MemoryMapping, MemoryType, ram};
        let mut map = MemoryMap::new();
        let mut excluded = NoMapRegions::default();
        excluded.insert(0x10_0000..0x11_0000).unwrap();
        for (range, kind) in [
            (0x1000..0x10_0000, MemoryType::Free),
            (0x11_0000..0x12_0000, MemoryType::BootReclaimable),
            (0x12_0000..0x40_0000, MemoryType::Free),
        ] {
            map.push(MemoryDescriptor::new_with_range(range, kind))
                .unwrap();
        }
        excluded.apply(&mut map).unwrap();
        let lapic = 0xfee1_0000;
        let original = map.clone();
        let ap = super::super::power::AP_TRAMPOLINE_PADDR;
        let mut owned = original.clone();
        crate::mem::insert_memory_descriptor(
            &mut owned,
            MemoryDescriptor::new_with_range(ap..ap + 4096, MemoryType::Reserved),
        )
        .unwrap();
        assert_eq!(
            reserve_fixed_resources(&mut owned, &excluded, lapic, 2),
            Err(NoMapError::ReservationConflict)
        );
        reserve_fixed_resources(&mut owned, &excluded, lapic, 1).unwrap();
        let mut readonly = original.clone();
        readonly[0].mapping = MemoryMapping::Mapped {
            cache: crate::mem::MemoryCache::Normal,
            writable: false,
            executable: true,
        };
        assert_eq!(
            reserve_fixed_resources(&mut readonly, &excluded, lapic, 2),
            Err(NoMapError::ReservationConflict)
        );
        reserve_fixed_resources(&mut map, &excluded, lapic, 2).unwrap();
        map.sort_unstable_by_key(|region| region.physical_start);
        let arena = ram::select_boot_allocations(
            &map,
            &excluded,
            None,
            crate::smp::BootCpuLayout::test_layout(4096),
            Ok,
        )
        .unwrap();
        assert_eq!(arena.percpu.start, 0x20_0000);
        let at = |addr| {
            map.iter()
                .find(|region| region.range().contains(&addr))
                .unwrap()
        };
        assert_eq!(at(ap).memory_type, MemoryType::BootData);
        assert_eq!(
            at(ap).mapping,
            MemoryMapping::Mapped {
                cache: crate::mem::MemoryCache::Normal,
                writable: true,
                executable: true,
            }
        );
        assert_eq!(at(0x10_0000).mapping, MemoryMapping::NoMap);
        assert_eq!(at(0x11_0000).memory_type, MemoryType::BootReclaimable);
        assert_eq!(at(lapic).memory_type, MemoryType::Mmio);
        assert!(map.iter().all(|region| region.physical_start != 0));
        let mut map = original;
        excluded.insert(lapic..lapic + 4096).unwrap();
        assert!(matches!(
            reserve_fixed_resources(&mut map, &excluded, lapic, 2),
            Err(NoMapError::MappingConflict { .. })
        ));
    }

    #[test]
    fn ap_trampoline_requires_only_the_root_below_4g() {
        use crate::{mem::ram, smp::BootCpuLayout};

        const PAGE: usize = crate::consts::PAGE_SIZE;
        const LIMIT: usize = 1 << 32;
        let select = |start, count| {
            let bank = MemoryDescriptor::new_with_range(
                start..LIMIT + 8 * PAGE,
                crate::mem::MemoryType::Free,
            );
            let mut cpus = BootCpuLayout::test_layout(count * PAGE);
            cpus.count = count;
            ram::select_boot_allocations([&bank], &NoMapRegions::default(), None, cpus, Ok)
                .map(|plan| plan.tables)
        };
        // The CPU areas fit below 4 GiB, but the first table frame does not.
        assert_eq!(select(LIMIT - 2 * PAGE, 2), Err(NoMapError::Capacity));
        let tables = select(LIMIT - 3 * PAGE, 2).unwrap();
        assert_eq!(tables.start, LIMIT - PAGE);
        assert!(tables.end > LIMIT);
        assert_eq!(select(LIMIT - PAGE, 1).unwrap().start, LIMIT);
    }

    #[test]
    fn reserved_hole_is_absent_from_both_boot_aliases() {
        let mut excluded = crate::mem::NoMapRegions::default();
        excluded.insert(0x2000..0x3000).unwrap();
        let mut mappings = alloc::vec::Vec::new();
        for_each_boot_alias(
            &excluded,
            0x1000..0x5000,
            |vaddr, paddr, size| -> Result<(), NoMapError> {
                mappings.push((vaddr, paddr, size));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            mappings.as_slice(),
            &[
                (0x1000, 0x1000, 0x1000),
                (PHYS_VIRT_OFFSET + 0x1000, 0x1000, 0x1000),
                (0x3000, 0x3000, 0x2000),
                (PHYS_VIRT_OFFSET + 0x3000, 0x3000, 0x2000),
            ]
        );
    }
}
