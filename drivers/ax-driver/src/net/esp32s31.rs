//! CoreBoard-1 GMAC 3.70a and YT8531. Adapted from the board bring-up
//! driver (ESP-IDF emac_ll/emac_hal and esp32s31_coreboard1.dts).
//! Only the SRAM rings are visible to the bus master. rd-net owns CPU
//! staging buffers and drives a single interrupt-bound poll group.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use ax_sync::RawSpinLock;
use irq_framework::{HwIrq, IrqDomainId, IrqId};
use rd_net::{
    DmaBuffer, FixedNetControl, IRxQueue, ITxQueue, NetDevice, NetDeviceInfo, NetDeviceParts,
    NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot,
    NetIrqSourceId, NetPollGroupId, NetPollGroupParts, NetPollIrqControl, NetQueueId,
    NetQueuePairParts, NetRearmResult, QueueConfig, RxCompletion, SubmitError,
};
use rdrive::probe::OnProbeError;

use crate::{
    BindingInfo, DriverGeneric,
    net::PlatformDeviceNet,
    s31_dma::{self as dma, dma_fence},
};

const DEVICE: &str = "esp32s31-gmac";
const IRQ: u32 = 36;
static IO_OFFSET: AtomicUsize = AtomicUsize::new(0);
const EMAC_BASE: usize = 0x2035_0000;

const GMAC_CONTROL: usize = EMAC_BASE;
const GMAC_FRAME_FILTER: usize = EMAC_BASE + 0x0004;
const GMAC_MII_ADDR: usize = EMAC_BASE + 0x0010;
const GMAC_MII_DATA: usize = EMAC_BASE + 0x0014;
const GMAC_VERSION: usize = EMAC_BASE + 0x0020;
const GMAC_INT_MASK: usize = EMAC_BASE + 0x003c;
const GMAC_ADDR0_HIGH: usize = EMAC_BASE + 0x0040;
const GMAC_ADDR0_LOW: usize = EMAC_BASE + 0x0044;
const GMAC_RGSMIIIS: usize = EMAC_BASE + 0x00d8;

const DMA_BUS_MODE: usize = EMAC_BASE + 0x1000;
const DMA_XMT_POLL_DEMAND: usize = EMAC_BASE + 0x1004;
const DMA_RCV_POLL_DEMAND: usize = EMAC_BASE + 0x1008;
const DMA_RCV_BASE_ADDR: usize = EMAC_BASE + 0x100c;
const DMA_TX_BASE_ADDR: usize = EMAC_BASE + 0x1010;
const DMA_STATUS: usize = EMAC_BASE + 0x1014;
const DMA_CONTROL: usize = EMAC_BASE + 0x1018;
const DMA_INTR_ENA: usize = EMAC_BASE + 0x101c;
const DMA_RX_WATCHDOG: usize = EMAC_BASE + 0x1024;
const DMA_HW_FEATURE: usize = EMAC_BASE + 0x1058;

// S31 GMAC: RI and NIS have matching bit positions in status and enable.
const DMA_RX_COMPLETE: u32 = 1 << 6;
const DMA_NORMAL_SUMMARY: u32 = 1 << 16;
const DMA_LINE_INTR: u32 = 1 << 26;

const CNNT_BASE: usize = 0x2035_9000;
const CNNT_HP_EMAC_CTRL: usize = CNNT_BASE + 0x3c;
const CNNT_EMAC_REF_CTRL: usize = CNNT_BASE + 0x40;
const CNNT_RMII_PAD_CTRL: usize = CNNT_BASE + 0x44;
const CNNT_RMII_CTRL: usize = CNNT_BASE + 0x48;
const CNNT_RX_CTRL: usize = CNNT_BASE + 0x4c;
const CNNT_TX_CTRL: usize = CNNT_BASE + 0x50;
const CNNT_GMAC_CTRL0: usize = CNNT_BASE + 0x60;

const HP_SYS_CLKRST: usize = 0x2058_7000;
const HP_SYS_EMAC_CTRL0: usize = HP_SYS_CLKRST + 0xc8;

const GPIO_BASE: usize = 0x2058_3000;
const IO_MUX_BASE: usize = 0x2058_2000;
const GPIO_FUNC_OUT_SEL: usize = GPIO_BASE + 0xaf4;
const GPIO_FUNC_IN_SEL: usize = GPIO_BASE + 0x2f4;
const GPIO_ENABLE_W1TS: usize = GPIO_BASE + 0x24;
const GPIO_OUT_W1TS: usize = GPIO_BASE + 0x08;
const GPIO_OUT_W1TC: usize = GPIO_BASE + 0x0c;

const SIG_GPIO_OUT: u32 = 256;
const SIG_MDC_OUT: u32 = 108;
const SIG_MDO_OUT: u32 = 109;
const SIG_MDI_IN: u32 = 107;

const PIN_MDC: usize = 5;
const PIN_MDIO: usize = 6;
const PIN_PHY_RST: usize = 7;

/// CNNT pad-group select: bit 1 hands GPIO13..19 to the GMAC, bit 0 hands
/// GPIO20..25 to the SD host. Without it the RGMII pads stay disconnected and
/// the MAC never sees its RX clock, which in turn keeps the DMA soft reset
/// from ever completing.
const CNNT_IO_MUX_CTRL: usize = 0x2058_83f4;
const CNNT_IO_MUX_GMAC: u32 = 1 << 1;

/// A GPIO-matrix input: bits 8:0 hold the pin number.
const IN_SEL_MATRIX: u32 = 0x200;

