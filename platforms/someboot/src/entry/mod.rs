use page_table_generic::{PhysAddr, VirtAddr};

use crate::{ArchTrait, smp::PerCpuMeta};

/// Finalizes boot metadata after platform CPU area and console initialization.
///
/// # Safety
/// Call once from the primary CPU on its final mapped stack, after constructing
/// all typed CPU-local data and transferring the boot console, with local
/// IRQs masked and before starting SMP.
#[doc(hidden)]
pub unsafe fn initialize_primary_runtime() {
    // SAFETY: the caller owns the boot metadata and initialized the typed areas.
    unsafe { crate::smp::publish_percpu_layout() };
}

pub(crate) struct PrimaryCpuInitInfo {
    pub kernel_start: PhysAddr,
    pub kernel_end: PhysAddr,
    pub kernel_start_link: VirtAddr,
}

pub(crate) fn prepare_primary(params: PrimaryCpuInitInfo, uefi_seed: Option<[u8; 32]>) {
    crate::mem::setup_entry(
        params.kernel_start,
        params.kernel_end,
        params.kernel_start_link,
    );

    crate::fdt::setup_earlycon();
    let _ = crate::acpi::earlycon::acpi_setup_earlycon();
    crate::entropy::capture(uefi_seed);
}

pub(crate) fn finish_primary() {
    if let Some(cmdline) = crate::cmdline::cmdline() {
        println!("{cmdline}");
    }
    println!("VM Load @PA:{:#x}", crate::mem::kimage_range().start);
    println!("VM Load Offset: {:#x}", crate::mem::vm_load_offset());

    crate::mem::early_init();
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn primary_init_early(params: PrimaryCpuInitInfo) {
    prepare_primary(params, None);
    finish_primary();
}

/// Reports a terminal failure from the boot CPU at a point where the
/// selected console is accessible and no console operation is in progress.
#[cold]
pub(crate) fn abort_boot(message: core::fmt::Arguments<'_>) -> ! {
    ax_cpu::interrupt::disable_irqs();
    println!("someboot: {message}");
    halt_boot_cpu()
}

pub(crate) fn halt_boot_cpu() -> ! {
    loop {
        ax_cpu::interrupt::halt();
    }
}

/// Enters the platform and parks the CPU if its secondary callback returns.
///
/// # Safety
/// Enter once on the target secondary after it has enabled paging and
/// switched to its mapped boot stack with local IRQs masked. `cpu_meta_paddr`
/// must name this CPU's finalized, immutable boot record in the current
/// physical map.
pub(crate) unsafe extern "C" fn secondary_entry(cpu_meta_paddr: usize) -> ! {
    crate::arch::Arch::per_cpu_trap_init(false);
    let virt = crate::mem::phys_to_virt(cpu_meta_paddr);
    // SAFETY: the trampoline supplies this CPU's live immutable boot record.
    let cpu_meta = unsafe { &*virt.cast::<PerCpuMeta>() };
    unsafe extern "C" {
        fn __someboot_secondary(cpu_meta: &PerCpuMeta);
    }
    // SAFETY: the trampoline enters once on this CPU with its stack and
    // translation established, IRQs masked, and its finalized record.
    unsafe { __someboot_secondary(cpu_meta) };
    ax_cpu::interrupt::disable_irqs();
    halt_boot_cpu()
}
