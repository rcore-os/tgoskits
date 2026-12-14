//! Polling RX access to the ESP32-S31 UART.
//!
//! UART0 TX is left to the HAL/SBI console: hart0 shares the pin and direct TX
//! can wedge the FIFO. This module only reads the receive FIFO for console
//! input.

use core::sync::atomic::{AtomicUsize, Ordering};

const UART_PADDR: usize = 0x2038_a000;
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
    let mapped = crate::mmio::iomap(UART_PADDR, 0x1000)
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