/// RGMII receive pins: (GPIO, GPIO-matrix input signal).
const RGMII_INPUTS: [(usize, u32); 6] = [
    (14, 184), // RXC
    (15, 178), // RX_CTL / RXDV
    (19, 179), // RXD0
    (18, 180), // RXD1
    (17, 181), // RXD2
    (16, 182), // RXD3
];
/// RGMII transmit pins (IO MUX function 2, no matrix route needed).
const RGMII_OUTPUTS: [usize; 6] = [13, 12, 8, 9, 10, 11]; // TXC, TX_CTL, TXD0..3

/// MDC divider for the ~100 MHz CSR clock: 5 = divide by 124 (~0.8 MHz).
const MDIO_CSRCLK: u32 = 5;

/// 40 MHz crystal, the parent of the MPLL.
const XTAL_HZ: u64 = 40_000_000;

// MAC control bits.
// S31 GMACCONFIG[1:0] selects the preamble length.
const MAC_RE: u32 = 1 << 2;
const MAC_TE: u32 = 1 << 3;
const MAC_DM: u32 = 1 << 11;
const MAC_FES: u32 = 1 << 14;
const MAC_PS: u32 = 1 << 15;
const MAC_IPC: u32 = 1 << 10;

// DMA bus mode.
const DMA_SWR: u32 = 1 << 0;
const DMA_ATDS: u32 = 1 << 7;
const DMA_MB: u32 = 1 << 26;
const DMA_AAL: u32 = 1 << 25;

// DMA operation mode.
const DMA_OP_SR: u32 = 1 << 1;
const DMA_OP_ST: u32 = 1 << 13;
const DMA_OP_OSF: u32 = 1 << 2;
const DMA_OP_FTF: u32 = 1 << 20;

// Descriptor status bits (enhanced and normal share these positions).
const DES0_OWN: u32 = 1 << 31;
const DES0_ES: u32 = 1 << 15;
const DES0_FS: u32 = 1 << 9;
const DES0_LS: u32 = 1 << 8;
const DES0_FL_SHIFT: u32 = 16;
const DES0_FL_MASK: u32 = 0x3fff << DES0_FL_SHIFT;

// TX descriptor control bits.
const TDES0_FS: u32 = 1 << 28;
const TDES0_LS: u32 = 1 << 29;
/// TDES3 points to the next descriptor. Bit 24 controls CRC replacement.
const TDES0_TCH: u32 = 1 << 20;
/// Enhanced RX descriptor: second address chained (RDES3 = next descriptor).
const ERDES1_SAC: u32 = 1 << 14;

pub(crate) const RX_DESCS: usize = 16;
pub(crate) const TX_DESCS: usize = 8;
pub(crate) const BUF_SIZE: usize = 1536;
/// ESP32-S31 enhanced descriptors contain eight 32-bit words.
const DESC_SIZE: usize = 32;

/// Locally administered address; the chip has no MAC in efuse we can rely on.
const MAC_ADDR: [u8; 6] = [0x02, 0x53, 0x31, 0x00, 0x00, 0x01];

// ---------------------------------------------------------------------------
// MMIO helpers
// ---------------------------------------------------------------------------

#[inline]
fn mmio(addr: usize) -> usize {
    addr + IO_OFFSET.load(Ordering::Relaxed)
}

#[inline]
fn rd(addr: usize) -> u32 {
    unsafe { core::ptr::read_volatile(mmio(addr) as *const u32) }
}

#[inline]
fn wr(addr: usize, value: u32) {
    unsafe { core::ptr::write_volatile(mmio(addr) as *mut u32, value) }
}

fn log(msg: &str) {
    log::info!("{}", msg.trim_end());
}

#[inline]
fn dget(base: usize, idx: usize, word: usize) -> u32 {
    unsafe { core::ptr::read_volatile((base + idx * DESC_SIZE + word * 4) as *const u32) }
}

#[inline]
fn dset(base: usize, idx: usize, word: usize, value: u32) {
    unsafe { core::ptr::write_volatile((base + idx * DESC_SIZE + word * 4) as *mut u32, value) }
}

// ---------------------------------------------------------------------------
// Clock, pads, MDIO and PHY
// ---------------------------------------------------------------------------

fn io_mux(pin: usize, func: u32) {
    let addr = IO_MUX_BASE + 4 * pin;
    let mut v = rd(addr);
    v = (v & !(0x7 << 12)) | (func << 12);
    v = (v & !(0x3 << 10)) | (2 << 10); // drive strength
    // Keep the input buffer on for every RGMII pad: the CNNT pads feed the
    // MAC's clock and data paths back through it, so clearing FUN_IE on an
    // output pad can starve the MAC's transmit engine even though the pad
    // itself still toggles.
    v |= 1 << 9;
    wr(addr, v);
}

fn gpio_matrix_out(pin: usize, signal: u32) {
    wr(GPIO_FUNC_OUT_SEL + 4 * pin, signal);
    wr(GPIO_ENABLE_W1TS, 1 << pin);
}

fn gpio_matrix_in(pin: usize, signal: u32) {
    // RGMII inputs and MDIO use the tested CoreBoard-1 matrix routing.
    wr(
        GPIO_FUNC_IN_SEL + 4 * signal as usize,
        IN_SEL_MATRIX | pin as u32,
    );
}

