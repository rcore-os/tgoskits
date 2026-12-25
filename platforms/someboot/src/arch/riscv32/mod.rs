//! Single-hart RV32 machine-mode boot platform without address translation.

mod entry;
pub(crate) mod irq;
mod pte;
mod timer;
pub use pte::{Entry, Generic};

use crate::{ArchTrait, DCacheOp, SystimerArch, mem::PageTableInfo, power::CpuOnError};

#[cfg(feature = "esp32p4-ram-early")]
static P4_CLIC_TICKS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "esp32p4-ram-early")]
pub(crate) fn p4_clic_tick_count() -> usize {
    P4_CLIC_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// RV32 M-mode boot profile.
pub struct Arch;

impl ArchTrait for Arch {
    type P = Generic;
    type Console = console::Console;

    fn _va(paddr: usize) -> *mut u8 {
        paddr as *mut u8
    }
    fn cpu_current_hartid() -> usize {
        entry::boot_hartid()
    }

    fn jump_to(entry: usize, sp: usize) -> ! {
        // SAFETY: the boot owner retains the image entry and reserved stack.
        unsafe { ax_cpu::boot::jump_to(0, sp.into(), entry.into()) }
    }

    fn per_cpu_trap_init(_is_primary: bool) {
        ax_cpu::boot::init_trap();
    }
    fn trap_addr() -> usize {
        ax_cpu::boot::boot_vector()
    }
    fn virt_to_phys(vaddr: *const u8) -> usize {
        vaddr as usize
    }

    fn virtual_address_space()
    -> Result<crate::mem::VirtualAddressSpaceLayout, crate::mem::VirtualAddressSpaceError> {
        crate::mem::VirtualAddressSpaceLayout::try_new(0..0, 0..usize::MAX)
    }

    fn is_mmu_enabled() -> bool {
        false
    }
    fn kernel_page_table() -> PageTableInfo {
        PageTableInfo { asid: 0, addr: 0 }
    }
    fn set_kernel_page_table(value: PageTableInfo) {
        assert_eq!(value.addr, 0, "RV32 M-mode cannot install a page table");
    }

    fn shutdown() -> ! {
        #[cfg(not(feature = "esp32p4-ram-early"))]
        trigger_fdt_syscon("syscon-poweroff");
        ax_cpu::interrupt::halt()
    }
    fn reset() -> ! {
        #[cfg(not(feature = "esp32p4-ram-early"))]
        trigger_fdt_syscon("syscon-reboot");
        ax_cpu::interrupt::halt()
    }
    fn secondary_entry_fn_address() -> *const () {
        core::ptr::null()
    }

    unsafe fn kick_secondary_cpu(
        _hartid: usize,
        _entry: usize,
        _arg: usize,
        _clock: (),
    ) -> Result<(), CpuOnError> {
        Err(CpuOnError::NotSupported)
    }

    fn systimer_tick() -> usize {
        timer::read_counter() as usize
    }
    fn systimer_tick64() -> u64 {
        timer::read_counter()
    }
    fn dcache_range(_op: DCacheOp, _addr: usize, _size: usize) {
        ax_cpu::barrier::data_fence();
    }
}

impl SystimerArch for Arch {
    fn systimer_freq() -> usize {
        #[cfg(feature = "esp32p4-ram-early")]
        {
            return timer::P4_TIMEBASE_HZ;
        }
        #[cfg(not(feature = "esp32p4-ram-early"))]
        {
            // The QEMU-style handoff supplies the counter frequency in /cpus.
            // A board without this handoff must provide its own timer contract.
            let fdt_ptr = crate::fdt::fdt_addr().expect("RV32 M-mode timebase FDT is missing");
            // SAFETY: the boot loader supplied a readable FDT retained through boot.
            let fdt = unsafe { fdt_raw::Fdt::from_ptr(fdt_ptr) }
                .expect("RV32 M-mode timebase FDT is invalid");
            fdt.find_by_path("/cpus")
                .and_then(|cpus| cpus.find_property("timebase-frequency"))
                .and_then(|property| property.as_u32())
                .filter(|&frequency| frequency != 0)
                .map(|frequency| frequency as usize)
                .expect("RV32 M-mode timebase frequency is missing")
        }
    }
    fn systimer_stability() -> crate::timer::CounterStability {
        crate::timer::CounterStability::Stable
    }
    fn systimer_irq_id() -> crate::irq::IrqId {
        irq::systimer_irq()
    }
    fn systimer_enable() {
        timer::enable();
    }
    fn systimer_irq_enable() {
        // SAFETY: the boot timer owner has installed the M-mode trap vector.
        unsafe { ax_cpu::timer::set_irq_enabled(true) }
    }
    fn systimer_irq_disable() {
        // SAFETY: masking a local machine timer source cannot admit an IRQ.
        unsafe { ax_cpu::timer::set_irq_enabled(false) }
    }
    fn systimer_irq_is_enabled() -> bool {
        ax_cpu::timer::irq_enabled()
    }
    fn systimer_ack() {
        #[cfg(feature = "esp32p4-ram-early")]
        {
            P4_CLIC_TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }
    fn systimer_set_deadline(_deadline_ticks: u64) {
        timer::set_deadline(_deadline_ticks);
    }
    fn systimer_requires_irq_quiesce() -> bool {
        false
    }
    fn systimer_cancel_oneshot() {
        timer::stop();
    }
}

pub(crate) mod console {
    /// Firmware FDT selects the first boot UART before the runtime handoff.
    pub struct Console;

    #[cfg(not(feature = "esp32p4-ram-early"))]
    impl crate::console::ArchConsoleOps for Console {}

    #[cfg(feature = "esp32p4-ram-early")]
    impl crate::console::ArchConsoleOps for Console {
        fn init() -> bool {
            crate::console::set_platform_output();
            true
        }

        fn write_bytes(bytes: &[u8]) -> usize {
            // SAFETY: the ESP32-P4 ROM table defines this UART0 transmitter,
            // and the ROM boot loader leaves UART0 initialized.
            let tx: unsafe extern "C" fn(u8) = unsafe { core::mem::transmute(0x4fc0_0058usize) };
            for &byte in bytes {
                // SAFETY: the address was resolved from the chip ROM table.
                unsafe { tx(byte) }
            }
            bytes.len()
        }
    }
}

#[cfg(not(feature = "esp32p4-ram-early"))]
fn trigger_fdt_syscon(compatible: &str) {
    let Some(fdt_ptr) = crate::fdt::fdt_addr() else {
        return;
    };
    // SAFETY: the boot loader supplied a readable FDT retained through boot.
    let Ok(fdt) = (unsafe { fdt_raw::Fdt::from_ptr(fdt_ptr) }) else {
        return;
    };
    let Some(action) = fdt
        .all_nodes()
        .find(|node| node.compatibles().any(|item| item == compatible))
    else {
        return;
    };
    let Some(regmap) = action
        .find_property("regmap")
        .and_then(|prop| prop.as_u32())
    else {
        return;
    };
    let Some(value) = action.find_property("value").and_then(|prop| prop.as_u32()) else {
        return;
    };
    let offset = action
        .find_property("offset")
        .and_then(|prop| prop.as_u32())
        .unwrap_or(0);
    let Some(syscon) = fdt
        .all_nodes()
        .find(|node| node.find_property("phandle").and_then(|prop| prop.as_u32()) == Some(regmap))
    else {
        return;
    };
    let Some(reg) = syscon.reg().and_then(|mut regions| regions.next()) else {
        return;
    };
    let Some(end_offset) = u64::from(offset).checked_add(4) else {
        return;
    };
    if reg.address > usize::MAX as u64 || reg.size.unwrap_or(0) < end_offset {
        return;
    }
    let Some(target) = (reg.address as usize).checked_add(offset as usize) else {
        return;
    };
    // SAFETY: the boot FDT describes an identity-mapped 32-bit syscon MMIO
    // register within the validated `reg` window on this no-MMU hart.
    unsafe { core::ptr::write_volatile(target as *mut u32, value) };
}
