//! Board Support Package (BSP) for QEMU `riscv32 -M virt -bios none` and ESP32-P4.

use core::fmt;

#[cfg(not(feature = "esp32p4"))]
mod board {
    use core::ptr::{read_volatile, write_volatile};

    /// QEMU virt NS16550A UART MMIO base address.
    const UART0_BASE: usize = 0x1000_0000;
    const UART_THR: usize = 0x00;
    const UART_LSR: usize = 0x05;
    const UART_LSR_THRE: u8 = 1 << 5;

    /// QEMU virt CLINT MMIO base address (10 MHz timebase).
    const CLINT_BASE: usize = 0x0200_0000;
    const CLINT_MTIMECMP0: usize = CLINT_BASE + 0x4000;
    const CLINT_MTIME: usize = CLINT_BASE + 0xBFF8;
    pub const TIMER_FREQ_HZ: u64 = 10_000_000;
    pub const TICK_HZ: u64 = 1_000;

    /// QEMU virt SiFive test finisher device for clean machine shutdown.
    const SIFIVE_TEST_BASE: usize = 0x0010_0000;
    const FINISHER_PASS: u32 = 0x5555;
    const FINISHER_FAIL: u32 = 0x3333;

    pub const BOARD_NAME: &str = "qemu-riscv32-virt (M-mode, no-MMU)";

    pub fn init() {}

    pub fn uart_putc(byte: u8) {
        // SAFETY: NS16550A MMIO region is identity-mapped in M-mode on QEMU virt.
        unsafe {
            while (read_volatile((UART0_BASE + UART_LSR) as *const u8) & UART_LSR_THRE) == 0 {
                core::hint::spin_loop();
            }
            write_volatile((UART0_BASE + UART_THR) as *mut u8, byte);
        }
    }

    /// Reads the 64-bit CLINT `mtime` counter safely on 32-bit RISC-V.
    pub fn timer_now() -> u64 {
        // SAFETY: CLINT `mtime` is a 64-bit memory-mapped counter at `0x0200_BFF8`.
        unsafe {
            loop {
                let hi1 = read_volatile((CLINT_MTIME + 4) as *const u32);
                let lo = read_volatile(CLINT_MTIME as *const u32);
                let hi2 = read_volatile((CLINT_MTIME + 4) as *const u32);
                if hi1 == hi2 {
                    return (u64::from(hi1) << 32) | u64::from(lo);
                }
            }
        }
    }

    /// Programs CLINT `mtimecmp` using the RV32 glitch-free write order.
    pub fn timer_set_next(deadline: u64) {
        let lo = deadline as u32;
        let hi = (deadline >> 32) as u32;
        // SAFETY: CLINT `mtimecmp0` is memory-mapped at `0x0200_4000`.
        unsafe {
            write_volatile((CLINT_MTIMECMP0 + 4) as *mut u32, u32::MAX);
            write_volatile(CLINT_MTIMECMP0 as *mut u32, lo);
            write_volatile((CLINT_MTIMECMP0 + 4) as *mut u32, hi);
        }
    }

    pub fn timer_ack() {}

    pub fn shutdown(success: bool) -> ! {
        let code = if success { FINISHER_PASS } else { FINISHER_FAIL };
        // SAFETY: SiFive test finisher MMIO triggers immediate QEMU exit.
        unsafe {
            write_volatile(SIFIVE_TEST_BASE as *mut u32, code);
        }
        loop {
            crate::arch::wfi();
        }
    }
}

#[cfg(feature = "esp32p4")]
mod board {
    use core::ptr::{read_volatile, write_volatile};

    /// ESP32-P4 HP UART0 peripheral base (`0x500C_A000`).
    const UART0_BASE: usize = 0x500C_A000;
    const UART_FIFO_OFF: usize = 0x00;
    const UART_STATUS_OFF: usize = 0x1C;
    const UART_TXFIFO_CNT_SHIFT: u32 = 16;
    const UART_TXFIFO_CNT_MASK: u32 = 0xFF;

    /// ESP32-P4 SYSTIMER peripheral base (`0x500C_9000`, 16 MHz counter).
    const SYSTIMER_BASE: usize = 0x500C_9000;
    const SYSTIMER_CONF_OFF: usize = 0x00;
    const SYSTIMER_UNIT0_OP_OFF: usize = 0x04;
    const SYSTIMER_TARGET0_HI_OFF: usize = 0x1C;
    const SYSTIMER_TARGET0_LO_OFF: usize = 0x20;
    const SYSTIMER_TARGET0_CONF_OFF: usize = 0x34;
    const SYSTIMER_UNIT0_VAL_HI_OFF: usize = 0x40;
    const SYSTIMER_UNIT0_VAL_LO_OFF: usize = 0x44;
    const SYSTIMER_COMP0_LOAD_OFF: usize = 0x50;
    const SYSTIMER_INT_ENA_OFF: usize = 0x64;
    const SYSTIMER_INT_CLR_OFF: usize = 0x6C;

    /// ESP32-P4 CLIC base (`0x2080_0000`) & Interrupt Matrix base (`0x500D_6000`).
    const CLIC_BASE: usize = 0x2080_0000;
    const CLIC_INTCTL_SYSTIMER0_OFF: usize = 0x1000 + 37 * 4;
    const INTMTX_CORE0_BASE: usize = 0x500D_6000;
    const INTMTX_SYSTIMER_TARGET0_OFF: usize = 52 * 4;