/// Enables the EMAC bus clock and pulses the block reset.
fn clock_init() {
    let v = rd(HP_SYS_EMAC_CTRL0);
    wr(HP_SYS_EMAC_CTRL0, v | 1);

    let v = rd(CNNT_HP_EMAC_CTRL);
    wr(CNNT_HP_EMAC_CTRL, v | (1 << 1));
    for _ in 0..10_000 {
        core::hint::spin_loop();
    }
    wr(CNNT_HP_EMAC_CTRL, v & !(1 << 1));
}

/// RGMII interface mode, pad clocks and pins, exactly as the Linux glue does.
fn rgmii_init() {
    // GPIO13..19 only reach the GMAC when CNNT selects the pad group.
    let sel = rd(CNNT_IO_MUX_CTRL);
    wr(CNNT_IO_MUX_CTRL, sel | CNNT_IO_MUX_GMAC);

    for (pin, sig) in RGMII_INPUTS {
        io_mux(pin, 2);
        gpio_matrix_in(pin, sig);
    }
    for pin in RGMII_OUTPUTS {
        io_mux(pin, 2);
    }
    // The vendor device tree keeps the TX clock inside the SoC: the glue feeds
    // the MAC from EMAC_REF and only drives TXC out on the pad, so the TX clock
    // matrix input (signal 185) is left untouched.

    // Interface mode: RGMII.
    let mut v = rd(CNNT_GMAC_CTRL0);
    v = (v & !(0x7 << 2)) | (1 << 2);
    wr(CNNT_GMAC_CTRL0, v);

    // No RMII pad clocks; the RMII clock pad drives the PHY reference.
    let mut v = rd(CNNT_RMII_PAD_CTRL);
    v &= !((1 << 1) | (1 << 2));
    wr(CNNT_RMII_PAD_CTRL, v);

    let mut v = rd(CNNT_RMII_CTRL);
    v = (v & !((1 << 0) | (1 << 1) | (1 << 2))) | (1 << 2);
    wr(CNNT_RMII_CTRL, v);

    // RX clock from the RX_CLK pad, 180 degrees for the RGMII setup margin.
    let mut v = rd(CNNT_RX_CTRL);
    v &= !((1 << 0) | (1 << 1) | (1 << 2) | (1 << 3));
    v |= (1 << 0) | (1 << 2) | (1 << 3);
    wr(CNNT_RX_CTRL, v);

    // TX clock: only the 180 degree variant is enabled.
    let mut v = rd(CNNT_TX_CTRL);
    v &= !((1 << 0) | (1 << 2) | (1 << 3));
    v |= 1 << 3;
    wr(CNNT_TX_CTRL, v);
}

/// RGMII TX clock: 125 MHz at 1000M, 25 MHz at 100M, 2.5 MHz at 10M. The
/// divider field holds DIV_NUM, so the real divider is DIV_NUM + 1. The
/// source is the MPLL, whose rate the firmware programs for the PSRAM.
fn set_ref_clock(hz: u32) {
    let div = (mpll_hz() as u32 / hz).clamp(1, 256);
    let mut v = rd(CNNT_EMAC_REF_CTRL);
    v &= !(0x3 | (0xff << 8) | (1 << 2));
    v |= (div - 1) << 8; // source stays MPLL (0)
    v |= 1 << 2; // gate on
    wr(CNNT_EMAC_REF_CTRL, v);
}

/// MPLL = XTAL * (FB + 1) / (REF + 1), from LP_AONCLKRST.
fn mpll_hz() -> u64 {
    const LP_MSPI_DIV: usize = 0x2070_1054;
    let v = rd(LP_MSPI_DIV);
    let fb = ((v >> 3) & 0x1f) as u64 + 1;
    let rf = (v & 0x7) as u64 + 1;
    XTAL_HZ * fb / rf
}

fn mdio_init() {
    io_mux(PIN_MDC, 1);
    io_mux(PIN_MDIO, 1);
    gpio_matrix_out(PIN_MDC, SIG_MDC_OUT);
    gpio_matrix_out(PIN_MDIO, SIG_MDO_OUT);
    gpio_matrix_in(PIN_MDIO, SIG_MDI_IN);
}

fn phy_reset() {
    io_mux(PIN_PHY_RST, 1);
    wr(GPIO_FUNC_OUT_SEL + 4 * PIN_PHY_RST, SIG_GPIO_OUT);
    wr(GPIO_ENABLE_W1TS, 1 << PIN_PHY_RST);
    // YT8531 reset is active low: 10 ms low, then 50 ms before MDIO.
    wr(GPIO_OUT_W1TC, 1 << PIN_PHY_RST);
    axklib::time::busy_wait(Duration::from_millis(10));
    wr(GPIO_OUT_W1TS, 1 << PIN_PHY_RST);
    axklib::time::busy_wait(Duration::from_millis(50));
}

fn mdio_cmd(dev: u32, reg: u32, write: bool) -> u32 {
    (dev << 11) | (reg << 6) | (MDIO_CSRCLK << 2) | ((write as u32) << 1)
}

