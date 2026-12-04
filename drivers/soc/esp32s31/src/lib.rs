#![no_std]

//! ESP32-S31 HP-core peripherals used with an ESP-IDF second-stage loader.

use mmio_api::MmioRaw;

#[cfg(any(target_arch = "riscv32", test))]
mod counter;

#[cfg(target_arch = "riscv32")]
pub mod lcd;
#[cfg(target_arch = "riscv32")]
pub mod timer;

/// Access to the S31 peripheral windows supplied by the kernel or bootloader.
pub struct Peripherals {
    registers: fn(usize, usize) -> MmioRaw,
}

impl Peripherals {
    /// Binds the peripheral driver to a platform's MMIO address space.
    ///
    /// # Safety
    /// For every requested window the provider must return the aligned, live S31
    /// device mapping for that physical address and size. The boot owner must
    /// serialize configuration with other users of the same hardware.
    pub const unsafe fn new(registers: fn(usize, usize) -> MmioRaw) -> Self {
        Self { registers }
    }

    /// Clears the watchdog enable bits and restores register write protection.
    pub fn finish_boot_watchdog(&self) {
        let watchdog = (self.registers)(0x2080_1000, 0x1c);
        const WRITE_KEY: u32 = 0x50d8_3aa1;
        const RUN: u32 = 1 << 31;
        const FLASH_BOOT: u32 = 1 << 12;
        watchdog.write(0x18, WRITE_KEY);
        watchdog.write(0, watchdog.read::<u32>(0) & !(RUN | FLASH_BOOT));
        watchdog.write(0x18, 0u32);
    }
}

/// HP peripheral windows used by the early drivers.
pub const MMIO_RANGES: &[(usize, usize)] = &[
    (0x10800000, 0x2000),
    (0x20348000, 0x300),
    (0x20391000, 0x100),
    (0x20396000, 0x100),
    (0x20399000, 0x100),
    (0x20504800, 0x200),
    (0x20582000, 0x100),
    (0x20585000, 0x200),
    (0x20586000, 0x300),
    (0x20587000, 0x400),
    (0x20801000, 0x1c),
];
