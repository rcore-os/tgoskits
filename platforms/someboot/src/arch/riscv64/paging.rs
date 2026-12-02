use core::arch::asm;

use page_table_generic::MapConfig;
use ranges_ext::RangeOp;

use crate::{
    console::print_mapping,
    mem::{
        __io, __kimage_va, __va, MemAttributes, PageTableInfo, PteConfig, cpu_area_phys_to_virt,
    },
    smp::PerCpuMeta,
};

pub fn enable_mmu() -> ! {
    if let Err(err) = setup_page_table() {
        panic!("failed to setup riscv64 page table: {err:?}");
    }

    let mmu_entry_phys = super::entry::mmu_entry as *const () as usize;
    // The primary record remains on the dedicated linker boot stack. The
    // runtime stack is a distinct allocation, so its existing top-of-stack ABI
    // does not need a boot-record reservation.
    let v_sp = crate::smp::primary_stack_top_virtual(crate::smp::early_current_cpu_idx())
        .expect("primary reserved stack must be addressable before final per-CPU initialization");
    let v_entry = __kimage_va(mmu_entry_phys) as usize;

    println!("MMU Entry point at physical address: {:#x}", mmu_entry_phys);
    println!("Enabling MMU...");

    super::write_satp(crate::mem::mmu::boot_table_addr());

    println!("MMU enabled, jumping to {v_entry:#x}, sp={v_sp:#x}");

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

fn setup_page_table() -> anyhow::Result<()> {
    println!("Mapping early memory regions...");

    let kimage = crate::mem::kimage_range();
    let k_start = kimage.start;
    let mut table = crate::mem::mmu::new_boot_table();

    let ram_pte = PteConfig {
        read: true,
        writable: true,
        executable: true,
        mem_attr: MemAttributes::Normal,
        ..Default::default()
    };

    let console = crate::console::debug_to_memory_desc();
    let uart = console.as_ref().map_or(0..0, RangeOp::range);
    // A firmware reservation can place the UART inside a /memory range.
    // Exclude its pages from both normal-memory aliases before mapping the device.
    for memory in crate::fdt::memories().flat_map(|ram| {
        [
            ram.start..ram.end.min(uart.start),
            ram.start.max(uart.end)..ram.end,
        ]
    }) {
        let start = memory.start;
        let size = memory.len();
        if size == 0 {
            continue;
        }

        print_mapping("Ram", start, start, size);

        table.map(&MapConfig {
            vaddr: start.into(),
            paddr: start.into(),
            size,
            pte: ram_pte,
            allow_huge: true,
            flush: false,
        })?;

        let high = __va(start) as usize;
        if high != start {
            print_mapping("Ram", high, start, size);
            table.map(&MapConfig {
                vaddr: high.into(),
                paddr: start.into(),
                size,
                pte: ram_pte,
                allow_huge: true,
                flush: false,
            })?;
        }
    }

    if let Some(console) = console {
        let start = console.physical_start;
        let io_vaddr = __io(start) as usize;
        // Keep the current register window across SATP, and map the window
        // that earlycon will use after entering the relocated kernel.
        for vaddr in core::iter::once(start).chain((io_vaddr != start).then_some(io_vaddr)) {
            print_mapping("Console", vaddr, start, console.size_in_bytes);
            table.map(&MapConfig {
                vaddr: vaddr.into(),
                paddr: start.into(),
                size: console.size_in_bytes,
                pte: PteConfig {
                    read: true,
                    writable: true,
                    mem_attr: MemAttributes::Device,
                    ..Default::default()
                },
                allow_huge: false,
                flush: false,
            })?;
        }
    }

    let v_start = __kimage_va(k_start) as usize;
    // Map only owned image pages; the next page may belong to the UART.
    let size = kimage.len();

    if !is_ram_alias(v_start, k_start) {
        print_mapping("KImage", v_start, k_start, size);

        table.map(&MapConfig {
            vaddr: v_start.into(),
            paddr: k_start.into(),
            size,
            pte: ram_pte,
            allow_huge: true,
            flush: false,
        })?;
    }

    let cpu_area_region = crate::smp::cpu_area_region();
    let cpu_area_virtual_start = cpu_area_phys_to_virt(cpu_area_region.start) as usize;

    if !is_ram_alias(cpu_area_virtual_start, cpu_area_region.start) {
        print_mapping(
            "PerCpu",
            cpu_area_virtual_start,
            cpu_area_region.start,
            cpu_area_region.len(),
        );

        table.map(&MapConfig {
            vaddr: cpu_area_virtual_start.into(),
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
    }

    let tb_addr = table.root_paddr();
    println!(
        "Boot page table at physical address: {:#x}",
        tb_addr.as_usize()
    );

    crate::mem::mmu::set_boot_table(table);
    crate::set_kernel_page_table_paddr(tb_addr.as_usize());
    let _ = PageTableInfo {
        asid: 0,
        addr: tb_addr.as_usize(),
    };

    Ok(())
}

fn is_ram_alias(vaddr: usize, paddr: usize) -> bool {
    vaddr == paddr || vaddr == __va(paddr) as usize
}
