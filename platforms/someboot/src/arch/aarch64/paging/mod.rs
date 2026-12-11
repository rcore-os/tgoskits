use core::ops::Range;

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

/// Largest leaf installed for allocatable boot RAM.
///
/// The runtime replaces and removes single direct-map translations of
/// allocatable RAM. On a 4 KiB granule that needs a leaf no larger than the
/// 2 MiB block level; an architected 1 GiB block cannot be split from this
/// path. Ranges the firmware, the loader or this boot stage already own are
/// mapped as before, because nothing rewrites them after the handoff.
const BOOT_RAM_MAX_LEAF: usize = 2 * crate::mem::MB;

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

    super::relocate::reset();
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
        for_each_boot_ram_segment(memory, |segment, owner| {
            let start = segment.start;
            print_mapping("Ram", __va(start) as _, start, segment.len());
            let config = MapConfig {
                vaddr: start.into(),
                paddr: start.into(),
                size: segment.len(),
                pte,
                allow_huge: true,
                flush: false,
            };
            match owner {
                BootRamOwner::Allocatable => table.map_with_leaf_limit(&config, BOOT_RAM_MAX_LEAF),
                BootRamOwner::BootOwned => table.map(&config),
            }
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

/// Who owns one sub-range of boot RAM.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BootRamOwner {
    /// Free RAM the runtime may later allocate, remap or unmap per page.
    Allocatable,
    /// Range owned by the firmware, the loader or this boot stage.
    BootOwned,
}

/// Splits one boot RAM range into allocatable and boot-owned segments.
///
/// `crate::mem::memory_map()` already separates firmware reservations, the
/// kernel image and the ranges this boot stage owns from free RAM before the
/// MMU is enabled, so the split needs no allocation. The segments exactly
/// cover `range`: every byte keeps the mapping the previous single-range
/// mapping produced, and only the allocatable part uses the smaller leaf.
fn for_each_boot_ram_segment(
    range: Range<usize>,
    mut map_segment: impl FnMut(Range<usize>, BootRamOwner) -> PagingResult,
) -> PagingResult {
    let mut cursor = range.start;
    while cursor < range.end {
        let Some(owned_start) = next_owned_start(cursor, range.end) else {
            return map_segment(cursor..range.end, BootRamOwner::Allocatable);
        };
        if owned_start > cursor {
            map_segment(cursor..owned_start, BootRamOwner::Allocatable)?;
        }
        let owned_end = owned_run_end(owned_start, range.end);
        map_segment(owned_start..owned_end, BootRamOwner::BootOwned)?;
        cursor = owned_end;
    }
    Ok(())
}

/// Returns the first address at or after `from` that is not free RAM.
fn next_owned_start(from: usize, end: usize) -> Option<usize> {
    crate::mem::memory_map()
        .iter()
        .filter(|descriptor| descriptor.memory_type != MemoryType::Free)
        .filter_map(|descriptor| {
            let owned = descriptor.range();
            (owned.start < end && owned.end > from).then(|| owned.start.max(from))
        })
        .min()
}

/// Returns the end of the continuous non-free run that starts at `start`.
fn owned_run_end(start: usize, end: usize) -> usize {
    let mut cursor = start;
    loop {
        let mut extended = false;
        for descriptor in crate::mem::memory_map()
            .iter()
            .filter(|descriptor| descriptor.memory_type != MemoryType::Free)
        {
            let owned = descriptor.range();
            if owned.start <= cursor && cursor < owned.end {
                let next = owned.end.min(end);
                if next > cursor {
                    cursor = next;
                    extended = true;
                }
            }
        }
        if !extended {
            return cursor;
        }
    }
}