fn mdio_wait_idle() -> bool {
    for _ in 0..200_000 {
        if rd(GMAC_MII_ADDR) & 1 == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn mdio_read(dev: u32, reg: u32) -> Result<u16, ()> {
    if !mdio_wait_idle() {
        return Err(());
    }
    wr(GMAC_MII_ADDR, mdio_cmd(dev, reg, false) | 1);
    if !mdio_wait_idle() {
        return Err(());
    }
    Ok((rd(GMAC_MII_DATA) & 0xffff) as u16)
}

fn mdio_write(dev: u32, reg: u32, value: u16) -> Result<(), ()> {
    if !mdio_wait_idle() {
        return Err(());
    }
    wr(GMAC_MII_DATA, value as u32);
    wr(GMAC_MII_ADDR, mdio_cmd(dev, reg, true) | 1);
    if !mdio_wait_idle() {
        return Err(());
    }
    Ok(())
}

fn phy_ext_read(dev: u32, ext: u16) -> Result<u16, ()> {
    mdio_write(dev, 0x1e, ext)?;
    mdio_read(dev, 0x1f)
}

fn phy_ext_write(dev: u32, ext: u16, value: u16) -> Result<(), ()> {
    mdio_write(dev, 0x1e, ext)?;
    mdio_write(dev, 0x1f, value)
}

fn find_phy() -> Option<u32> {
    for addr in 0..32u32 {
        let id1 = mdio_read(addr, 2).unwrap_or(0xffff);
        let id2 = mdio_read(addr, 3).unwrap_or(0xffff);
        // The delay and resolved link registers below are specific to YT8531.
        if id1 == 0x4f51 && id2 & 0xfff0 == 0xe910 {
            log(&alloc::format!(
                "[s31-eth] PHY at addr {addr}: id1=0x{id1:04x} id2=0x{id2:04x}\r\n"
            ));
            return Some(addr);
        }
    }
    None
}

/// Match the CoreBoard-1 Linux motorcomm driver's default RGMII-ID timing.
fn yt8531_start(addr: u32) -> Result<(), ()> {
    const CHIP_CONFIG: u16 = 0xa001;
    const RGMII_CONFIG: u16 = 0xa003;
    const EXTRA_RX_DELAY: u16 = 1 << 8;
    const DELAY_MASK: u16 = (0xf << 10) | 0xf;
    const DELAYS: u16 = (13 << 10) | 13;

    let bmcr = mdio_read(addr, 0)?;
    mdio_write(addr, 0, (bmcr | (1 << 12)) & !(1 << 9))?;

    // RX and gigabit TX each need 13 x 150 ps. Disable the additive 1.9 ns
    // RX delay and preserve the separate 10/100 TX field in bits 7:4.
    let chip = phy_ext_read(addr, CHIP_CONFIG)?;
    let rgmii = phy_ext_read(addr, RGMII_CONFIG)?;
    phy_ext_write(addr, CHIP_CONFIG, chip & !EXTRA_RX_DELAY)?;
    phy_ext_write(addr, RGMII_CONFIG, (rgmii & !DELAY_MASK) | DELAYS)?;
    let chip_after = phy_ext_read(addr, CHIP_CONFIG)?;
    let rgmii_after = phy_ext_read(addr, RGMII_CONFIG)?;
    log(&alloc::format!(
        "[s31-eth] YT8531 RGMII-ID A001={chip:04x}->{chip_after:04x} \
         A003={rgmii:04x}->{rgmii_after:04x}\r\n"
    ));
    if chip_after & EXTRA_RX_DELAY != 0 || rgmii_after & DELAY_MASK != DELAYS {
        return Err(());
    }

    mdio_write(addr, 4, 0x01e1)?; // 10/100 full and half
    mdio_write(addr, 9, 0x0200)?; // 1000BASE-T full duplex
    mdio_write(addr, 0, 0x1300) // autoneg enable + restart
}

/// YT8531 PHY-specific status (0x11) reports the negotiated mode.
/// The speed bits in BMSR and extended status are local capabilities.
fn phy_link(addr: u32) -> (bool, u32, bool) {
    const LINK: u16 = 1 << 10;
    const RESOLVED: u16 = 1 << 11;
    const FULL_DUPLEX: u16 = 1 << 13;
    let status = mdio_read(addr, 0x11).unwrap_or(0);
    if status & (LINK | RESOLVED) != (LINK | RESOLVED) {
        return (false, 0, false);
    }
    let speed = match status >> 14 {
        0 => 10,
        1 => 100,
        2 => 1000,
        _ => return (false, 0, false),
    };
    (true, speed, status & FULL_DUPLEX != 0)
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// S31 DWMAC with interrupt-driven receive and transmit.
struct Eth {
    rx_base: usize,
    tx_base: usize,
    rx_ring_paddr: usize,
    tx_ring_paddr: usize,
    rx_buf_paddr: usize,
    rx_buf_vaddr: usize,
    tx_buf_paddr: usize,
    tx_buf_vaddr: usize,
    rx_cur: usize,
    tx_head: usize,
    pub mac: [u8; 6],
    pub speed: u32,
    pub duplex_full: bool,
}

impl Eth {
    /// Powers the MAC up and brings the link and the DMA engine online.
    pub fn new() -> Option<Eth> {
        if !dma::cache_selftest() {
            log::error!("S31 DMA PSRAM cache readback failed");
            return None;
        }
        log::info!("S31 DMA PSRAM cache OK: clean, invalidate, clean-invalidate");
        log("[s31-eth] GMAC 3.70a: clock, RGMII pads and PHY reset\r\n");
        clock_init();
        rgmii_init();
        log(&alloc::format!(
            "[s31-eth] MPLL={} MHz ref_ctrl=0x{:08x}\r\n",
            mpll_hz() / 1_000_000,
            rd(CNNT_EMAC_REF_CTRL)
        ));
        set_ref_clock(125_000_000);
        mdio_init();
        phy_reset();

        let phy_addr = find_phy()?;
        mdio_write(phy_addr, 0, 0x8000).ok()?; // PHY soft reset
        axklib::time::busy_wait(Duration::from_millis(100));
        if yt8531_start(phy_addr).is_err() {
            log("[s31-eth] YT8531 MDIO or delay readback failed\r\n");
            return None;
        }
        log("[s31-eth] autoneg started, waiting for the link...\r\n");

        let mut link = (false, 0u32, false);
        for _ in 0..120 {
            link = phy_link(phy_addr);
            if link.0 {
                break;
            }
            axklib::time::busy_wait(Duration::from_millis(100));
        }
        if !link.0 {
            log(&alloc::format!(
                "[s31-eth] link down (BMSR=0x{:04x}), test the MAC without a cable\r\n",
                mdio_read(phy_addr, 1).unwrap_or(0)
            ));
        } else {
            log(&alloc::format!(
                "[s31-eth] LINK UP: {} Mbps {} duplex\r\n",
                link.1,
                if link.2 { "full" } else { "half" }
            ));
        }

        let mut eth = Eth {
            rx_base: 0,
            tx_base: 0,
            rx_ring_paddr: 0,
            tx_ring_paddr: 0,
            rx_buf_paddr: 0,
            rx_buf_vaddr: 0,
            tx_buf_paddr: 0,
            tx_buf_vaddr: 0,
            rx_cur: 0,
            tx_head: 0,
            mac: MAC_ADDR,
            speed: if link.0 { link.1 } else { 100 },
            duplex_full: !link.0 || link.2,
        };

        // Software reset affects both blocks. Configure everything with the
        // engines stopped, including the negotiated RGMII reference clock.
        Self::reset()?;
        eth.mac_init();
        Self::dma_init()?;
        eth.apply_link();
        if !eth.alloc_rings() {
            log("[s31-eth] out of DMA memory in the SRAM pool\r\n");
            return None;
        }
        if !link.0 {
            eth.start();
            let matched = eth.offline_selftest();
            mask();
            wr(DMA_CONTROL, rd(DMA_CONTROL) & !(DMA_OP_ST | DMA_OP_SR));
            wr(GMAC_CONTROL, rd(GMAC_CONTROL) & !(MAC_RE | MAC_TE));
            let reset = Self::reset().is_some();
            log::info!("S31 offline GMAC loopback: match64={matched}, reset={reset}");
            return None;
        }
        Some(eth)
    }

    // Probe owns the entire MAC here, before an IRQ or queue is published.
    // A local frame proves descriptor and SRAM access, never external link.
    fn offline_selftest(&mut self) -> bool {
        let mut frame = [0u8; 64];
        frame[..6].copy_from_slice(&self.mac);
        frame[6..12].copy_from_slice(&self.mac);
        frame[12..14].copy_from_slice(&0x88b5u16.to_be_bytes());
        for (i, byte) in frame.iter_mut().enumerate().skip(14) {
            *byte = i as u8;
        }
        let ctrl = rd(GMAC_CONTROL);
        wr(GMAC_CONTROL, ctrl | (1 << 12) | MAC_DM);
        let mut received = [0u8; 64];
        let mut matched = false;
        if let Some(slot) = self.start_tx(&frame) {
            for _ in 0..30 {
                axklib::time::busy_wait(Duration::from_millis(1));
                if dget(self.tx_base, slot, 0) & (DES0_OWN | DES0_ES) == 0
                    && self.poll_rx(&mut received) == Some(frame.len())
                    && received == frame
                {
                    matched = true;
                    break;
                }
            }
        }
        wr(GMAC_CONTROL, ctrl);
        matched
    }

    fn alloc_rings(&mut self) -> bool {
        // Reserve the whole DMA layout in one operation. A failed probe
        // must not consume just the descriptors or one of the two queues.
        const RX_OFFSET: usize = (RX_DESCS + TX_DESCS) * DESC_SIZE;
        const TX_OFFSET: usize = RX_OFFSET + RX_DESCS * BUF_SIZE;
        const TOTAL: usize = TX_OFFSET + TX_DESCS * BUF_SIZE;
        let Some(rings) = dma::alloc_coherent(TOTAL, dma::CACHE_LINE_SIZE) else {
            return false;
        };

        self.rx_base = rings.vaddr;
        self.tx_base = rings.vaddr + RX_DESCS * DESC_SIZE;
        self.rx_ring_paddr = rings.paddr;
        self.tx_ring_paddr = rings.paddr + RX_DESCS * DESC_SIZE;
        self.rx_buf_paddr = rings.paddr + RX_OFFSET;
        self.rx_buf_vaddr = rings.vaddr + RX_OFFSET;
        self.tx_buf_paddr = rings.paddr + TX_OFFSET;
        self.tx_buf_vaddr = rings.vaddr + TX_OFFSET;

        log(&alloc::format!(
            "[s31-eth] DMA rings in SRAM: rx=0x{:08x} tx=0x{:08x} size={} KiB\r\n",
            rings.paddr,
            rings.paddr + RX_DESCS * DESC_SIZE,
            rings.size / 1024
        ));
        true
    }

    fn reset() -> Option<()> {
        wr(DMA_BUS_MODE, rd(DMA_BUS_MODE) | DMA_SWR);
        for _ in 0..100 {
            if rd(DMA_BUS_MODE) & DMA_SWR == 0 {
                return Some(());
            }
            axklib::time::busy_wait(Duration::from_millis(1));
        }
        log("[s31-eth] DMA reset timeout\r\n");
        None
    }

    fn mac_init(&self) {
        // Seven-byte preamble, 96-bit IFG, watchdog and jabber timers on.
        // Keep broadcast and station filtering, with RX checksum offload.
        wr(GMAC_INT_MASK, u32::MAX);
        wr(GMAC_CONTROL, MAC_PS | MAC_FES | MAC_DM | MAC_IPC);
        wr(GMAC_FRAME_FILTER, 0);

        // Perfect filter for our station address.
        let [m0, m1, m2, m3, m4, m5] = self.mac;
        wr(GMAC_ADDR0_HIGH, ((m5 as u32) << 8 | m4 as u32) | (1 << 31));
        wr(
            GMAC_ADDR0_LOW,
            (m3 as u32) << 24 | (m2 as u32) << 16 | (m1 as u32) << 8 | m0 as u32,
        );
    }

    fn dma_init() -> Option<()> {
        // Both thresholds are 64 bytes. RX has only 256 bytes of FIFO.
        // Wait for the flush to complete before another operation-mode write.
        wr(DMA_CONTROL, DMA_OP_FTF);
        for _ in 0..200_000 {
            if rd(DMA_CONTROL) & DMA_OP_FTF == 0 {
                wr(DMA_CONTROL, DMA_OP_OSF);
                // Shared 16-beat PBL, no x8 multiplier on the S31 AXI bus.
                wr(DMA_BUS_MODE, DMA_MB | DMA_AAL | (16 << 8) | DMA_ATDS);
                return Some(());
            }
            core::hint::spin_loop();
        }
        log("[s31-eth] TX FIFO flush timeout\r\n");
        None
    }

    fn rx_ring_init(&mut self) {
        for i in 0..RX_DESCS {
            let buf = self.rx_buf_paddr + i * BUF_SIZE;
            let next = self.rx_ring_paddr + ((i + 1) % RX_DESCS) * DESC_SIZE;
            // Chained: RDES3 holds the next descriptor, RDES1 bit 14 marks it.
            dset(self.rx_base, i, 3, next as u32);
            dset(self.rx_base, i, 2, buf as u32);
            dset(self.rx_base, i, 1, BUF_SIZE as u32 | ERDES1_SAC);
            dset(self.rx_base, i, 0, DES0_OWN);
        }
        self.rx_cur = 0;
    }

    fn tx_ring_init(&mut self) {
        for i in 0..TX_DESCS {
            let next = self.tx_ring_paddr + ((i + 1) % TX_DESCS) * DESC_SIZE;
            let buf = self.tx_buf_paddr + i * BUF_SIZE;
            dset(self.tx_base, i, 3, next as u32);
            dset(self.tx_base, i, 2, buf as u32);
            dset(self.tx_base, i, 1, BUF_SIZE as u32);
            dset(self.tx_base, i, 0, TDES0_TCH);
        }
        self.tx_head = 0;
    }

    fn start(&mut self) {
        self.rx_ring_init();
        self.tx_ring_init();
        dma_fence();
        wr(DMA_RCV_BASE_ADDR, self.rx_ring_paddr as u32);
        wr(DMA_TX_BASE_ADDR, self.tx_ring_paddr as u32);
        wr(DMA_RX_WATCHDOG, 0);
        wr(DMA_INTR_ENA, 0); // Arm RX once the local handler is registered.
        wr(DMA_STATUS, u32::MAX);

        // emac_hal_start: starting TX DMA before MAC TE can hang the MAC.
        wr(GMAC_CONTROL, rd(GMAC_CONTROL) | MAC_TE);
        wr(DMA_CONTROL, rd(DMA_CONTROL) | DMA_OP_ST);
        wr(DMA_CONTROL, rd(DMA_CONTROL) | DMA_OP_SR);
        wr(GMAC_CONTROL, rd(GMAC_CONTROL) | MAC_RE);

        log(&alloc::format!(
            "[s31-eth] GMAC=0x{:08x} hw=0x{:08x} bus=0x{:08x} op=0x{:08x} mac=0x{:08x}\r\n",
            rd(GMAC_VERSION),
            rd(DMA_HW_FEATURE),
            rd(DMA_BUS_MODE),
            rd(DMA_CONTROL),
            rd(GMAC_CONTROL)
        ));
    }

    /// Programs the MAC and the TX clock for the negotiated speed.
    fn apply_link(&mut self) {
        let hz = match self.speed {
            1000 => 125_000_000,
            100 => 25_000_000,
            _ => 2_500_000,
        };
        set_ref_clock(hz);

        let mut ctrl = rd(GMAC_CONTROL);
        ctrl &= !(MAC_PS | MAC_FES | MAC_DM);
        if self.speed != 1000 {
            ctrl |= MAC_PS; // MII timing for 10/100
        }
        if self.speed == 100 {
            ctrl |= MAC_FES;
        }
        if self.duplex_full {
            ctrl |= MAC_DM;
        }
        wr(GMAC_CONTROL, ctrl);
        log(&alloc::format!(
            "[s31-eth] speed {} Mb/s: ref_ctrl=0x{:08x} mac_ctrl=0x{:08x}\r\n",
            self.speed,
            rd(CNNT_EMAC_REF_CTRL),
            rd(GMAC_CONTROL)
        ));
    }

    /// Whether the next descriptor is available for a transmission.
    pub fn can_transmit(&self) -> bool {
        dget(self.tx_base, self.tx_head, 0) & DES0_OWN == 0
    }

    /// Whether at least one completed descriptor is ready to drain.
    pub fn can_receive(&self) -> bool {
        dget(self.rx_base, self.rx_cur, 0) & DES0_OWN == 0
    }

    /// Fills the next TX descriptor and rings the doorbell.
    fn start_tx(&mut self, frame: &[u8]) -> Option<usize> {
        if frame.is_empty() || frame.len() > BUF_SIZE {
            return None;
        }
        let i = self.tx_head;
        if !self.can_transmit() {
            return None;
        }
        dma_fence();
        let va = self.tx_buf_vaddr + i * BUF_SIZE;
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), va as *mut u8, frame.len());
        }
        dset(self.tx_base, i, 1, frame.len() as u32);
        let flags = TDES0_FS | TDES0_LS | TDES0_TCH | (1 << 30); // Interrupt on completion
        dma_fence();
        dset(self.tx_base, i, 0, flags | DES0_OWN);
        self.tx_head = (i + 1) % TX_DESCS;
        dma_fence();
        wr(DMA_XMT_POLL_DEMAND, 0);
        Some(i)
    }

    /// Returns one received frame, copying it into `out`.
    pub fn poll_rx(&mut self, out: &mut [u8]) -> Option<usize> {
        let i = self.rx_cur;
        let des0 = dget(self.rx_base, i, 0);
        if des0 & DES0_OWN != 0 {
            return None;
        }
        dma_fence();
        // With automatic stripping disabled the reported length includes FCS.
        let len = ((des0 & DES0_FL_MASK) >> DES0_FL_SHIFT) as usize;
        let ok = des0 & (DES0_ES | DES0_FS | DES0_LS) == (DES0_FS | DES0_LS)
            && (18..=BUF_SIZE).contains(&len)
            && len - 4 <= out.len();
        if ok {
            let va = self.rx_buf_vaddr + i * BUF_SIZE;
            unsafe {
                core::ptr::copy_nonoverlapping(va as *const u8, out.as_mut_ptr(), len - 4);
            }
        }

        // RDES1..3 stay intact, including the link to the next descriptor.
        dma_fence();
        dset(self.rx_base, i, 0, DES0_OWN);
        dma_fence();
        wr(DMA_RCV_POLL_DEMAND, 0);
        self.rx_cur = (i + 1) % RX_DESCS;

        if !ok {
            log(&alloc::format!(
                "[s31-eth] rx error: rdes0=0x{des0:08x} len={len}\r\n"
            ));
            return None;
        }
        Some(len - 4)
    }
}
const TX_DONE: u32 = 1;
const IRQ_ENABLE: u32 = TX_DONE | DMA_RX_COMPLETE | DMA_NORMAL_SUMMARY;
static RX_BYTES: AtomicUsize = AtomicUsize::new(0);
static TX_BYTES: AtomicUsize = AtomicUsize::new(0);
static RX_PACKETS: AtomicUsize = AtomicUsize::new(0);
static TX_PACKETS: AtomicUsize = AtomicUsize::new(0);

