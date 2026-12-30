use core::{arch::asm, ops::Range};

use page_table_generic::{MapConfig, PagingError, PagingResult};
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
    // The record parser and panic path can access the virtual stack guard
    // before paging is enabled. Read only the scalar field and halt on error.
    let Some(meta_field) = cpu_boot_info_paddr.checked_add(super::boot::CPU_META_PADDR_OFFSET)
    else {
        crate::entry::halt_boot_cpu();
    };
    // SAFETY: `_secondary_entry` initialized this aligned field in its reserved
    // stack slot, which remains identity-mapped across the SATP transition.
    let cpu_meta_paddr = unsafe { core::ptr::read(meta_field as *const usize) };
    // SAFETY: the primary published this hart's aligned, immutable metadata
    // before starting it. The record holds its physical address for early use.
    let meta = unsafe { &*(cpu_meta_paddr as *const PerCpuMeta) };
    let Some(v_sp) = meta.stack_top_virt.checked_sub(super::boot::STACK_SIZE) else {
        crate::entry::halt_boot_cpu();
    };
    let v_entry = meta.entry_virt;
    // Use PC-relative addresses for both symbols. The primary may already
    // have restored virtual addresses in the GOT while this hart runs physically.
    let trampoline_phys = sym_addr!(super::entry::secondary_mmu_entry);
    let secondary_entry_phys = sym_addr!(crate::entry::secondary_entry);
    let Some(offset) = trampoline_phys.checked_signed_diff(secondary_entry_phys) else {
        crate::entry::halt_boot_cpu();
    };
    let Some(v_trampoline) = v_entry.checked_add_signed(offset) else {
        crate::entry::halt_boot_cpu();
    };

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
    let (table, layout) = memory.mappings.build()?;
    let uart_mapping = memory.uart.as_ref().map_or(Ok(()), |uart| {
        let physical = uart.physical_start;
        verify_uart_mapping(&table, uart, physical)?;
        let direct = physical
            .checked_add(layout.direct_map.offset)
            .ok_or_else(|| PagingError::address_overflow("early UART direct-map address"))?;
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

    crate::mem::mmu::set_boot_table(table, layout);

    Ok(uart_mapping)
}

pub(crate) fn visit_boot_mappings<E: From<NoMapError>>(
    map: BootMapView<'_>,
    inputs: &crate::mem::mmu::MappingInputs<'_>,
    mut visit: impl FnMut(crate::mem::mmu::MappingPurpose, MapConfig<PteConfig>) -> Result<(), E>,
) -> Result<(), E> {
    use crate::mem::mmu::MappingPurpose;
    let direct_map = &inputs.layout.direct_map;
    let image = &inputs.layout.image;
    crate::mem::visit_boot_ram::<E>(map.iter(), |range, policy| {
        for mapping in ram_mappings(range, policy, direct_map.offset)? {
            visit(MappingPurpose::Memory(MemoryType::Ram), mapping)?;
        }
        Ok(())
    })?;
    for device in map.iter().filter(|region| {
        region.memory_type == MemoryType::FirmwareRuntime
            && region.mapping.cache() == Some(MemoryCache::Device)
    }) {
        let mut mapping = device_mapping(device.range(), inputs.excluded, direct_map.offset)?;
        apply_mapping_policy(&mut mapping.pte, device.mapping)?;
        visit(MappingPurpose::RuntimeDevice, mapping)?;
    }
    if image.virt != image.phys && !direct_map.is_direct(image) {
        visit(
            MappingPurpose::Memory(MemoryType::KImage),
            boot_mapping(image.virt.start, image.phys.clone(), MemoryCache::Normal)?,
        )?;
    }
    if let Some(uart) = inputs.uart {
        let mappings = uart_mappings(uart.range(), inputs.excluded, direct_map.offset)?;
        for mapping in mappings.into_iter().flatten() {
            visit(MappingPurpose::Console, mapping)?;
        }
    }
    Ok(())
}

fn ram_mappings(
    range: Range<usize>,
    policy: MemoryMapping,
    offset: usize,
) -> Result<impl Iterator<Item = MapConfig<PteConfig>>, NoMapError> {
    let start = range.start;
    let high = start.checked_add(offset).ok_or(NoMapError::InvalidRange)?;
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
    offset: usize,
) -> Result<MapConfig<PteConfig>, NoMapError> {
    excluded.ensure_mappable(range.clone())?;
    // RISC-V __io uses the direct-map offset, including zero for flat kernels.
    let vaddr = range
        .start
        .checked_add(offset)
        .ok_or(NoMapError::InvalidRange)?;
    boot_mapping(vaddr, range, MemoryCache::Device)
}

fn uart_mappings(
    range: Range<usize>,
    excluded: &crate::mem::NoMapRegions,
    offset: usize,
) -> Result<[Option<MapConfig<PteConfig>>; 2], NoMapError> {
    let mut direct = device_mapping(range.clone(), excluded, offset)?;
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