    pub const TIMER_FREQ_HZ: u64 = 16_000_000;
    pub const TICK_HZ: u64 = 1_000;
    pub const BOARD_NAME: &str = "esp32-p4 (HP L2MEM 768KB, M-mode, no-MMU, CLIC/SYSTIMER)";

    pub fn init() {
        // Enable SYSTIMER Unit 0/Comparator 0 clocks and route SYSTIMER Target 0
        // through the Interrupt Matrix to CLIC IRQ 37.
        // SAFETY: ESP32-P4 SYSTIMER, INTMTX, and CLIC MMIO registers are identity-mapped in M-mode.
        unsafe {
            let conf = read_volatile((SYSTIMER_BASE + SYSTIMER_CONF_OFF) as *const u32);
            write_volatile(
                (SYSTIMER_BASE + SYSTIMER_CONF_OFF) as *mut u32,
                conf | (1 << 30) | (1 << 24),
            );
            write_volatile((SYSTIMER_BASE + SYSTIMER_INT_ENA_OFF) as *mut u32, 1 << 0);
            write_volatile(
                (INTMTX_CORE0_BASE + INTMTX_SYSTIMER_TARGET0_OFF) as *mut u32,
                37,
            );
            // Enable CLIC line 37 (IE=1, edge/level default, priority=0x80).
            write_volatile(
                (CLIC_BASE + CLIC_INTCTL_SYSTIMER0_OFF) as *mut u32,
                (0x80 << 24) | (1 << 8),
            );
        }
    }

    pub fn uart_putc(byte: u8) {
        // SAFETY: ESP32-P4 UART0 MMIO registers are identity-mapped in M-mode.
        unsafe {
            while ((read_volatile((UART0_BASE + UART_STATUS_OFF) as *const u32)
                >> UART_TXFIFO_CNT_SHIFT)
                & UART_TXFIFO_CNT_MASK)
                >= 120
            {
                core::hint::spin_loop();
            }
            write_volatile((UART0_BASE + UART_FIFO_OFF) as *mut u32, u32::from(byte));
        }
    }

    pub fn timer_now() -> u64 {
        // SAFETY: ESP32-P4 SYSTIMER Unit 0 update latch and 52-bit counter readout.
        unsafe {
            write_volatile((SYSTIMER_BASE + SYSTIMER_UNIT0_OP_OFF) as *mut u32, 1 << 30);
            while (read_volatile((SYSTIMER_BASE + SYSTIMER_UNIT0_OP_OFF) as *const u32)
                & (1 << 29))
                == 0
            {
                core::hint::spin_loop();
            }
            let hi = read_volatile((SYSTIMER_BASE + SYSTIMER_UNIT0_VAL_HI_OFF) as *const u32)
                & 0x000F_FFFF;
            let lo = read_volatile((SYSTIMER_BASE + SYSTIMER_UNIT0_VAL_LO_OFF) as *const u32);
            (u64::from(hi) << 32) | u64::from(lo)
        }
    }

    pub fn timer_set_next(deadline: u64) {
        let lo = deadline as u32;
        let hi = ((deadline >> 32) as u32) & 0x000F_FFFF;
        // SAFETY: ESP32-P4 SYSTIMER Target 0 alarm registers.
        unsafe {
            write_volatile((SYSTIMER_BASE + SYSTIMER_TARGET0_CONF_OFF) as *mut u32, 0);
            write_volatile((SYSTIMER_BASE + SYSTIMER_TARGET0_HI_OFF) as *mut u32, hi);
            write_volatile((SYSTIMER_BASE + SYSTIMER_TARGET0_LO_OFF) as *mut u32, lo);
            write_volatile((SYSTIMER_BASE + SYSTIMER_COMP0_LOAD_OFF) as *mut u32, 1);
        }
    }

    pub fn timer_ack() {
        // SAFETY: Clears SYSTIMER Target 0 raw interrupt status.
        unsafe {
            write_volatile((SYSTIMER_BASE + SYSTIMER_INT_CLR_OFF) as *mut u32, 1 << 0);
        }
    }

    pub fn shutdown(_success: bool) -> ! {
        loop {
            crate::arch::wfi();
        }
    }
}

pub use board::{
    BOARD_NAME, TICK_HZ, TIMER_FREQ_HZ, init, shutdown, timer_ack, timer_now, timer_set_next,
    uart_putc,
};

pub const TICKS_PER_INTERVAL: u64 = TIMER_FREQ_HZ / TICK_HZ;

struct ConsoleWriter;

impl fmt::Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if b == b'\n' {
                uart_putc(b'\r');
            }
            uart_putc(b);
        }
        Ok(())
    }
}

pub fn print_args(args: fmt::Arguments<'_>) {
    use fmt::Write;
    let _ = ConsoleWriter.write_fmt(args);
}

#[macro_export]
macro_rules! kprintln {
    () => {
        $crate::platform::print_args(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::platform::print_args(format_args!("{}\n", format_args!($($arg)*)))
    };
}
