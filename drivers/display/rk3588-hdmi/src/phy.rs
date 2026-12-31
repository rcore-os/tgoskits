//! Samsung HDPTX0, 24 MHz reference, ROPLL at 1.485 Gbit/s per TMDS lane.
//! Tuning values follow the RK3588 HDPTX 1485000 kHz TMDS profile.
//! HDPTX register numbers index 32-bit words containing eight-bit data.

use super::{Error, Port, masked, update};

const INIT: u32 = 1 << 11;
const COMMON: u32 = 1 << 12;
const LANES: u32 = 1 << 13;
const BIAS: u32 = (1 << 5) | (1 << 6);
const PLL: u32 = 1 << 7;
const CLOCK_READY: u32 = 1 << 2;
const LOCKED: u32 = (1 << 1) | (1 << 3);

impl Port<'_> {
    fn tune(&self, index: usize, values: &[u8]) {
        for (i, &value) in values.iter().enumerate() {
            self.phy.write((index + i) * 4, u32::from(value));
        }
    }

    pub(super) fn phy_status(&self) -> u32 {
        self.phy_grf.read(0x80)
    }

    fn wait_phy(&self, bits: u32, interval: u32) -> Result<(), Error> {
        for _ in 0..50 {
            if self.phy_status() & bits == bits {
                return Ok(());
            }
            (self.delay_us)(interval);
        }
        Err(Error::PhyTimeout {
            expected: bits,
            status: self.phy_status(),
        })
    }

    pub(super) fn hold_phy(&self) {
        masked(
            self.pmu_cru,
            0xa0c,
            LANES | COMMON | INIT,
            LANES | COMMON | INIT,
        );
        masked(self.phy_grf, 0, PLL | BIAS, 0);
    }

    pub(super) fn clock(&self) -> Result<(), Error> {
        // Reset this PHY's APB before touching its common registers.
        let pulse = |bit| {
            masked(self.cru, 0xb20, bit, bit);
            (self.delay_us)(20);
            masked(self.cru, 0xb20, bit, 0);
        };
        pulse(1 << 5);
        self.hold_phy();
        pulse(1 << 12);

        // Common bias, charge pump and loop filter. Skip reserved addresses.
        self.tune(
            0x08,
            &[
                0x00, 0x0c, 0x83, 0x06, 0x20, 0xb8, 0x0f, 0x0f, 0x04, 0x01, 0x26, 0x22, 0x24, 0x77,
                0x08, 0x20, 0x04, 0x48, 0x01, 0x00, 0x01, 0x64, 0x14, 0x00, 0x00, 0x00, 0x11, 0x00,
                0x00, 0x53, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x20, 0x30,
                0x0b, 0x23, 0x00, 0x00,
            ],
        );
        self.tune(
            0x38,
            &[
                0, 0, 0, 0, 0x80, 0x40, 0x0c, 0x83, 0x06, 0x20, 0x78, 0, 0x46, 0x24, 0xff, 0, 0x44,
                0xfa, 8, 0, 1, 0x64, 0x34, 0, 0,
            ],
        );
        // MDIV and AFC = 123, PDIV = REFDIV = 1, SDIV = 4, SDM = +3/4.
        self.tune(0x51, &[123]);
        self.tune(0x55, &[123]);
        self.tune(0x59, &[0x11, 0x30]);
        self.tune(0x5c, &[0x25, 0x0c, 0x4f, 1]);
        update(self.phy, 0x64 * 4, 8, 0);
        self.tune(0x65, &[3]);
        self.tune(0x60, &[4]);
        update(self.phy, 0x69 * 4, 7, 5);
        self.tune(0x6c, &[5]);
        self.tune(0x70, &[16]);
        self.tune(0x6b, &[4]);
        self.tune(0x73, &[0x30, 4, 0x20, 0x30, 8, 0x0c, 0]);
        self.tune(0x7b, &[0, 0, 0, 0, 0, 0, 1, 4, 0x24, 0x20, 3, 0x31, 4]);
        self.tune(0x89, &[0, 0x55, 0x25, 0x2c, 0x22, 0x14, 0x20, 0, 0, 0, 0]);
        self.tune(0x95, &[0]);
        self.tune(0x97, &[2]);
        self.tune(0x99, &[4, 0x11, 0]);

        masked(self.phy_grf, 0, BIAS, BIAS);
        (self.delay_us)(10);
        masked(self.pmu_cru, 0xa0c, INIT, 0);
        (self.delay_us)(10);
        masked(self.phy_grf, 0, PLL, PLL);
        (self.delay_us)(10);
        masked(self.pmu_cru, 0xa0c, COMMON, 0);
        self.wait_phy(CLOCK_READY, 20)
    }

    pub(super) fn lanes(&self) -> Result<(), Error> {
        self.tune(0x114, &[0; 4]);
        // 1:10 TMDS clock pattern, three data lanes and one clock lane.
        self.tune(0x200, &[6, 7, 0xc1, 0xf0, 0x7c, 0x1f, 7, 15]);
        for lane in 0..4 {
            let base = 0x300 + (lane << 8);
            self.tune(base + 3, &[0x0c]);
            self.tune(base + 7, &[0x20]);
            self.tune(base + 10, &[0x17, 0x77, 0x77, 0x77, 0x38]);
            self.tune(base + 16, &[3, 15, 0]);
            self.tune(base + 22, &[2]);
            self.tune(base + 27, &[1]);
            self.tune(base + 30, &[if lane == 3 { 8 } else { 0 }, 0x15, 0xa0]);
        }
        for lane in 0..4 {
            let base = 0x300 + (lane << 8);
            self.tune(base + 3, &[0x2f]);
            self.tune(base + 5, &[3, 0x1c]);
        }
        masked(self.pmu_cru, 0xa0c, LANES, 0);
        masked(self.phy_grf, 0, BIAS, BIAS);
        self.wait_phy(LOCKED | CLOCK_READY, 100)
    }
}
