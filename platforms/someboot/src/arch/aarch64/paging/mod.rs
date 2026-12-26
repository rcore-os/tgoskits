use page_table_generic::{MapConfig, PagingResult, VirtAddr};
use ranges_ext::RangeOp;

#[cfg(not(feature = "hv"))]
use crate::arch::elx::set_user_table;
use crate::{
    arch::elx::{flush_tlb, set_kernal_table, setup_sctlr, setup_table_regs},
    entry::abort_boot,
    mem::{
        __io, __kimage_va, BootMapView, BootMappingMemory, MemoryCache, MemoryType, NoMapError,
        PageTableInfo, PteConfig, cpu_area_phys_to_virt, mmu::verify_uart_mapping,
    },
    smp::PerCpuMeta,
};

mod pte;
pub(crate) mod secondary;

pub use pte::{Entry, Generic};

pub(crate) fn enable_mmu(memory: BootMappingMemory) -> ! {
    let uart_mapping = setup_page_table(memory).unwrap_or_else(|error| {
        abort_boot(format_args!(
            "failed to set up the AArch64 boot page table: {error}"
        ))
    });
    // Use physical address to avoid virtual address mapping issues
    let mmu_entry_phys = super::entry::mmu_entry as *const () as usize;
    println!("MMU Entry point at physical address: {:#x}", mmu_entry_phys);

    let v_sp = crate::smp::primary_stack_top_virtual()
        .expect("primary reserved stack must be addressable before final per-CPU initialization");
    let v_entry = __kimage_va(mmu_entry_phys) as usize;

    // Do not touch the debug UART in this final pre-relocation window. Some
    // boards can leave the early UART TX FIFO full here, and any console access
    // after SCTLR.M is set can observe hardware MMU state before the kernel has
    // actually jumped to the relocated virtual entry.
    // SAFETY: the boot CPU has masked interrupts and finished logging.
    unsafe { crate::entry::begin_mmu_switch(uart_mapping) };
    setup_sctlr();

    // One virtual-stage relocation pass from the hot record (falling back to
    // the linker table on cold boot) before the jump; `mmu_entry` must not
    // run a second reset from a second source.
    super::relocate::reset_hot();
    ax_cpu::barrier::data_sync_system();
    ax_cpu::barrier::instruction_sync();

    // SAFETY: setup_page_table retains the relocated entry and reserved stack;
    // no Rust instruction may run on the old stack after this final handoff.
    unsafe { ax_cpu::boot::jump_to(v_entry.into(), v_sp.into()) }
}

pub fn init_mmu_secondary(cpu_meta_paddr: usize) -> usize {
    let meta = unsafe { &*(cpu_meta_paddr as *const PerCpuMeta) };

    setup_table_regs();
    let tb = PageTableInfo {
        asid: 0,
        addr: meta.boot_table_paddr,
    };
    set_kernal_table(tb);
    #[cfg(not(feature = "hv"))]
    set_user_table(tb);
    setup_sctlr();
    flush_tlb(None);
    ax_cpu::barrier::data_sync_system();
    ax_cpu::barrier::instruction_sync();
    cpu_meta_paddr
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
    let pte = PteConfig {
        read: true,
        writable: true,
        executable: true,
        cache: MemoryCache::Normal,
        ..Default::default()
    };
    let request = |vaddr, range: core::ops::Range<usize>, pte, allow_huge| MapConfig {
        vaddr: VirtAddr::from_usize(vaddr),
        paddr: range.start.into(),
        size: range.len(),
        pte,
        allow_huge,
        flush: false,
    };
    crate::mem::visit_boot_ram::<E>(map.iter(), |range, policy| {
        let mut pte = pte;
        crate::mem::mmu::apply_mapping_policy(&mut pte, policy)?;
        visit(
            MappingPurpose::Memory(crate::mem::MemoryType::Ram),
            request(range.start, range, pte, true),
        )
    })?;
    for device in map.iter().filter(|region| {
        region.memory_type == MemoryType::FirmwareRuntime
            && region.mapping.cache() == Some(MemoryCache::Device)
    }) {
        let range = device.range();
        excluded.ensure_mappable(range.clone())?;
        let mut pte = pte;
        crate::mem::mmu::apply_mapping_policy(&mut pte, device.mapping)?;
        visit(
            MappingPurpose::RuntimeDevice,
            request(range.start, range, pte, false),
        )?;
    }
    visit(
        MappingPurpose::Memory(crate::mem::MemoryType::KImage),
        request(inputs.kernel_va, kernel, pte, true),
    )?;
    visit(
        MappingPurpose::Memory(crate::mem::MemoryType::PerCpuData),
        request(
            cpu_area_phys_to_virt(percpu.start) as usize,
            percpu,
            pte,
            true,
        ),
    )?;

    if let Some(uart) = uart {
        // EL1 shares the root between TTBR0 and TTBR1 during boot. The UART's
        // identity and I/O aliases use the same entries.
        visit(
            MappingPurpose::Console,
            request(
                uart.physical_start,
                uart.range(),
                PteConfig {
                    executable: false,
                    cache: MemoryCache::Device,
                    ..pte
                },
                false,
            ),
        )?;
    }
    Ok(())
}

fn setup_page_table(memory: BootMappingMemory) -> PagingResult<PagingResult> {
    println!("Mapping early memory regions...");
    let table = memory.mappings.build()?;
    let uart_mapping = memory.uart.as_ref().map_or(Ok(()), |uart| {
        verify_uart_mapping(&table, uart, __io(uart.physical_start) as usize)
    });
    let tb_addr = table.root_paddr();

    println!("Boot page table at physical address: {:#x}", tb_addr);
    crate::mem::mmu::set_boot_table(table);
    println!("Setting up table registers...");

    setup_table_regs();
    let tb = PageTableInfo {
        asid: 0,
        addr: tb_addr.into(),
    };
    set_kernal_table(tb);
    #[cfg(not(feature = "hv"))]
    set_user_table(tb);
    flush_tlb(None);

    Ok(uart_mapping)
}
