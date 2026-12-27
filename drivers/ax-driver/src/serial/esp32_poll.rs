//! Polling RX access to the ESP32-S31 UART.
//!
//! UART0 TX is left to the HAL/SBI console: hart0 shares the pin and direct TX
//! can wedge the FIFO. This module only reads the receive FIFO for console
//! input.

use core::sync::atomic::{AtomicUsize, Ordering};

/// UART0 register page on the ESP32-S31.
pub const UART0_PADDR: usize = 0x2038_a000;
/// CLIC input line wired to the UART0 RX interrupt.
pub const RX_IRQ_LINE: u32 = 32;
/// Console UART line rate configured by the loader (8N1).
pub const CONSOLE_BAUDRATE: u32 = 115_200;
const REG_FIFO: usize = 0x00;
const REG_INT_ENA: usize = 0x0c;
const REG_INT_CLR: usize = 0x10;
const REG_STATUS: usize = 0x1c;
const REG_CONF0: usize = 0x20;
const REG_CONF1: usize = 0x24;
const REG_TOUT_CONF: usize = 0x64;
const REG_CLK_CONF: usize = 0x88;
const REG_UPDATE: usize = 0x98;
const TX_SCLK_EN: u32 = 1 << 24;
const RX_SCLK_EN: u32 = 1 << 25;
const RX_IRQ_ENA: u32 = (1 << 0) | (1 << 8); // RXFIFO_FULL | RXFIFO_TOUT

static BASE: AtomicUsize = AtomicUsize::new(0);

fn base() -> Option<usize> {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        return Some(base);
    }
    let mapped = crate::mmio::iomap(UART0_PADDR, 0x1000)
        .map_err(|error| log::warn!("ESP32-S31 UART RX mapping failed: {error:?}"))
        .ok()?;
    let base = mapped.as_ptr() as usize;
    // The loader configures the console for transmit; bring the receiver up
    // with 8N1 and a one-byte FIFO threshold, without touching the divider.
    write32(base, REG_INT_ENA, 0);
    write32(base, REG_INT_CLR, u32::MAX);
    write32(
        base,
        REG_CLK_CONF,
        read32(base, REG_CLK_CONF) | TX_SCLK_EN | RX_SCLK_EN,
    );
    let conf0 = read32(base, REG_CONF0) & !0x3f | (3 << 2) | (1 << 4);
    write32(base, REG_CONF0, conf0);
    write32(base, REG_CONF1, read32(base, REG_CONF1) & !0xff | 1);
    write32(base, REG_TOUT_CONF, 1 | (10 << 2));
    write32(base, REG_UPDATE, 1);
    for _ in 0..100_000 {
        if read32(base, REG_UPDATE) & 1 == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    write32(base, REG_INT_CLR, u32::MAX);
    write32(base, REG_INT_CLR, u32::MAX);
    BASE.store(base, Ordering::Release);
    Some(base)
}

fn read32(base: usize, offset: usize) -> u32 {
    // SAFETY: base owns the mapped UART page.
    unsafe { core::ptr::read_volatile((base + offset) as *const u32) }
}

fn write32(base: usize, offset: usize, value: u32) {
    // SAFETY: see `read32`.
    unsafe { core::ptr::write_volatile((base + offset) as *mut u32, value) }
}

fn rx_count(base: usize) -> usize {
    (read32(base, REG_STATUS) & 0xff) as usize
}

/// Returns whether the receive FIFO holds at least one byte.
pub fn rx_ready() -> bool {
    base().is_some_and(|base| rx_count(base) != 0)
}

/// Reads pending receive bytes into `out`, stopping when the FIFO is empty.
pub fn read_rx(out: &mut [u8]) -> usize {
    let Some(base) = base() else {
        return 0;
    };
    let mut count = 0;
    while count < out.len() && rx_count(base) != 0 {
        out[count] = read32(base, REG_FIFO) as u8;
        count += 1;
    }
    count
}

/// Initializes the receiver with its interrupt source masked and clears
/// pending status before an IRQ handler is registered.
pub fn mask_rx_irq() {
    let Some(base) = base() else {
        return;
    };
    write32(base, REG_INT_ENA, 0);
    write32(base, REG_INT_CLR, u32::MAX);
}

/// Masks the UART receive interrupt source; called from hard IRQ context.
pub fn disable_rx_irq() {
    let base = BASE.load(Ordering::Acquire);
    if base != 0 {
        write32(base, REG_INT_ENA, 0);
    }
}

/// Clears stale receive status and unmasks the UART receive interrupt.
pub fn enable_rx_irq() {
    if let Some(base) = base() {
        write32(base, REG_INT_CLR, u32::MAX);
        write32(base, REG_INT_ENA, RX_IRQ_ENA);
    }
}

/// Discards every byte currently held in the receive FIFO.
pub fn discard_rx() {
    let Some(base) = base() else {
        return;
    };
    while rx_count(base) != 0 {
        read32(base, REG_FIFO);
    }
    write32(base, REG_INT_CLR, u32::MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_masks_before_enabling() {
        let mut regs = [0u32; 0x1000 / 4];
        let vaddr = regs.as_mut_ptr() as usize;
        crate::test_support::register_mmio_mapping(UART0_PADDR, 0x1000, vaddr);
        // Simulate an armed receiver with a stale interrupt status.
        regs[REG_INT_ENA / 4] = RX_IRQ_ENA;
        regs[REG_INT_CLR / 4] = 0;

        mask_rx_irq();
        assert_eq!(regs[REG_INT_ENA / 4], 0);
        assert_eq!(regs[REG_INT_CLR / 4], u32::MAX);

        enable_rx_irq();
        assert_eq!(regs[REG_INT_ENA / 4], RX_IRQ_ENA);
        assert_eq!(regs[REG_INT_CLR / 4], u32::MAX);

        disable_rx_irq();
        assert_eq!(regs[REG_INT_ENA / 4], 0);
    }
}
