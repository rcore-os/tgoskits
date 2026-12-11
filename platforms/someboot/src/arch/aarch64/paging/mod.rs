use page_table_generic::{MapConfig, PagingResult, VirtAddr};
use ranges_ext::RangeOp;

#[cfg(not(feature = "hv"))]
use crate::arch::elx::set_user_table;
use crate::{
    arch::elx::{flush_tlb, set_kernal_table, setup_sctlr, setup_table_regs},
    console::print_mapping,
    entry::abort_boot,
    mem::{
        __io, __kimage_va, __va, MemAttributes, MemoryDescriptor, MemoryType, PageTableInfo,
        PteConfig, cpu_area_phys_to_virt, mmu::verify_uart_mapping,
    },
    smp::PerCpuMeta,
};

mod pte;

pub use pte::{Entry, Generic};

pub fn enable_mmu(early_mmio: Option<MemoryDescriptor>) -> ! {
    let uart_mapping = setup_page_table(early_mmio).unwrap_or_else(|error| {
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

fn setup_page_table(early_mmio: Option<MemoryDescriptor>) -> PagingResult<PagingResult> {
    println!("Mapping early memory regions...");

    let kimage = crate::mem::kimage_mapping_range();
    let k_start = kimage.start;

    let mut table = crate::mem::mmu::new_boot_table();

    let pte = PteConfig {
        read: true,
        writable: true,
        executable: true,
        mem_attr: MemAttributes::Normal,
        ..Default::default()
    };

    let mut fdt_ram = crate::fdt::memories().peekable();
    let use_boot_map = fdt_ram.peek().is_none();
    // ACPI-only EFI boot still needs the running image, stack and retained
    // firmware tables mapped while TTBR0 and TTBR1 change. The normalized
    // boot map already separates known device pages from these regions.
    let boot_ram = crate::mem::memory_map()
        .iter()
        .filter(|region| use_boot_map && region.memory_type != MemoryType::Mmio)
        .map(RangeOp::range);
    for memory in crate::mem::ram_without_mmio(fdt_ram.chain(boot_ram), early_mmio.as_ref()) {
        let start = memory.start;
        let size = memory.len();
        if size == 0 {
            continue;
        }

        print_mapping("Ram", __va(start) as _, start, size);

        table.map(&MapConfig {
            vaddr: start.into(),
            paddr: start.into(),
            size,
            pte,
            allow_huge: true,
            flush: false,
        })?;
    }
    let v_start = __kimage_va(k_start);
    let size = kimage.len();

    print_mapping("KImage", v_start as _, k_start, size);

    table.map(&MapConfig {
        vaddr: VirtAddr::from_usize(v_start as usize),
        paddr: k_start.into(),
        size,
        pte,
        allow_huge: true,
        flush: false,
    })?;

    let cpu_area_region = crate::smp::cpu_area_region();
    print_mapping(
        "PerCpu",
        cpu_area_phys_to_virt(cpu_area_region.start) as _,
        cpu_area_region.start,
        cpu_area_region.len(),
    );

    table.map(&MapConfig {
        vaddr: VirtAddr::from_usize(cpu_area_phys_to_virt(cpu_area_region.start) as usize),
        paddr: cpu_area_region.start.into(),
        size: cpu_area_region.len(),
        pte: PteConfig {
            read: true,
            writable: true,
            executable: true,
            mem_attr: MemAttributes::PerCpu,
            ..Default::default()
        },
        allow_huge: true,
        flush: false,
    })?;

    let uart_mapping = early_mmio.map_or(Ok(()), |region| {
        let start = region.physical_start;
        let size = region.size_in_bytes;
        let pte = PteConfig {
            read: true,
            writable: true,
            executable: false,
            mem_attr: MemAttributes::Device,
            ..Default::default()
        };

        // EL1 uses the same root for TTBR0 and TTBR1 during boot. The identity
        // window and the kernel I/O alias therefore share these table entries.
        table.map(&MapConfig {
            vaddr: start.into(),
            paddr: start.into(),
            size,
            pte,
            allow_huge: false,
            flush: false,
        })?;
        let virt = __io(start) as usize;
        verify_uart_mapping(&table, &region, virt)?;
        print_mapping("Debug serial", virt, start, size);
        Ok(())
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
