use core::{arch::naked_asm, mem::offset_of};

use aarch64_cpu::registers::{CurrentEL, Readable};

use super::{switch_to_elx, switch_to_elx_secondary};
#[cfg(not(feature = "hv"))]
use crate::mem::PageTableInfo;
use crate::{
    arch::{
        elx,
        paging::{init_mmu_secondary, secondary},
    },
    consts::VM_LOAD_ADDRESS,
    entry::PrimaryCpuInitInfo,
    smp::PerCpuMeta,
    timer::{self, ArchTimerMode},
};

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kernel_entry(_fdt_addr: usize) {
    naked_asm!(
        "mov  x9,  x0",

        // Clear BSS section from __bss_start to __bss_stop
        asm_sym_addr!(x0, "__bss_start"),
        asm_sym_addr!(x1, "__bss_stop"),
        "mov x2, #0",        // Zero value to store
        "1:",
        "cmp x0, x1",        // Compare current address with end
        "b.eq 2f",           // If reached end, exit loop
        "str x2, [x0], #8",  // Store zero and advance by 8 bytes
        "b 1b",              // Loop back
        "2:",

        asm_sym_addr!(x8, "{fdt}"),
        "str  x9, [x8]",

        "b {enter_with_boot_state}",
        fdt = sym crate::fdt::FDT_ADDR,
        enter_with_boot_state = sym enter_with_boot_state,

    )
}

/// Enters the common exception-level setup after preserving the boot state.
///
/// # Safety
///
/// The caller must initialize BSS and preserve either the direct-boot FDT or
/// the completed UEFI handoff state before entering this function.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn enter_with_boot_state() -> ! {
    naked_asm!(
        asm_sym_addr!(x8, "__cpu0_stack_top"),
        "mov sp, x8",
        "b {switch_to_elx}",
        switch_to_elx = sym switch_to_elx,
    )
}

pub extern "C" fn el_entry(timer_mode_raw: usize) -> ! {
    let firmware_el = cfg_select! {
        efi => super::efi::completed_firmware_el(),
        _ => None::<u8>,
    };
    if firmware_el.is_none() {
        super::relocate::apply();
    }
    timer::set_aarch64_timer_mode(ArchTimerMode::from_raw(timer_mode_raw as u8));
    super::trap::setup();

    let plan = match firmware_el {
        #[cfg(efi)]
        Some(_) => crate::source::efi::entry::take_primary_plan(),
        _ => {
            crate::entry::prepare_primary(primary_info(), None);
            crate::entry::direct_plan()
        }
    };
    let memory = crate::entry::execute_primary(plan);

    if let Some(level) = firmware_el {
        println!("UEFI handoff completed at EL{level}");
    }
    println!("EL: {}", CurrentEL.read(CurrentEL::EL));

    crate::arch::paging::enable_mmu(memory)
}

pub(crate) fn primary_info() -> PrimaryCpuInitInfo {
    PrimaryCpuInitInfo {
        kernel_start: ext_sym_addr!(_head).into(),
        kernel_end: ext_sym_addr!(__kernel_code_end).into(),
        kernel_start_link: VM_LOAD_ADDRESS.into(),
    }
}

pub(crate) fn mmu_entry() -> ! {
    // The boot root also covers primary-only resources, so EL1 keeps a
    // dedicated empty lower root: the physical address zero it would replace
    // is firmware memory the walker must never read. EL2 has no EL1
    // lower-half root to switch.
    #[cfg(not(feature = "hv"))]
    {
        elx::set_user_table(PageTableInfo {
            asid: 0,
            addr: secondary::empty_lower_root_paddr(),
        });
        ax_cpu::barrier::data_sync_system();
        ax_cpu::barrier::instruction_sync();
    }
    elx::flush_tlb(None);
    super::trap::setup();

    // crate::mem::reset_memory_map();
    crate::arch::relocate::reset();
    crate::prime_entry()
}

/// Continues secondary startup once the trampoline runs at its final address.
///
/// # Safety
/// Enter once on the target secondary with local IRQs masked, after the
/// architecture trampoline installed the minimal transition root, switched to
/// the CPU's final stack and jumped to this mapped entry. `cpu_meta_paddr`
/// must name this CPU's published, immutable boot record.
pub(crate) unsafe extern "C" fn secondary_kernel_entry(cpu_meta_paddr: usize) -> ! {
    // SAFETY: the trampoline entered this CPU once with its boot record and
    // the minimal root; only the final kernel root is still missing.
    unsafe { secondary::enter_final_root(cpu_meta_paddr) };
    // SAFETY: the root switch kept the shared entry, its stack and the record
    // mapped, and this CPU still owns the same record.
    unsafe { crate::entry::secondary_entry(cpu_meta_paddr) }
}

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn _secondary_entry(_arg: usize) -> ! {
    naked_asm!(
        "mov x20, x0",
        "ldr x1, [x20, {stack_top_offset}]",
        "mov sp, x1",
        "mov x0, x20",
        "bl {switch_to_elx_secondary}",
        switch_to_elx_secondary = sym switch_to_elx_secondary,
        stack_top_offset = const offset_of!(crate::smp::PerCpuMeta, stack_top),
    )
}

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn secondary_el_entry(_cpu_meta_paddr: usize) -> ! {
    naked_asm!(
        "bl {init_mmu}",
        "mov x20, x0",
        "ldr x8, [x20, {stack_top_virt_offset}]",
        "mov sp, x8",
        "ldr x8, [x20, {entry_offset}]",
        "blr x8",
        "b .",
        init_mmu = sym init_mmu_secondary,
        stack_top_virt_offset = const offset_of!(PerCpuMeta, stack_top_virt),
        entry_offset = const offset_of!(PerCpuMeta, entry_virt),
    )
}
