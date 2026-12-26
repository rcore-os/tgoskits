#[cfg(target_arch = "riscv64")]
pub(crate) fn uart_write(bytes: &[u8]) {
    const UART: usize = 0x1000_0000;
    for byte in bytes {
        // SAFETY: QEMU virt maps the 16550-compatible UART at this MMIO base.
        unsafe {
            while core::ptr::read_volatile((UART + 5) as *const u8) & 0x20 == 0 {}
            core::ptr::write_volatile(UART as *mut u8, *byte);
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn uart_write(bytes: &[u8]) {
    for byte in bytes {
        // SAFETY: The fixture's QEMU command reserves COM1 for this sole writer.
        unsafe {
            while read_x86_port(0x3fd) & 0x20 == 0 {}
            write_x86_port(0x3f8, *byte);
        }
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn read_x86_port(port: u16) -> u8 {
    let value: u8;
    // SAFETY: The caller uses the configured COM1 port while running bare metal.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") value,
            options(nomem, nostack, preserves_flags)
        )
    };
    value
}

#[cfg(target_arch = "x86_64")]
unsafe fn write_x86_port(port: u16, value: u8) {
    // SAFETY: The caller uses the configured COM1 port while running bare metal.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags)
        )
    };
}

pub(crate) fn qemu_exit(success: bool) -> ! {
    #[cfg(target_arch = "riscv64")]
    // SAFETY: QEMU virt's SiFive test device is mapped at 0x100000.
    unsafe {
        core::ptr::write_volatile(
            0x0010_0000 as *mut u32,
            if success { 0x5555 } else { 0x3333 },
        );
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: QEMU isa-debug-exit is configured at port 0xf4 in the run script.
    unsafe {
        write_x86_port(0x00f4, if success { 0x10 } else { 0x11 });
    }
    loop {
        core::hint::spin_loop();
    }
}