/// Read 32-bit counters without blocking the interrupt or queue owner.
/// Packet and byte counts exclude FCS. This sample is not transactional.
pub fn counters() -> [usize; 5] {
    [&RX_PACKETS, &RX_BYTES, &TX_PACKETS, &TX_BYTES, &IRQ_COUNT]
        .map(|counter| counter.load(Ordering::Relaxed))
}

static IRQ_COUNT: AtomicUsize = AtomicUsize::new(0);

fn mask() {
    wr(DMA_INTR_ENA, 0);
    dma_fence();
}

// Called only by the interrupt endpoint and the pinned rearm transaction.
// Do not acknowledge the RX/TX process-state fields as completion events.
fn acknowledge() -> Option<NetIrqSnapshot> {
    let status = rd(DMA_STATUS);
    if status & (TX_DONE | DMA_RX_COMPLETE | DMA_LINE_INTR) == 0 {
        return None;
    }
    mask();
    wr(DMA_STATUS, status & 0x1ffff);
    if status & DMA_LINE_INTR != 0 {
        let _ = rd(GMAC_RGSMIIIS);
    }
    dma_fence();
    let mut snapshot = NetIrqSnapshot::empty();
    if status & DMA_RX_COMPLETE != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::RX);
    }
    if status & TX_DONE != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    if status & DMA_LINE_INTR != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::ERROR);
    }
    Some(snapshot)
}

