//! VOP2 VP0 and Esmart0. Never reset the shared VOP or latch another port.

use mmio_api::MmioRaw;

use super::{Error, Port, masked, update};

const CFG_DONE: u32 = (1 << 16) | (1 << 15) | 1;
const HDMI0: u32 = 1 << 3;
pub(super) const FRAME_START: u32 = 1;
pub(super) const UNDERRUN: u32 = 1 << 4;
const H_ACTIVE: u32 = (192 << 16) | 2112;
const V_ACTIVE: u32 = (41 << 16) | 1121;
const EXTENT: u32 = (1079 << 16) | 1919;

// All four ports share the IRQ layout. Observe only the two masked bits
// owned by this port. A cleared CFG_DONE alone does not retire the old base.
pub(super) fn wait_frames(vop: &MmioRaw, vp: usize, delay_us: fn(u32)) -> Result<(), Error> {
    let irq = 0xa0 + vp * 16;
    let mask = FRAME_START | UNDERRUN;
    if vop.read::<u32>(irq) & mask != 0 {
        return Err(Error::NotLatched);
    }
    for _ in 0..2 {
        masked(vop, irq + 4, mask, mask);
        let mut status = 0;
        for _ in 0..500 {
            delay_us(100);
            status = vop.read::<u32>(irq + 12);
            if status & mask != 0 {
                break;
            }
        }
        if status & mask != FRAME_START {
            return Err(Error::Frame(status));
        }
    }
    Ok(())
}

impl Port<'_> {
    pub(super) fn idle_vp(&self) -> Result<(), Error> {
        let ports = self.vop.read::<u32>(0x608);
        let layers = self.vop.read::<u32>(0x604);
        let interfaces = self.vop.read::<u32>(0x28);
        // The two lowest mixers must already be assigned to VP0. Esmart0
        // is its second layer. Refuse to reroute or reset any live display.
        if ports & 0x0300_000f != 1
            || layers & 0xff != 0x20
            || interfaces & (HDMI0 | (1 << 2)) != 0
            || self.vop.read::<u32>(0x1810) & 1 != 0
            || self.vop.read::<u32>(0xa0) != 0
        {
            return Err(Error::RouteBusy {
                ports,
                layers,
                interfaces,
            });
        }
        Ok(())
    }

    pub(super) fn source(&self, bus: u32) {
        // CLKSEL_CON112, dclk_vp0 from the HDPTX0 pixel PLL. Preserve VP3.
        masked(self.cru, 0x4c0, 3 << 7, 1 << 7);
        masked(self.cru, 0x8d0, 1 << 13, 0);
        let v = self.vop;
        update(v, 0x28, HDMI0 | (3 << 16), HDMI0);
        update(v, 0x2c, 15 << 16, 6 << 16);
        masked(self.vop_grf, 8, 2, 2);
        masked(self.vo1, 0, 3 << 5, 0);
        update(v, 0x600, 1, 0);
        update(v, 0xc0c, 0xf, 2);
        // VP0 has 54 pixels of pipeline delay, minus two per later mixer.
        let delay = 54u32 - 2 * (7 - 1);
        update(v, 0x6e0, 0xff00_0000, delay << 24);
        for (reg, value) in [
            (0xc2c, 0),
            (0xc30, ((delay + 960 - 1) << 16) | 44),
            (0xc34, H_ACTIVE),
            (0xc38, V_ACTIVE),
            (0xc3c, 0x1000_1000),
            (0xc40, 0),
            (0xc48, (2200 << 16) | 44),
            (0xc4c, H_ACTIVE),
            (0xc50, (1125 << 16) | 5),
            (0xc54, V_ACTIVE),
            (0x70, 1121),
            // XRGB8888, AXI IDs 10 and 11, no scaling or color conversion.
            (0x1800, 0),
            (0x1804, 0xb0a0),
            (0x1814, bus),
            (0x181c, 1920),
            (0x1820, EXTENT),
            (0x1824, EXTENT),
            (0x1828, 0),
            (0x1830, 0),
            (0x1834, 0x1000_1000),
            (0x1810, 1),
        ] {
            v.write(reg, value);
        }
        update(v, 0x1808, 2, 0);
        v.write(0xc00, 15u32);
        v.write(0, CFG_DONE);
    }

    pub(super) fn stop(&self) {
        self.tx.write(0xaa8, 0u32);
        self.vop.write(0x1810, 0u32);
        update(self.vop, 0x28, HDMI0, 0);
        update(self.vop, 0xc00, 1 << 31, 1 << 31);
        self.vop.write(0, CFG_DONE);
        (self.delay_us)(20_000);
        masked(self.vop_grf, 8, 2, 0);
    }

    pub(super) fn check_frames(&self, bus: u32) -> Result<(), Error> {
        wait_frames(self.vop, 0, self.delay_us)?;
        if self.vop.read::<u32>(0) & 1 != 0
            || self.vop.read::<u32>(0x1814) != bus
            || self.vop.read::<u32>(0x1810) & 1 == 0
            || self.vop.read::<u32>(0xc4c) != H_ACTIVE
            || self.vop.read::<u32>(0xc54) != V_ACTIVE
        {
            return Err(Error::NotLatched);
        }
        Ok(())
    }
}
