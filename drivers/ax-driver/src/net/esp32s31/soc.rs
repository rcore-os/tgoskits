//! ESP32-S31 GMAC peripheral register map, pin muxing, clocking, and eFuse MAC.

use alloc::{format, string::String};
use core::ptr::NonNull;

use crate::mmio::iomap;

/// Peripheral apertures used by the GMAC bring-up sequence.
pub(super) const EMAC_BASE: usize = 0x2035_0000;
const CNNT_BASE: usize = 0x2035_9000;
const HP_CLKRST_BASE: usize = 0x2058_7000;
const IO_MUX_BASE: usize = 0x2058_2000;
const GPIO_BASE: usize = 0x2058_3000;
const CNNT_IO_MUX_CTRL_BASE: usize = 0x2058_83F4;
const LP_CLKRST_BASE: usize = 0x2070_1000;
const EFUSE_BASE: usize = 0x2071_5000;

// EMAC register offsets.
pub(super) const GMAC_CONTROL: usize = 0x0000;
pub(super) const GMAC_FRAME_FILTER: usize = 0x0004;
pub(super) const GMAC_MII_ADDR: usize = 0x0010;
pub(super) const GMAC_MII_DATA: usize = 0x0014;
pub(super) const GMAC_ADDR0_HIGH: usize = 0x0040;
pub(super) const GMAC_ADDR0_LOW: usize = 0x0044;
pub(super) const GMAC_RGSMIIIS: usize = 0x00D8;
pub(super) const GMAC_VERSION: usize = 0x0020;

pub(super) const DMA_BUS_MODE: usize = 0x1000;
pub(super) const DMA_XMT_POLL_DEMAND: usize = 0x1004;
pub(super) const DMA_RCV_POLL_DEMAND: usize = 0x1008;
pub(super) const DMA_RCV_BASE_ADDR: usize = 0x100C;
pub(super) const DMA_TX_BASE_ADDR: usize = 0x1010;
pub(super) const DMA_STATUS: usize = 0x1014;
pub(super) const DMA_CONTROL: usize = 0x1018;
pub(super) const DMA_INTR_ENA: usize = 0x101C;
pub(super) const DMA_RX_WATCHDOG: usize = 0x1024;
pub(super) const DMA_AXI_BUS_MODE: usize = 0x1028;
pub(super) const DMA_HW_FEATURE: usize = 0x1058;

// CNNT syscon registers.
const CNNT_HP_EMAC_CTRL: usize = 0x3C;
pub(super) const CNNT_EMAC_REF_CTRL: usize = 0x40;
const CNNT_RMII_PAD_CTRL: usize = 0x44;
const CNNT_RMII_CTRL: usize = 0x48;
const CNNT_RX_CTRL: usize = 0x4C;
const CNNT_TX_CTRL: usize = 0x50;
const CNNT_GMAC_CTRL0: usize = 0x60;

const HP_SYS_EMAC_CTRL0: usize = 0xC8;
const LP_MSPI_DIV: usize = 0x54;

const GPIO_FUNC_OUT_SEL: usize = 0xAF4;
const GPIO_FUNC_IN_SEL: usize = 0x2F4;
const GPIO_ENABLE_W1TS: usize = 0x38;
const GPIO_OUT_W1TS: usize = 0x08;
const GPIO_OUT_W1TC: usize = 0x0C;

const CNNT_IO_MUX_CTRL: usize = 0x0;

const XTAL_HZ: u64 = 40_000_000;

pub(super) const MAC_RE: u32 = 1 << 2;
pub(super) const MAC_TE: u32 = 1 << 3;
pub(super) const MAC_IPC: u32 = 1 << 10;
pub(super) const MAC_DM: u32 = 1 << 11;
pub(super) const MAC_FES: u32 = 1 << 14;
pub(super) const MAC_PS: u32 = 1 << 15;

pub(super) const DMA_SWR: u32 = 1 << 0;
pub(super) const DMA_ATDS: u32 = 1 << 7;
pub(super) const DMA_MB: u32 = 1 << 26;
pub(super) const DMA_AAL: u32 = 1 << 25;

pub(super) const DMA_OP_ST: u32 = 1 << 13;
pub(super) const DMA_OP_SR: u32 = 1 << 1;
pub(super) const DMA_OP_OSF: u32 = 1 << 2;
pub(super) const DMA_OP_FTF: u32 = 1 << 20;

const IN_SEL_MATRIX: u32 = 0x200;

// CoreBoard-1 RGMII pins: (GPIO, GPIO-matrix input signal).
const RGMII_INPUTS: [(usize, u32); 6] = [
    (14, 184), // RX_CLK
    (15, 178), // RX_CTL / RXDV
    (19, 179), // RXD0
    (18, 180), // RXD1
    (17, 181), // RXD2
    (16, 182), // RXD3
];
// RGMII transmit pins driven through IO_MUX function 2.
const RGMII_OUTPUTS: [usize; 6] = [13, 12, 8, 9, 10, 11];