struct Interrupt;

impl NetHardIrqHandler for Interrupt {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        if let Some(event) = acknowledge() {
            IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
            NetHardIrqResult::Schedule(event)
        } else {
            NetHardIrqResult::Spurious
        }
    }
}

struct Rearm;
impl NetPollIrqControl for Rearm {
    fn quiesce(&mut self) -> Result<(), NetError> {
        mask();
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), NetError> {
        mask();
        wr(DMA_CONTROL, rd(DMA_CONTROL) & !(DMA_OP_ST | DMA_OP_SR));
        wr(GMAC_CONTROL, rd(GMAC_CONTROL) & !(MAC_RE | MAC_TE));
        Eth::reset().ok_or(NetError::DmaShutdownUnconfirmed)
    }
    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        if let Some(event) = acknowledge() {
            return Ok(NetRearmResult::WorkPending(event));
        }
        wr(DMA_INTR_ENA, IRQ_ENABLE);
        dma_fence();
        Ok(match acknowledge() {
            Some(event) => NetRearmResult::WorkPending(event),
            None => NetRearmResult::Idle,
        })
    }
}

type SharedMac = Arc<RawSpinLock<Eth>>;
struct Tx {
    mac: SharedMac,
    outstanding: VecDeque<(usize, DmaBuffer)>,
}

