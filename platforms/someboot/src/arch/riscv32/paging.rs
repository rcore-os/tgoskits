use core::arch::asm;

use page_table_generic::{MapConfig, PagingResult};

use crate::{
    console::print_mapping,
    mem::{
        __io, __kimage_va, __va, MemAttributes, MemoryDescriptor, PteConfig, cpu_area_phys_to_virt,
        mmu::verify_uart_mapping,
    },
    smp::PerCpuMeta,
};

pub fn enable_mmu(early_mmio: Option<MemoryDescriptor>) -> ! {
    let uart_mapping = setup_page_table(early_mmio).unwrap_or_else(|error| {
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

fn setup_page_table(early_mmio: Option<MemoryDescriptor>) -> PagingResult<PagingResult> {
    println!("Mapping early memory regions...");

    let kimage = crate::mem::kimage_mapping_range();
    let k_start = kimage.start;
    let mut table = crate::mem::mmu::new_boot_table();
    println!("Boot table root: {:#x}", table.root_paddr().as_usize());

    let ram_pte = PteConfig {
        read: true,
        writable: true,
        executable: true,
        mem_attr: MemAttributes::Normal,
        ..Default::default()
    };

    // Exclude device pages from both normal-memory aliases.
    for memory in crate::mem::ram_without_mmio(crate::fdt::memories(), early_mmio.as_ref()) {
        let start = memory.start;
        let size = memory.len();

        print_mapping("Ram", start, start, size);

        table.map(&MapConfig {
            vaddr: start.into(),
            paddr: start.into(),
            size,
            pte: ram_pte,
            allow_huge: true,
            flush: false,
        })?;
        println!("Ram mapped: {start:#x} size {size:#x}");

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
    println!("Ram loop done");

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
    println!("KImage checked");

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

    // 设备别名窗口：somehal 的 CLIC/矩阵代码直接使用 `__io`，必须在启动
    // 页表里就建立这些只读窗口，后续内核 aspace 会克隆对应根表项。
    for range in crate::arch::static_mmio_ranges() {
        let vaddr = __io(range.start) as usize;
        print_mapping("Device", vaddr, range.start, range.len());
        table.map(&MapConfig {
            vaddr: vaddr.into(),
            paddr: range.start.into(),
            size: range.len(),
            pte: PteConfig {
                read: true,
                writable: true,
                mem_attr: MemAttributes::Device,
                ..Default::default()
            },
            allow_huge: false,
            flush: false,
        })?;
        println!("Device mapped: {vaddr:#x}");
    }
    println!("Device loop done");

    let uart_mapping = early_mmio.map_or(Ok(()), |region| {
        let start = region.physical_start;
        let io_vaddr = __io(start) as usize;
        // Both ordinary RAM aliases excluded these pages. If the second
        // mapping fails, the first remains an NX device alias and is unused.
        for vaddr in core::iter::once(start).chain((io_vaddr != start).then_some(io_vaddr)) {
            table.map(&MapConfig {
                vaddr: vaddr.into(),
                paddr: start.into(),
                size: region.size_in_bytes,
                pte: PteConfig {
                    read: true,
                    writable: true,
                    mem_attr: MemAttributes::Device,
                    ..Default::default()
                },
                allow_huge: false,
                flush: false,
            })?;
            verify_uart_mapping(&table, &region, vaddr)?;
            print_mapping("Console", vaddr, start, region.size_in_bytes);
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

fn is_ram_alias(vaddr: usize, paddr: usize) -> bool {
    vaddr == paddr || vaddr == __va(paddr) as usize
}