const EFUSE_MAC_OFFSET: usize = 0x50;
/// eFuse address index 3 selects the Ethernet MAC.
const EFUSE_MAC_INDEX: u8 = 3;

/// Immutable peripheral mappings. Every register access is externally
/// serialized by the spin lock that owns [`GmacState`](super::GmacState).
pub(super) struct Regs {
    emac: NonNull<u8>,
    cnnt: NonNull<u8>,
    clkrst: NonNull<u8>,
    iomux: NonNull<u8>,
    gpio: NonNull<u8>,
    cnnt_mux: NonNull<u8>,
    lp_clkrst: NonNull<u8>,
    efuse: NonNull<u8>,
}

// SAFETY: mappings are immutable for the driver lifetime and register access
// is serialized by the owning state lock.
unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

impl Regs {
    pub(super) fn map() -> Result<Self, String> {
        fn map_region(name: &str, address: usize, size: usize) -> Result<NonNull<u8>, String> {
            iomap(address, size)
                .map_err(|err| format!("failed to map ESP32-S31 {name} at {address:#x}: {err:?}"))
        }
        Ok(Self {
            emac: map_region("GMAC", EMAC_BASE, 0x1100)?,
            cnnt: map_region("CNNT syscon", CNNT_BASE, 0x1000)?,
            clkrst: map_region("HP clock/reset", HP_CLKRST_BASE, 0x1000)?,
            iomux: map_region("IO_MUX", IO_MUX_BASE, 0x1000)?,
            gpio: map_region("GPIO", GPIO_BASE, 0x1000)?,
            cnnt_mux: map_region("CNNT IO_MUX", CNNT_IO_MUX_CTRL_BASE, 4)?,
            lp_clkrst: map_region("LP clock/reset", LP_CLKRST_BASE, 0x1000)?,
            efuse: map_region("eFuse", EFUSE_BASE, 0x1000)?,
        })
    }

    #[inline]
    fn read_at(base: NonNull<u8>, offset: usize) -> u32 {
        // SAFETY: every base is a mapped peripheral page and every offset is
        // a documented 32-bit register within it.
        unsafe { core::ptr::read_volatile(base.as_ptr().add(offset).cast::<u32>()) }
    }

    #[inline]
    fn write_at(base: NonNull<u8>, offset: usize, value: u32) {
        // SAFETY: see `read_at`.
        unsafe { core::ptr::write_volatile(base.as_ptr().add(offset).cast::<u32>(), value) }
    }

    pub(super) fn read(&self, offset: usize) -> u32 {
        Self::read_at(self.emac, offset)
    }

    pub(super) fn write(&self, offset: usize, value: u32) {
        Self::write_at(self.emac, offset, value);
    }

    pub(super) fn update(&self, offset: usize, f: impl FnOnce(u32) -> u32) {
        let value = self.read(offset);
        self.write(offset, f(value));
    }

    pub(super) fn read_cnnt(&self, offset: usize) -> u32 {
        Self::read_at(self.cnnt, offset)
    }

    fn write_cnnt(&self, offset: usize, value: u32) {
        Self::write_at(self.cnnt, offset, value);
    }

    fn update_cnnt(&self, offset: usize, f: impl FnOnce(u32) -> u32) {
        let value = self.read_cnnt(offset);
        self.write_cnnt(offset, f(value));
    }

    pub(super) fn io_mux(&self, pin: usize, func: u32) {
        let offset = pin * 4;
        let addr = self.iomux.as_ptr().wrapping_add(offset); // within page (pin <= 19)
        debug_assert!(offset < 0x1000);
        // SAFETY: IO_MUX pins are within the mapped page.
        let mut value = unsafe { core::ptr::read_volatile(addr.cast::<u32>()) };
        value = (value & !(0x7 << 12)) | (func << 12);
        value = (value & !(0x3 << 10)) | (2 << 10);
        // Keep the input buffer enabled on every RGMII pad; the CNNT pads
        // feed the MAC clock and data back through it.
        value |= 1 << 9;
        // SAFETY: see above.
        unsafe { core::ptr::write_volatile(addr.cast::<u32>(), value) };
    }

    pub(super) fn gpio_matrix_out(&self, pin: usize, signal: u32) {
        Self::write_at(self.gpio, GPIO_FUNC_OUT_SEL + 4 * pin, signal);
        Self::write_at(self.gpio, GPIO_ENABLE_W1TS, 1 << pin);
    }

    pub(super) fn gpio_matrix_in(&self, pin: usize, signal: u32) {
        Self::write_at(
            self.gpio,
            GPIO_FUNC_IN_SEL + 4 * signal as usize,
            IN_SEL_MATRIX | pin as u32,
        );
    }

    pub(super) fn set_gpio(&self, pin: usize, high: bool) {
        let offset = if high { GPIO_OUT_W1TS } else { GPIO_OUT_W1TC };
        Self::write_at(self.gpio, offset, 1 << pin);
    }