fn queue_config(ring_size: usize) -> QueueConfig {
    QueueConfig {
        dma_mask: u32::MAX as u64,
        align: dma::CACHE_LINE_SIZE,
        buf_size: BUF_SIZE,
        ring_size,
    }
}

impl ITxQueue for Tx {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }
    fn config(&self) -> QueueConfig {
        queue_config(TX_DESCS)
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        let len = buffer.len();
        if len == 0 || len > BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if self.outstanding.len() == TX_DESCS {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        let mut slot = None;
        buffer.read_with_cpu(len, |frame| {
            slot = self.mac.lock_irqsave().start_tx(frame);
        });
        let Some(index) = slot else {
            return Err(SubmitError::new(buffer, NetError::Retry));
        };
        self.outstanding.push_back((index, buffer));
        Ok(())
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        let (i, _) = self.outstanding.front()?;
        let status = dget(self.mac.lock_irqsave().tx_base, *i, 0);
        if status & DES0_OWN != 0 {
            return None;
        }
        dma_fence();
        if status & DES0_ES != 0 {
            log::warn!("S31 TX failed: {status:#x}");
        }
        let (_, buffer) = self.outstanding.pop_front()?;
        if status & DES0_ES == 0 {
            TX_BYTES.fetch_add(buffer.len(), Ordering::Relaxed);
            TX_PACKETS.fetch_add(1, Ordering::Relaxed);
        }
        Some(buffer)
    }
}

