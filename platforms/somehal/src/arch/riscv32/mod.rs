use core::ptr::NonNull;

use esp32s31_peripherals::Peripherals;
use mmio_api::MmioRaw;
// Link the RV32 machine-mode entry selected by the image linker script.
use someboot as _;

pub mod console;
mod mem;
pub mod timer;

pub use esp32s31_peripherals::MMIO_RANGES;
pub use mem::{ram, reserved_ram};

// SAFETY: This ESP-IDF image runs in machine mode with identity-mapped S31
// device windows. It owns the early timer, watchdog and configured boot panel.
const SOC: Peripherals = unsafe { Peripherals::new(registers) };

fn registers(base: usize, size: usize) -> MmioRaw {
    // SAFETY: Only the S31 driver calls this provider with aligned peripheral
    // windows. The M-mode image keeps those physical addresses mapped until reset.
    unsafe { MmioRaw::new(base.into(), NonNull::new(base as *mut u8).unwrap(), size) }
}

pub fn post_paging() {
    rdrive::init(rdrive::Platform::Static).expect("initialize static platform devices");
    SOC.finish_boot_watchdog();
}

unsafe extern "C" {
    fn software_reset();
}

/// Board name selected by the firmware build preset.
pub fn model() -> &'static str {
    option_env!("AX_BOARD_MODEL").unwrap_or("ESP-IDF")
}

/// Resets the chip through its ROM ABI.
pub fn reset() -> ! {
    // SAFETY: The S31 ESP-IDF image script supplies the fixed ROM reset entry.
    unsafe { software_reset() };
    // If the ROM returns before reset takes effect, keep this hart parked.
    loop {
        riscv::asm::wfi();
    }
}
