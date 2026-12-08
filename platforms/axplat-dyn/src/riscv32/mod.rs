//! Single-hart machine-mode adapters for the boot-provided resources.
mod irq;
mod mem;

use core::{num::NonZeroU32, ptr::NonNull};

use ax_plat::console::{
    ConsoleDeviceIdError, ConsoleDeviceIdResult, ConsoleHandoffError, ConsoleHandoffResult,
    ConsoleIrqEvent,
};
unsafe extern "C" {
    static mut __percpu_base: u8;
    static __percpu_end: u8;
}

struct Machine;

#[ax_plat::impl_plat_interface]
impl ax_plat::console::ConsoleIf for Machine {
    fn write_bytes(bytes: &[u8]) {
        somehal::console::write_bytes(bytes);
    }
    fn read_bytes(_bytes: &mut [u8]) -> usize {
        0
    }
    fn device_id() -> ConsoleDeviceIdResult {
        Err(ConsoleDeviceIdError::NotSpecified)
    }
    fn begin_runtime_handoff() -> ConsoleHandoffResult {
        Err(ConsoleHandoffError::InvalidState)
    }
    fn commit_runtime_handoff() -> ConsoleHandoffResult {
        Err(ConsoleHandoffError::InvalidState)
    }
    fn rollback_runtime_handoff() -> ConsoleHandoffResult {
        Err(ConsoleHandoffError::InvalidState)
    }
    fn fail_runtime_handoff_closed() {}
    fn irq_num() -> Option<ax_plat::irq::IrqId> {
        None
    }
    fn set_input_irq_enabled(_enabled: bool) {}
    fn handle_irq() -> ConsoleIrqEvent {
        ConsoleIrqEvent::empty()
    }
}

#[unsafe(no_mangle)]
extern "C" fn __someboot_main() -> ! {
    // The ROM keeps the second HP hart parked. All initializers run once,
    // with interrupts masked and permanent linker-reserved CPU area storage.
    let base = &raw mut __percpu_base;
    let stride = (&raw const __percpu_end).addr() - base.addr();
    let region = ax_percpu::PerCpuRegion::new(NonNull::new(base).unwrap(), stride, NonZeroU32::MIN);
    // SAFETY: The linker reserves a distinct writable aligned area for CPU0.
    unsafe { ax_percpu::initialize_layout(region) }.expect("initialize primary CPU area");
    // SAFETY: Only hart 0 reaches this entry, with interrupts masked.
    unsafe { crate::bind_boot_cpu(cpu_local::CpuIndex::from_u32(0).unwrap()) }
        .expect("bind primary CPU area");
    // SAFETY: The primary hart owns the boot console and its reserved hardware.
    unsafe { somehal::console::init() };
    ax_cpu::boot::init_clic_trap();
    ax_plat::call_main(0, 0)
}

#[ax_plat::impl_plat_interface]
impl ax_plat::platform::PlatformInfoIf for Machine {
    fn platform_name() -> &'static str {
        somehal::arch::model()
    }
}

#[ax_plat::impl_plat_interface]
impl ax_plat::cpu::CpuTopologyIf for Machine {
    fn resolve_cpu_index(id: usize) -> Option<usize> {
        (id == 0).then_some(0)
    }
    fn cpu_capacity(id: usize) -> Option<u16> {
        (id == 0).then_some(1024)
    }
}

#[ax_plat::impl_plat_interface]
impl ax_plat::power::PowerIf for Machine {
    fn cpu_num() -> usize {
        1
    }
    fn system_off() -> ! {
        somehal::console::finish();
        ax_cpu::interrupt::halt()
    }
    fn system_reset() -> ! {
        somehal::arch::reset()
    }
}
