use core::{arch::asm, ops::Range};

use page_table_generic::{MapConfig, PagingResult};
use ranges_ext::RangeOp;

#[cfg(target_arch = "riscv32")]
use crate::mem::mmu::sv32_boot_mapping as boot_mapping;
#[cfg(target_arch = "riscv64")]
use crate::mem::mmu::sv39_boot_mapping as boot_mapping;
use crate::{
    mem::{
        __kimage_va, BootMapView, MemoryCache, MemoryMapping, MemoryType, NoMapError, PteConfig,
        mmu::{apply_mapping_policy, verify_uart_mapping},
    },
    smp::PerCpuMeta,
};

pub fn enable_mmu(memory: crate::mem::BootMappingMemory) -> ! {
    let uart_mapping = setup_page_table(memory).unwrap_or_else(|error| {
        crate::entry::abort_boot(format_args!(
            "failed to set up the RISC-V boot page table: {error}"
        ))
    });

    let mmu_entry_phys = super::entry::mmu_entry as *const () as usize;
    // The primary record remains on the dedicated linker boot stack. The
    // runtime stack is a distinct allocation, so its existing top-of-stack ABI
    // does not need a boot-record reservation.
    let v_sp = crate::smp::primary_stack_top_virtual()
        .expect("primary reserved stack must be addressable before final per-CPU initialization");
    let v_entry = __kimage_va(mmu_entry_phys) as usize;

    println!("MMU Entry point at physical address: {:#x}", mmu_entry_phys);
    println!("Enabling MMU and jumping to {v_entry:#x}, sp={v_sp:#x}");

    // SAFETY: the boot CPU owns the console and local interrupts are masked.
    unsafe { crate::entry::begin_mmu_switch(uart_mapping) };
    super::write_satp(crate::mem::mmu::boot_table_addr());

    unsafe {
        asm!(
            "mv sp, {sp}",
            "jr {entry}",
            sp = in(reg) v_sp,
            entry = in(reg) v_entry,
            options(noreturn)
        );
    }
}

pub fn enable_mmu_secondary(cpu_boot_info_paddr: usize) -> ! {
    // SAFETY: `_secondary_entry` constructs this record in its reserved stack
    // slot before entering Rust, and the early identity mapping keeps the
    // physical address readable across the SATP transition. Read the scalar
    // field directly because this function still runs with MMU disabled;
    // calling the validated Rust record parser would access the virtual stack
    // protector guard before the identity page table is installed.
    let cpu_meta_paddr = unsafe {
        core::ptr::read((cpu_boot_info_paddr + super::boot::CPU_META_PADDR_OFFSET) as *const usize)
    };
    let meta = unsafe { &*(cpu_meta_paddr as *const PerCpuMeta) };
    let v_sp = meta.stack_top_virt - super::boot::STACK_SIZE;
    let v_entry = meta.entry_virt;
    let trampoline_phys = super::entry::secondary_mmu_entry as *const () as usize;
    let secondary_entry_phys = crate::entry::secondary_entry as *const () as usize;
    let v_trampoline = v_entry.wrapping_add(trampoline_phys.wrapping_sub(secondary_entry_phys));

    super::write_satp(meta.boot_table_paddr);

    // SAFETY: the boot page table maps both the virtual stack and trampoline;
    // the explicit a0/a1 operands establish the trampoline's register ABI.
    unsafe {
        asm!(
            "mv sp, {sp}",
            "jr {trampoline}",
            in("a0") cpu_boot_info_paddr,
            in("a1") v_entry,
            sp = in(reg) v_sp,
            trampoline = in(reg) v_trampoline,
            options(noreturn)
        );
    }
}

