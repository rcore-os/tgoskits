use super::head::_head;
use crate::{
    entry::PrimaryCpuInitInfo,
    handoff::{protocol::HandoffRecord, received},
};

unsafe extern "C" {
    fn __kernel_code_end();
}

#[unsafe(no_mangle)]
pub extern "C" fn kernel_entry() -> ! {
    ax_cpu::interrupt::disable_irqs();
    clear_bss();
    crate::entry::prepare_primary(primary_info(), None);
    enter_with_boot_state(crate::entry::direct_plan())
}

/// x86_64 warm-boot receiver reached from `x86_64_warm_entry`.
///
/// # Safety
/// A trusted loader verified relocation and identity mapping for one CPU with
/// local interrupts masked and `RSP % 16 == 8`. RDI is a valid post-EBS v4
/// `HandoffRecord` and RSI the ACPI 2 RSDP physical address. The record, stack
/// and ACPI tables lie in RESERVED ranges and do not overlap the target image
/// or one another; ACPI data referenced by those ranges is readable and
/// immutable within the identity mapping, and the stack remains writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_64_warm_entry_rust(pointer: *const HandoffRecord, rsdp: usize) -> ! {
    ax_cpu::interrupt::disable_irqs();
    clear_bss();
    let info = primary_info();
    // SAFETY: the loader supplies the identity-mapped record and firmware tables.
    let map = unsafe { received::x86_64::receive(pointer, rsdp, &info) };
    crate::entry::prepare_primary(info, None);
    received::restore_inherited_memory_map(&map);
    enter_with_boot_state(crate::entry::direct_plan())
}

pub(super) fn primary_info() -> PrimaryCpuInitInfo {
    PrimaryCpuInitInfo {
        kernel_start: sym_addr!(_head).into(),
        kernel_end: sym_addr!(__kernel_code_end).into(),
        kernel_start_link: crate::consts::VM_LOAD_ADDRESS.into(),
    }
}

pub(super) fn enter_with_boot_state(plan: crate::entry::PrimaryBootPlan) -> ! {
    ax_cpu::interrupt::disable_irqs();
    let memory = crate::entry::execute_primary(plan);
    super::paging::enable_mmu(memory)
}

pub(crate) fn mmu_entry() -> ! {
    super::trap::setup();
    super::trap::init_local();
    crate::prime_entry()
}

/// # Safety
/// The x86 AP trampoline must enter once on the target CPU with its mapped
/// stack, paging enabled, and local IRQs masked. `arg` is the physical address
/// of that CPU's finalized boot record.
pub(crate) unsafe extern "C" fn _secondary_entry(arg: usize) -> ! {
    // SAFETY: the trampoline provides the secondary boot context and record.
    unsafe { crate::entry::secondary_entry(arg) }
}

fn clear_bss() {
    unsafe extern "C" {
        static mut __bss_start: u8;
        static mut __bss_stop: u8;
    }

    let start = core::ptr::addr_of_mut!(__bss_start);
    let end = core::ptr::addr_of_mut!(__bss_stop);
    let len = end as usize - start as usize;
    unsafe {
        core::ptr::write_bytes(start, 0, len);
    }
}