struct Rx {
    mac: SharedMac,
    available: VecDeque<DmaBuffer>,
    reported: bool,
}
impl IRxQueue for Rx {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }
    fn config(&self) -> QueueConfig {
        queue_config(RX_DESCS)
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if buffer.capacity() < BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if self.available.len() == RX_DESCS {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        self.available.push_back(buffer);
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        let buffer = self.available.front_mut()?;
        let mut mac = self.mac.lock_irqsave();
        if !mac.can_receive() {
            return None;
        }
        let mut packet_len = 0;
        buffer.write_with_cpu(|out| {
            packet_len = mac.poll_rx(out).unwrap_or(0);
        });
        drop(mac);
        if packet_len > 0 {
            RX_BYTES.fetch_add(packet_len, Ordering::Relaxed);
            RX_PACKETS.fetch_add(1, Ordering::Relaxed);
        }
        if !self.reported && IRQ_COUNT.load(Ordering::Relaxed) > 0 {
            self.reported = true;
            log::info!("S31 GMAC IRQ {IRQ} active, RX {packet_len} bytes");
        }
        Some(RxCompletion {
            buffer: self.available.pop_front()?,
            packet_len,
        })
    }
}

impl DriverGeneric for Eth {
    fn name(&self) -> &str {
        DEVICE
    }
}
impl NetDevice for Eth {
    fn into_parts(mut self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        self.start();
        let mac = Arc::new(RawSpinLock::new(*self));
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new(DEVICE, MAC_ADDR),
            control: Box::new(FixedNetControl::new(MAC_ADDR)),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: NetPollGroupId::new(0),
                queues: NetQueuePairParts {
                    tx: Box::new(Tx {
                        mac: mac.clone(),
                        outstanding: VecDeque::with_capacity(TX_DESCS),
                    }),
                    rx: Box::new(Rx {
                        mac,
                        available: VecDeque::with_capacity(RX_DESCS),
                        reported: false,
                    }),
                },
                irq_control: Box::new(Rearm),
                owner_startup: None,
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    NetIrqSourceId::new(0),
                    Box::new(Interrupt),
                )],
            }],
        })
    }
}

crate::model_register!(
    name: "ESP32-S31 GMAC",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Static {on_probe: probe_gmac}],
);

fn probe_gmac(dev: rdrive::PlatformDevice) -> Result<(), OnProbeError> {
    // someboot assigns one linear alias to the S31 device windows. Verify
    // every window before relying on this address translation in fast paths.
    let base = crate::mmio::iomap(EMAC_BASE, 0x4000)?.as_ptr() as usize;
    let offset = base.checked_sub(EMAC_BASE).ok_or(OnProbeError::NotMatch)?;
    for addr in [
        CNNT_BASE,
        HP_SYS_CLKRST,
        IO_MUX_BASE,
        GPIO_BASE,
        0x2058_8000,
        0x2070_1000,
    ] {
        if crate::mmio::iomap(addr, 0x1000)?.as_ptr() as usize != addr + offset {
            return Err(OnProbeError::NotMatch);
        }
    }
    IO_OFFSET.store(offset, Ordering::Relaxed);
    let Some(eth) = Eth::new() else {
        log::warn!("S31 GMAC unavailable; continuing without eth0");
        return Err(OnProbeError::NotMatch);
    };
    let binding = BindingInfo::with_irq_id(Some(IrqId::new(IrqDomainId(u16::MAX), HwIrq(IRQ))));
    // The queue pool is CPU staging only. No PSRAM address from this pool
    // can reach a hardware descriptor, so CPU copies need no DMA cache ops.
    let staging = axklib::dma::device(dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        dma_api::DmaCoherency::Coherent,
        dma_api::DmaConstraints::new(u32::MAX as u64),
    ));
    dev.register_net_with_info(DEVICE, eth, staging, binding)
}
