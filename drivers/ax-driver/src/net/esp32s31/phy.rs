//! YT8531 PHY management over the DWMAC MDIO interface.

use core::time::Duration;

use log::{debug, info};

use super::{
    DEVICE_NAME,
    soc::{GMAC_MII_ADDR, GMAC_MII_DATA, Regs},
};

const MDIO_CSRCLK: u32 = 5;

const SIG_GPIO_OUT: u32 = 256;
const SIG_MDC_OUT: u32 = 108;
const SIG_MDO_OUT: u32 = 109;
const SIG_MDI_IN: u32 = 107;

const PIN_MDC: usize = 5;
const PIN_MDIO: usize = 6;
const PIN_PHY_RST: usize = 7;

impl Regs {
    pub(super) fn mdio_init(&self) {
        self.io_mux(PIN_MDC, 1);
        self.io_mux(PIN_MDIO, 1);
        self.gpio_matrix_out(PIN_MDC, SIG_MDC_OUT);
        self.gpio_matrix_out(PIN_MDIO, SIG_MDO_OUT);
        self.gpio_matrix_in(PIN_MDIO, SIG_MDI_IN);
    }

    pub(super) fn phy_reset(&self) {
        self.io_mux(PIN_PHY_RST, 1);
        self.gpio_matrix_out(PIN_PHY_RST, SIG_GPIO_OUT);
        // YT8531 reset is active low: 10 ms low, then 50 ms before MDIO.
        self.set_gpio(PIN_PHY_RST, false);
        axklib::time::busy_wait(Duration::from_millis(10));
        self.set_gpio(PIN_PHY_RST, true);
        axklib::time::busy_wait(Duration::from_millis(50));
    }

    fn mdio_cmd(dev: u32, reg: u32, write: bool) -> u32 {
        (dev << 11) | (reg << 6) | (MDIO_CSRCLK << 2) | ((write as u32) << 1)
    }

    fn mdio_wait_idle(&self) -> bool {
        for _ in 0..200_000 {
            if self.read(GMAC_MII_ADDR) & 1 == 0 {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    pub(super) fn mdio_read(&self, dev: u32, reg: u32) -> Result<u16, ()> {
        if !self.mdio_wait_idle() {
            return Err(());
        }
        self.write(GMAC_MII_ADDR, Self::mdio_cmd(dev, reg, false) | 1);
        if !self.mdio_wait_idle() {
            return Err(());
        }
        Ok((self.read(GMAC_MII_DATA) & 0xffff) as u16)
    }

    pub(super) fn mdio_write(&self, dev: u32, reg: u32, value: u16) -> Result<(), ()> {
        if !self.mdio_wait_idle() {
            return Err(());
        }
        self.write(GMAC_MII_DATA, value as u32);
        self.write(GMAC_MII_ADDR, Self::mdio_cmd(dev, reg, true) | 1);
        if !self.mdio_wait_idle() {
            return Err(());
        }
        Ok(())
    }

    fn phy_ext_read(&self, dev: u32, ext: u16) -> Result<u16, ()> {
        self.mdio_write(dev, 0x1e, ext)?;
        self.mdio_read(dev, 0x1f)
    }

    fn phy_ext_write(&self, dev: u32, ext: u16, value: u16) -> Result<(), ()> {
        self.mdio_write(dev, 0x1e, ext)?;
        self.mdio_write(dev, 0x1f, value)
    }

    pub(super) fn find_phy(&self) -> Option<u32> {
        for addr in 0..32u32 {
            let id1 = self.mdio_read(addr, 2).unwrap_or(0xffff);
            let id2 = self.mdio_read(addr, 3).unwrap_or(0xffff);
            if id1 == 0x4f51 && id2 & 0xfff0 == 0xe910 {
                info!(
                    "{DEVICE_NAME}: YT8531 PHY at MDIO address {addr} (id {id1:#06x}:{id2:#06x})"
                );
                return Some(addr);
            }
        }
        None
    }

    pub(super) fn yt8531_start(&self, addr: u32) -> Result<(), ()> {
        const CHIP_CONFIG: u16 = 0xa001;
        const RGMII_CONFIG: u16 = 0xa003;
        const EXTRA_RX_DELAY: u16 = 1 << 8;
        const DELAY_MASK: u16 = (0xf << 10) | 0xf;
        const DELAYS: u16 = (13 << 10) | 13;

        let bmcr = self.mdio_read(addr, 0)?;
        self.mdio_write(addr, 0, (bmcr | (1 << 12)) & !(1 << 9))?;

        // RX and gigabit TX each need 13 x 150 ps. Disable the additive
        // 1.9 ns RX delay and preserve the 10/100 TX field in bits 7:4.
        let chip = self.phy_ext_read(addr, CHIP_CONFIG)?;
        let rgmii = self.phy_ext_read(addr, RGMII_CONFIG)?;
        self.phy_ext_write(addr, CHIP_CONFIG, chip & !EXTRA_RX_DELAY)?;
        self.phy_ext_write(addr, RGMII_CONFIG, (rgmii & !DELAY_MASK) | DELAYS)?;
        let chip_after = self.phy_ext_read(addr, CHIP_CONFIG)?;
        let rgmii_after = self.phy_ext_read(addr, RGMII_CONFIG)?;
        debug!(
            "{DEVICE_NAME}: YT8531 A001={chip:#06x}->{chip_after:#06x} \
             A003={rgmii:#06x}->{rgmii_after:#06x}"
        );
        if chip_after & EXTRA_RX_DELAY != 0 || rgmii_after & DELAY_MASK != DELAYS {
            return Err(());
        }

        self.mdio_write(addr, 4, 0x01e1)?; // 10/100 full and half
        self.mdio_write(addr, 9, 0x0200)?; // 1000BASE-T full duplex
        self.mdio_write(addr, 0, 0x1300) // autoneg enable + restart
    }

    pub(super) fn phy_link(&self, addr: u32) -> (bool, u32, bool) {
        const LINK: u16 = 1 << 10;
        const RESOLVED: u16 = 1 << 11;
        const FULL_DUPLEX: u16 = 1 << 13;
        let status = self.mdio_read(addr, 0x11).unwrap_or(0);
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
}