fn setup_page_table(memory: crate::mem::BootMappingMemory) -> PagingResult<PagingResult> {
    println!("Mapping early memory regions...");
    let table = memory.mappings.build()?;
    let uart_mapping = memory.uart.as_ref().map_or(Ok(()), |uart| {
        let physical = uart.physical_start;
        verify_uart_mapping(&table, uart, physical)?;
        let direct = physical
            .checked_add(super::addrspace::PAGE_OFFSET)
            .ok_or_else(|| {
                crate::mem::PagingError::address_overflow("early UART direct-map window")
            })?;
        if physical != direct {
            verify_uart_mapping(&table, uart, direct)?;
        }
        Ok(())
    });

    let tb_addr = table.root_paddr();
    println!(
        "Boot page table at physical address: {:#x}",
        tb_addr.as_usize()
    );

    crate::mem::mmu::set_boot_table(table);

    Ok(uart_mapping)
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
    let uart = inputs.uart;
    crate::mem::visit_boot_ram::<E>(map.iter(), |range, policy| {
        for mapping in ram_mappings(range, policy)? {
            visit(MappingPurpose::Memory(crate::mem::MemoryType::Ram), mapping)?;
        }
        Ok(())
    })?;
    for device in map.iter().filter(|region| {
        region.memory_type == MemoryType::FirmwareRuntime
            && region.mapping.cache() == Some(MemoryCache::Device)
    }) {
        let mut mapping = device_mapping(device.range(), excluded)?;
        apply_mapping_policy(&mut mapping.pte, device.mapping)?;
        visit(MappingPurpose::RuntimeDevice, mapping)?;
    }
    if let Some(mapping) = kernel_mapping(inputs.kernel_va, kernel)? {
        visit(
            MappingPurpose::Memory(crate::mem::MemoryType::KImage),
            mapping,
        )?;
    }
    if let Some(mapping) = cpu_area_mapping(percpu)? {
        visit(
            MappingPurpose::Memory(crate::mem::MemoryType::PerCpuData),
            mapping,
        )?;
    }
    if let Some(uart) = uart {
        for mapping in uart_mappings(uart.range(), excluded)?.into_iter().flatten() {
            visit(MappingPurpose::Console, mapping)?;
        }
    }
    Ok(())
}

fn ram_mappings(
    range: Range<usize>,
    policy: MemoryMapping,
) -> Result<impl Iterator<Item = MapConfig<PteConfig>>, NoMapError> {
    let start = range.start;
    let high = start
        .checked_add(super::addrspace::PAGE_OFFSET)
        .ok_or(NoMapError::InvalidRange)?;
    let request = |address, range| {
        let mut mapping = boot_mapping(address, range, MemoryCache::Normal)?;
        apply_mapping_policy(&mut mapping.pte, policy)?;
        Ok::<_, NoMapError>(mapping)
    };
    let identity = request(start, range.clone())?;
    let direct = (high != start).then(|| request(high, range)).transpose()?;
    Ok(core::iter::once(identity).chain(direct))
}

fn device_mapping(
    range: Range<usize>,
    excluded: &crate::mem::NoMapRegions,
) -> Result<MapConfig<PteConfig>, NoMapError> {
    excluded.ensure_mappable(range.clone())?;
    // RISC-V __io uses the direct-map offset, including zero for flat kernels.
    let vaddr = range
        .start
        .checked_add(super::addrspace::PAGE_OFFSET)
        .ok_or(NoMapError::InvalidRange)?;
    boot_mapping(vaddr, range, MemoryCache::Device)
}

fn uart_mappings(
    range: Range<usize>,
    excluded: &crate::mem::NoMapRegions,
) -> Result<[Option<MapConfig<PteConfig>>; 2], NoMapError> {
    let mut direct = device_mapping(range.clone(), excluded)?;
    direct.allow_huge = false;
    let identity = if direct.vaddr.as_usize() == range.start {
        None
    } else {
        let mut mapping = boot_mapping(range.start, range, MemoryCache::Device)?;
        mapping.allow_huge = false;
        Some(mapping)
    };
    Ok([identity, Some(direct)])
}

fn kernel_mapping(
    start: usize,
    range: Range<usize>,
) -> Result<Option<MapConfig<PteConfig>>, NoMapError> {
    (!is_ram_alias(start, range.start))
        .then(|| boot_mapping(start, range, MemoryCache::Normal))
        .transpose()
}

fn cpu_area_mapping(range: Range<usize>) -> Result<Option<MapConfig<PteConfig>>, NoMapError> {
    let vaddr = range
        .start
        .checked_add(super::addrspace::PERCPU_BASE)
        .ok_or(NoMapError::InvalidRange)?;
    (!is_ram_alias(vaddr, range.start))
        .then(|| boot_mapping(vaddr, range, MemoryCache::Normal))
        .transpose()
}

fn is_ram_alias(vaddr: usize, paddr: usize) -> bool {
    vaddr == paddr || paddr.checked_add(super::addrspace::PAGE_OFFSET) == Some(vaddr)
}