    pub(super) fn mpll_hz(&self) -> u64 {
        let value = Self::read_at(self.lp_clkrst, LP_MSPI_DIV);
        let fb = ((value >> 3) & 0x1f) as u64 + 1;
        let rf = (value & 0x7) as u64 + 1;
        XTAL_HZ * fb / rf
    }

    pub(super) fn clock_init(&self) {
        let value = Self::read_at(self.clkrst, HP_SYS_EMAC_CTRL0);
        Self::write_at(self.clkrst, HP_SYS_EMAC_CTRL0, value | 1);

        // Hold the GMAC in reset briefly, then release it.
        let value = self.read_cnnt(CNNT_HP_EMAC_CTRL);
        self.write_cnnt(CNNT_HP_EMAC_CTRL, value | (1 << 1));
        for _ in 0..10_000 {
            core::hint::spin_loop();
        }
        self.write_cnnt(CNNT_HP_EMAC_CTRL, value & !(1 << 1));
    }

    pub(super) fn rgmii_init(&self) {
        // Select the GMAC pad group on CNNT.
        let value = Self::read_at(self.cnnt_mux, CNNT_IO_MUX_CTRL);
        Self::write_at(self.cnnt_mux, CNNT_IO_MUX_CTRL, value | (1 << 1));

        for (pin, signal) in RGMII_INPUTS {
            self.io_mux(pin, 2);
            self.gpio_matrix_in(pin, signal);
        }
        for pin in RGMII_OUTPUTS {
            self.io_mux(pin, 2);
        }

        // Interface mode: RGMII.
        self.update_cnnt(CNNT_GMAC_CTRL0, |v| (v & !(0x7 << 2)) | (1 << 2));

        // No RMII pad clocks; the RMII clock pad drives the PHY reference.
        self.update_cnnt(CNNT_RMII_PAD_CTRL, |v| v & !((1 << 1) | (1 << 2)));
        self.update_cnnt(CNNT_RMII_CTRL, |v| {
            (v & !((1 << 0) | (1 << 1) | (1 << 2))) | (1 << 2)
        });

        // RX clock from RX_CLK pad, 180 degrees for RGMII setup margin.
        self.update_cnnt(CNNT_RX_CTRL, |v| {
            v & !((1 << 0) | (1 << 1) | (1 << 2) | (1 << 3)) | (1 << 0) | (1 << 2) | (1 << 3)
        });

        // TX clock: only the 180 degree variant is enabled.
        self.update_cnnt(CNNT_TX_CTRL, |v| {
            (v & !((1 << 0) | (1 << 2) | (1 << 3))) | (1 << 3)
        });
    }

    pub(super) fn set_ref_clock(&self, hz: u32) {
        let mpll = self.mpll_hz() as u32;
        let div = (mpll / hz).clamp(1, 256);
        self.update_cnnt(CNNT_EMAC_REF_CTRL, |v| {
            let mut value = v & !(0x3 | (0xff << 8) | (1 << 2));
            value |= (div - 1) << 8;
            value |= 1 << 2; // gate on, source stays MPLL
            value
        });
    }

    pub(super) fn read_mac_from_efuse(&self) -> Option<[u8; 6]> {
        let mut raw = [0u8; 6];
        for (index, byte) in raw.iter_mut().enumerate() {
            let address = EFUSE_MAC_OFFSET + index;
            let word = Self::read_at(self.efuse, address & !3);
            *byte = (word >> (8 * (address & 3))) as u8;
        }
        derive_mac(raw, EFUSE_MAC_INDEX)
    }
}

/// Applies the Linux eFuse MAC post-processing for a MAC address index.
fn derive_mac(mut raw: [u8; 6], index: u8) -> Option<[u8; 6]> {
    if raw == [0; 6] || raw == [0xff; 6] {
        return None;
    }
    // The eFuse stores the MAC bytes in reverse order.
    raw.reverse();
    // Each interface consumes two entries; index 3 advances by one entry.
    raw[5] = raw[5].wrapping_add(index / 2);
    if index & 1 != 0 {
        let universal = raw[0];
        raw[0] |= 0x02;
        if raw[0] == universal {
            raw[0] ^= 0x04;
        }
    }
    valid_mac(raw).then_some(raw)
}

pub(super) fn valid_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac != [0xff; 6] && mac[0] & 0x01 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn efuse_mac_index_three_advances_one_entry_and_sets_local_bit() {
        let raw = [0x11, 0x22, 0x33, 0x44, 0x55, 0x64];
        assert_eq!(
            derive_mac(raw, 3),
            Some([0x66, 0x55, 0x44, 0x33, 0x22, 0x12])
        );
    }

    #[test]
    fn efuse_mac_index_three_wraps_last_byte_and_distinguishes_local_address() {
        let wrap = [0xff, 0x22, 0x33, 0x44, 0x55, 0x64];
        assert_eq!(
            derive_mac(wrap, 3),
            Some([0x66, 0x55, 0x44, 0x33, 0x22, 0x00])
        );

        let local = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        assert_eq!(
            derive_mac(local, 3),
            Some([0x62, 0x55, 0x44, 0x33, 0x22, 0x12])
        );
    }
}
