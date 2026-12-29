use crate::{
    ClockError, ClockResult, Mmio, ResetRockchip, RstId,
    clock::{ClkId, ClockOp, ResetOp},
    variants::MHZ,
};

mod assignment;

const OSC_HZ: u64 = 24 * MHZ;

const CLKSEL_CON_OFFSET: u32 = 0x0100;
const CLKGATE_CON_OFFSET: u32 = 0x0300;
const SOFTRST_CON_OFFSET: u32 = 0x0400;
const EMMC_CON_OFFSET: u32 = 0x0598;

const CCLK_EMMC: ClkId = ClkId::new(0x7c);
const BCLK_EMMC: ClkId = ClkId::new(0x7b);
const ACLK_EMMC: ClkId = ClkId::new(0x79);
const HCLK_EMMC: ClkId = ClkId::new(0x7a);
const TCLK_EMMC: ClkId = ClkId::new(0x7d);
const HCLK_SDMMC0: ClkId = ClkId::new(0xb0);
const CLK_SDMMC0: ClkId = ClkId::new(0xb1);
const HCLK_SDMMC1: ClkId = ClkId::new(0xb2);
const CLK_SDMMC1: ClkId = ClkId::new(0xb3);
const HCLK_SDMMC2: ClkId = ClkId::new(0xc1);
const CLK_SDMMC2: ClkId = ClkId::new(0xc2);
const CLK_XPCS_EEE: ClkId = ClkId::new(171);
const PCLK_XPCS: ClkId = ClkId::new(172);
const ACLK_GMAC0: ClkId = ClkId::new(180);
const PCLK_GMAC0: ClkId = ClkId::new(181);
const CLK_MAC0_2TOP: ClkId = ClkId::new(182);
const CLK_MAC0_OUT: ClkId = ClkId::new(183);
const CLK_MAC0_REFOUT: ClkId = ClkId::new(184);
const CLK_GMAC0_PTP_REF: ClkId = ClkId::new(185);
const ACLK_GMAC1: ClkId = ClkId::new(195);
const PCLK_GMAC1: ClkId = ClkId::new(196);
const CLK_MAC1_2TOP: ClkId = ClkId::new(197);
const CLK_MAC1_OUT: ClkId = ClkId::new(198);
const CLK_MAC1_REFOUT: ClkId = ClkId::new(199);
const CLK_GMAC1_PTP_REF: ClkId = ClkId::new(200);
const SCLK_GMAC0: ClkId = ClkId::new(386);
const SCLK_GMAC0_RGMII_SPEED: ClkId = ClkId::new(387);
const SCLK_GMAC0_RMII_SPEED: ClkId = ClkId::new(388);
const SCLK_GMAC0_RX_TX: ClkId = ClkId::new(389);
const SCLK_GMAC1: ClkId = ClkId::new(390);
const SCLK_GMAC1_RGMII_SPEED: ClkId = ClkId::new(391);
const SCLK_GMAC1_RMII_SPEED: ClkId = ClkId::new(392);
const SCLK_GMAC1_RX_TX: ClkId = ClkId::new(393);
const SCLK_SDMMC0_DRV: ClkId = ClkId::new(0x18a);
const SCLK_SDMMC0_SAMPLE: ClkId = ClkId::new(0x18b);
const SCLK_SDMMC1_DRV: ClkId = ClkId::new(0x18c);
const SCLK_SDMMC1_SAMPLE: ClkId = ClkId::new(0x18d);
const SCLK_SDMMC2_DRV: ClkId = ClkId::new(0x18e);
const SCLK_SDMMC2_SAMPLE: ClkId = ClkId::new(0x18f);
const EMMC_RESETS: [RstId; 5] = [
    RstId::new(0x78),
    RstId::new(0x76),
    RstId::new(0x75),
    RstId::new(0x77),
    RstId::new(0x79),
];

const CLKGATE_CON09: u32 = 9;
const CLKGATE_CON10: u32 = 10;
const CLKGATE_CON13: u32 = 13;
const CLKGATE_CON14: u32 = 14;
const CLKGATE_CON15: u32 = 15;
const CLKGATE_CON16: u32 = 16;
const CLKGATE_CON17: u32 = 17;
const CLKGATE_CON31: u32 = 31;
const CLKGATE_CON32: u32 = 32;
const CLKSEL_CON31: u32 = 31;
const CLKSEL_CON33: u32 = 33;
const CLKSEL_CON30: u32 = 30;
const CLKSEL_CON32: u32 = 32;
const GMAC_RX_TX_SHIFT: u32 = 0;
const GMAC_RX_TX_MASK: u32 = 0x3 << GMAC_RX_TX_SHIFT;
const GMAC_RX_TX_RGMII: u32 = 0 << GMAC_RX_TX_SHIFT;
const GMAC_RX_TX_RMII: u32 = 1 << GMAC_RX_TX_SHIFT;
const GMAC_CLK_SEL_SHIFT: u32 = 2;
const GMAC_CLK_SEL_MASK: u32 = 0x1 << GMAC_CLK_SEL_SHIFT;
const GMAC_CLK_SEL_2TOP: u32 = 0 << GMAC_CLK_SEL_SHIFT;
const GMAC_CLK_SEL_CLKIN: u32 = 1 << GMAC_CLK_SEL_SHIFT;
const GMAC_RGMII_SPEED_SHIFT: u32 = 4;
const GMAC_RGMII_SPEED_MASK: u32 = 0x3 << GMAC_RGMII_SPEED_SHIFT;

const DBCLK_GPIO: ClkId = ClkId::new(354);
const PCLK_GPIO1: ClkId = ClkId::new(355);
const DBCLK_GPIO1: ClkId = ClkId::new(356);
const PCLK_GPIO2: ClkId = ClkId::new(357);
const DBCLK_GPIO2: ClkId = ClkId::new(358);
const PCLK_GPIO3: ClkId = ClkId::new(359);
const DBCLK_GPIO3: ClkId = ClkId::new(360);
const PCLK_GPIO4: ClkId = ClkId::new(361);
const DBCLK_GPIO4: ClkId = ClkId::new(362);
const GATE_ACLK_EMMC: u32 = bit(5);
const GATE_HCLK_EMMC: u32 = bit(6);
const GATE_BCLK_EMMC: u32 = bit(7);
const GATE_CCLK_EMMC: u32 = bit(8);
const GATE_TCLK_EMMC: u32 = bit(9);

const CLKSEL_CON28: u32 = 28;
const CCLK_EMMC_SEL_SHIFT: u32 = 12;
const CCLK_EMMC_SEL_MASK: u32 = 0x7 << CCLK_EMMC_SEL_SHIFT;
const CCLK_EMMC_XIN_SOC0: u32 = 0x0 << CCLK_EMMC_SEL_SHIFT;
const CCLK_EMMC_GPLL_200M: u32 = 0x1 << CCLK_EMMC_SEL_SHIFT;
const CCLK_EMMC_GPLL_150M: u32 = 0x2 << CCLK_EMMC_SEL_SHIFT;
const CCLK_EMMC_CPLL_100M: u32 = 0x3 << CCLK_EMMC_SEL_SHIFT;
const CCLK_EMMC_CPLL_50M: u32 = 0x4 << CCLK_EMMC_SEL_SHIFT;
const CCLK_EMMC_XIN_375K: u32 = 0x5 << CCLK_EMMC_SEL_SHIFT;

const BCLK_EMMC_SEL_SHIFT: u32 = 8;
const BCLK_EMMC_SEL_MASK: u32 = 0x3 << BCLK_EMMC_SEL_SHIFT;
const BCLK_EMMC_GPLL_200M: u32 = 0x0 << BCLK_EMMC_SEL_SHIFT;

const SDMMC_SEL_MASK: u32 = 0x7;
const SDMMC_XIN24M: u32 = 0;
const SDMMC_GPLL_400M: u32 = 1;
const SDMMC_GPLL_300M: u32 = 2;
const SDMMC_CPLL_100M: u32 = 3;
const SDMMC_CPLL_50M: u32 = 4;
const SDMMC_OSC0_DIV_750K: u32 = 5;

const EMMC_DELAYNUM: u32 = 0x20;
const EMMC_CON0_DRV_ENABLE: u32 = bit(11);
const EMMC_CON0_DRV_DELAYNUM_SHIFT: u32 = 3;
const EMMC_CON0_DRV_DELAYNUM_MASK: u32 = 0xff << EMMC_CON0_DRV_DELAYNUM_SHIFT;
const EMMC_CON0_DRV_DEGREE_SHIFT: u32 = 1;
const EMMC_CON0_DRV_DEGREE_MASK: u32 = 0x3 << EMMC_CON0_DRV_DEGREE_SHIFT;
const EMMC_CON1_SAMPLE_ENABLE: u32 = bit(10);
const EMMC_CON1_SAMPLE_DELAYNUM_SHIFT: u32 = 2;
const EMMC_CON1_SAMPLE_DELAYNUM_MASK: u32 = 0xff << EMMC_CON1_SAMPLE_DELAYNUM_SHIFT;
const EMMC_CON1_SAMPLE_DEGREE_SHIFT: u32 = 0;
const EMMC_CON1_SAMPLE_DEGREE_MASK: u32 = 0x3 << EMMC_CON1_SAMPLE_DEGREE_SHIFT;

const fn bit(bit: u32) -> u32 {
    1 << bit
}

const fn clksel_con(index: u32) -> u32 {
    CLKSEL_CON_OFFSET + index * 4
}

const fn clkgate_con(index: u32) -> u32 {
    CLKGATE_CON_OFFSET + index * 4
}

const fn emmc_con(index: u32) -> u32 {
    EMMC_CON_OFFSET + index * 4
}

const fn rate_selector(rate_hz: u64) -> Option<(u32, u64)> {
    match rate_hz {
        375_000..=400_000 => Some((CCLK_EMMC_XIN_375K, 375_000)),
        400_001..=24_000_000 => Some((CCLK_EMMC_XIN_SOC0, OSC_HZ)),
        24_000_001..=50_000_000 => Some((CCLK_EMMC_CPLL_50M, 50 * MHZ)),
        50_000_001..=150_000_000 => Some((CCLK_EMMC_CPLL_100M, 100 * MHZ)),
        150_000_001..=200_000_000 => Some((CCLK_EMMC_GPLL_200M, 200 * MHZ)),
        _ => None,
    }
}

const fn fixed_emmc_rate(id: ClkId) -> Option<u64> {
    match id {
        BCLK_EMMC | ACLK_EMMC | HCLK_EMMC => Some(200 * MHZ),
        TCLK_EMMC => Some(OSC_HZ),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct ClockGate {
    register: u32,
    mask: u32,
}

#[derive(Clone, Copy)]
struct SdMmcClock {
    selector_register: u32,
    selector_shift: u32,
}

const fn sdmmc_clock(id: ClkId) -> Option<SdMmcClock> {
    match id {
        CLK_SDMMC0 => Some(SdMmcClock {
            selector_register: 30,
            selector_shift: 8,
        }),
        CLK_SDMMC1 => Some(SdMmcClock {
            selector_register: 30,
            selector_shift: 12,
        }),
        CLK_SDMMC2 => Some(SdMmcClock {
            selector_register: 32,
            selector_shift: 8,
        }),
        _ => None,
    }
}

const fn gmac_speed_clksel_reg(id: ClkId) -> Option<u32> {
    match id {
        SCLK_GMAC0_RGMII_SPEED | SCLK_GMAC0_RX_TX => Some(CLKSEL_CON31),
        SCLK_GMAC1_RGMII_SPEED | SCLK_GMAC1_RX_TX => Some(CLKSEL_CON33),
        _ => None,
    }
}

const fn is_gateless_gmac_mux(id: ClkId) -> bool {
    matches!(
        id,
        SCLK_GMAC0
            | SCLK_GMAC0_RGMII_SPEED
            | SCLK_GMAC0_RMII_SPEED
            | SCLK_GMAC0_RX_TX
            | SCLK_GMAC1
            | SCLK_GMAC1_RGMII_SPEED
            | SCLK_GMAC1_RMII_SPEED
            | SCLK_GMAC1_RX_TX
    )
}

const fn gmac_rgmii_speed_selector(rate_hz: u64) -> Option<(u32, u64)> {
    match rate_hz {
        2_500_000 => Some((2, 2_500_000)),
        25_000_000 => Some((3, 25 * MHZ)),
        125_000_000 => Some((0, 125 * MHZ)),
        _ => None,
    }
}

const fn gmac_rgmii_speed_rate(selector: u32) -> u64 {
    match selector {
        2 => 2_500_000,
        3 => 25 * MHZ,
        _ => 125 * MHZ,
    }
}

const fn bus_300_200_100_24_rate(selector: u32) -> u64 {
    match selector & 0x3 {
        0 => 300 * MHZ,
        1 => 200 * MHZ,
        2 => 100 * MHZ,
        _ => OSC_HZ,
    }
}

const fn sdmmc_phase_parent(id: ClkId) -> Option<ClkId> {
    match id {
        SCLK_SDMMC0_DRV | SCLK_SDMMC0_SAMPLE => Some(CLK_SDMMC0),
        SCLK_SDMMC1_DRV | SCLK_SDMMC1_SAMPLE => Some(CLK_SDMMC1),
        SCLK_SDMMC2_DRV | SCLK_SDMMC2_SAMPLE => Some(CLK_SDMMC2),
        _ => None,
    }
}

fn sdmmc_rate_selector(rate_hz: u64) -> Option<(u32, u64)> {
    const CANDIDATES: [(u32, u64); 6] = [
        (SDMMC_OSC0_DIV_750K, 750_000),
        (SDMMC_XIN24M, OSC_HZ),
        (SDMMC_CPLL_50M, 50 * MHZ),
        (SDMMC_CPLL_100M, 100 * MHZ),
        (SDMMC_GPLL_300M, 300 * MHZ),
        (SDMMC_GPLL_400M, 400 * MHZ),
    ];

    if rate_hz == 0 || rate_hz > 400 * MHZ {
        return None;
    }
    CANDIDATES
        .into_iter()
        .min_by_key(|(_, candidate_hz)| candidate_hz.abs_diff(rate_hz))
}

#[derive(Clone)]
pub struct Cru {
    base: usize,
    reset: ResetRockchip,
}

impl Cru {
    pub fn new(base: Mmio, _sys_grf: Mmio) -> Self {
        let base = base.as_ptr() as usize;
        Self {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 512),
        }
    }

    pub fn init_emmc(&mut self) {
        self.enable_emmc_gates();
        self.deassert_emmc_resets();
        self.write_clksel(CCLK_EMMC_SEL_MASK, CCLK_EMMC_GPLL_200M);
        self.write_clksel(BCLK_EMMC_SEL_MASK, BCLK_EMMC_GPLL_200M);
        self.configure_emmc_delay();
    }

    pub fn clk_enable(&mut self, id: ClkId) -> ClockResult<()> {
        if sdmmc_phase_parent(id).is_some() || is_gateless_gmac_mux(id) {
            // These clocks are phase taps or muxes without an independent gate bit.
            return Ok(());
        }
        let gate = clock_gate(id).ok_or_else(|| ClockError::unsupported(id))?;
        if let Some(parent) = parent_clock_gate(id) {
            // Ensure shared parent bus/source gates are open without tracking
            // disablement so sibling peripherals keep their clock running.
            self.clrreg(clkgate_con(parent.register), parent.mask);
        }
        self.clrreg(clkgate_con(gate.register), gate.mask);
        Ok(())
    }

    /// Selects the parent mux for supported RK3568 GMAC clocks.
    pub fn clk_set_parent(&mut self, id: ClkId, parent: ClkId) -> ClockResult<()> {
        let (reg, mask, value) = match (id, parent) {
            (SCLK_GMAC0, CLK_MAC0_2TOP) => (CLKSEL_CON31, GMAC_CLK_SEL_MASK, GMAC_CLK_SEL_2TOP),
            (SCLK_GMAC1, CLK_MAC1_2TOP) => (CLKSEL_CON33, GMAC_CLK_SEL_MASK, GMAC_CLK_SEL_2TOP),
            (SCLK_GMAC0_RX_TX, SCLK_GMAC0_RGMII_SPEED) => {
                (CLKSEL_CON31, GMAC_RX_TX_MASK, GMAC_RX_TX_RGMII)
            }
            (SCLK_GMAC0_RX_TX, SCLK_GMAC0_RMII_SPEED) => {
                (CLKSEL_CON31, GMAC_RX_TX_MASK, GMAC_RX_TX_RMII)
            }
            (SCLK_GMAC1_RX_TX, SCLK_GMAC1_RGMII_SPEED) => {
                (CLKSEL_CON33, GMAC_RX_TX_MASK, GMAC_RX_TX_RGMII)
            }
            (SCLK_GMAC1_RX_TX, SCLK_GMAC1_RMII_SPEED) => {
                (CLKSEL_CON33, GMAC_RX_TX_MASK, GMAC_RX_TX_RMII)
            }
            _ => return Err(ClockError::unsupported(id)),
        };
        self.update_bits(clksel_con(reg), mask, value);
        Ok(())
    }

    /// Routes `SCLK_GMAC{0,1}` to the external `gmac{0,1}_clkin` pin or internal `clk_mac{0,1}_2top`.
    pub fn set_gmac_external_clkin(&mut self, gmac_id: usize, external: bool) -> ClockResult<()> {
        let reg = match gmac_id {
            0 => CLKSEL_CON31,
            1 => CLKSEL_CON33,
            _ => return Err(ClockError::unsupported(ClkId::new(gmac_id as u64))),
        };
        let value = if external {
            GMAC_CLK_SEL_CLKIN
        } else {
            GMAC_CLK_SEL_2TOP
        };
        self.update_bits(clksel_con(reg), GMAC_CLK_SEL_MASK, value);
        Ok(())
    }

    pub fn clk_disable(&mut self, id: ClkId) -> ClockResult<()> {
        if sdmmc_phase_parent(id).is_some() || is_gateless_gmac_mux(id) {
            return Ok(());
        }
        let gate = clock_gate(id).ok_or_else(|| ClockError::unsupported(id))?;
        self.setreg(clkgate_con(gate.register), gate.mask);
        Ok(())
    }

    pub fn clk_is_enabled(&self, id: ClkId) -> ClockResult<bool> {
        if is_gateless_gmac_mux(id) {
            return Ok(true);
        }
        let id = sdmmc_phase_parent(id).unwrap_or(id);
        let gate = clock_gate(id).ok_or_else(|| ClockError::unsupported(id))?;
        Ok(self.read(clkgate_con(gate.register)) & gate.mask == 0)
    }

    pub fn clk_get_rate(&self, id: ClkId) -> ClockResult<u64> {
        let id = sdmmc_phase_parent(id).unwrap_or(id);
        if let Some(reg) = gmac_speed_clksel_reg(id) {
            let sel =
                (self.read(clksel_con(reg)) & GMAC_RGMII_SPEED_MASK) >> GMAC_RGMII_SPEED_SHIFT;
            return Ok(gmac_rgmii_speed_rate(sel));
        }
        match id {
            CCLK_EMMC => self.cclk_emmc_rate(),
            BCLK_EMMC => Ok(200 * MHZ),
            ACLK_EMMC | HCLK_EMMC => Ok(200 * MHZ),
            TCLK_EMMC => Ok(OSC_HZ),
            ACLK_GMAC0 => Ok(bus_300_200_100_24_rate(self.read(clksel_con(CLKSEL_CON30)))),
            PCLK_GMAC0 => Ok(self.pclk_from_con(CLKSEL_CON30)),
            ACLK_GMAC1 => Ok(bus_300_200_100_24_rate(self.read(clksel_con(CLKSEL_CON32)))),
            PCLK_GMAC1 => Ok(self.pclk_from_con(CLKSEL_CON32)),
            SCLK_GMAC0 | SCLK_GMAC1 => Ok(125 * MHZ),
            _ => {
                let clock = sdmmc_clock(id).ok_or_else(|| ClockError::unsupported(id))?;
                self.sdmmc_rate(id, clock)
            }
        }
    }

    pub fn clk_set_rate(&mut self, id: ClkId, rate_hz: u64) -> ClockResult<u64> {
        let id = sdmmc_phase_parent(id).unwrap_or(id);
        if id == CCLK_EMMC {
            let Some((selector, actual_hz)) = rate_selector(rate_hz) else {
                return Err(ClockError::invalid_rate(id, rate_hz));
            };
            self.write_clksel(CCLK_EMMC_SEL_MASK, selector);
            return Ok(actual_hz);
        }

        if let Some(reg) = gmac_speed_clksel_reg(id) {
            let Some((selector, actual_hz)) = gmac_rgmii_speed_selector(rate_hz) else {
                return Err(ClockError::invalid_rate(id, rate_hz));
            };
            self.update_bits(
                clksel_con(reg),
                GMAC_RGMII_SPEED_MASK,
                selector << GMAC_RGMII_SPEED_SHIFT,
            );
            return Ok(actual_hz);
        }

        if let Some(clock) = sdmmc_clock(id) {
            let Some((selector, actual_hz)) = sdmmc_rate_selector(rate_hz) else {
                return Err(ClockError::invalid_rate(id, rate_hz));
            };
            let mask = SDMMC_SEL_MASK << clock.selector_shift;
            self.update_bits(
                clksel_con(clock.selector_register),
                mask,
                selector << clock.selector_shift,
            );
            return Ok(actual_hz);
        }

        let Some(actual_hz) = fixed_emmc_rate(id) else {
            return Err(ClockError::unsupported(id));
        };
        if rate_hz != actual_hz {
            return Err(ClockError::invalid_rate(id, rate_hz));
        }
        if id == BCLK_EMMC {
            self.write_clksel(BCLK_EMMC_SEL_MASK, BCLK_EMMC_GPLL_200M);
        }
        Ok(actual_hz)
    }

    fn enable_emmc_gates(&mut self) {
        self.clrreg(
            clkgate_con(CLKGATE_CON09),
            GATE_ACLK_EMMC | GATE_HCLK_EMMC | GATE_BCLK_EMMC | GATE_CCLK_EMMC | GATE_TCLK_EMMC,
        );
    }

    fn deassert_emmc_resets(&mut self) {
        for reset in EMMC_RESETS {
            self.reset_deassert(reset);
        }
    }

    fn configure_emmc_delay(&mut self) {
        self.clrsetreg(
            emmc_con(0),
            EMMC_CON0_DRV_ENABLE | EMMC_CON0_DRV_DELAYNUM_MASK | EMMC_CON0_DRV_DEGREE_MASK,
            EMMC_CON0_DRV_ENABLE | (EMMC_DELAYNUM << EMMC_CON0_DRV_DELAYNUM_SHIFT),
        );
        self.clrsetreg(
            emmc_con(1),
            EMMC_CON1_SAMPLE_ENABLE | EMMC_CON1_SAMPLE_DELAYNUM_MASK | EMMC_CON1_SAMPLE_DEGREE_MASK,
            EMMC_CON1_SAMPLE_ENABLE | (EMMC_DELAYNUM << EMMC_CON1_SAMPLE_DELAYNUM_SHIFT),
        );
    }

    fn cclk_emmc_rate(&self) -> ClockResult<u64> {
        let selector = self.read(clksel_con(CLKSEL_CON28)) & CCLK_EMMC_SEL_MASK;
        match selector {
            CCLK_EMMC_XIN_SOC0 => Ok(OSC_HZ),
            CCLK_EMMC_GPLL_200M => Ok(200 * MHZ),
            CCLK_EMMC_GPLL_150M => Ok(150 * MHZ),
            CCLK_EMMC_CPLL_100M => Ok(100 * MHZ),
            CCLK_EMMC_CPLL_50M => Ok(50 * MHZ),
            CCLK_EMMC_XIN_375K => Ok(375_000),
            _ => Err(ClockError::rate_read_failed(
                CCLK_EMMC,
                "invalid RK3568 eMMC selector",
            )),
        }
    }

    fn pclk_from_con(&self, reg: u32) -> u64 {
        let value = self.read(clksel_con(reg));
        let aclk = bus_300_200_100_24_rate(value);
        let div = ((value >> 4) & 0xf) as u64 + 1;
        aclk / div
    }

    fn sdmmc_rate(&self, id: ClkId, clock: SdMmcClock) -> ClockResult<u64> {
        let selector = (self.read(clksel_con(clock.selector_register)) >> clock.selector_shift)
            & SDMMC_SEL_MASK;
        match selector {
            SDMMC_XIN24M => Ok(OSC_HZ),
            SDMMC_GPLL_400M => Ok(400 * MHZ),
            SDMMC_GPLL_300M => Ok(300 * MHZ),
            SDMMC_CPLL_100M => Ok(100 * MHZ),
            SDMMC_CPLL_50M => Ok(50 * MHZ),
            SDMMC_OSC0_DIV_750K => Ok(750_000),
            _ => Err(ClockError::rate_read_failed(
                id,
                "invalid RK3568 SDMMC selector",
            )),
        }
    }

    fn write_clksel(&mut self, mask: u32, value: u32) {
        self.update_bits(clksel_con(CLKSEL_CON28), mask, value);
    }

    fn reg(&self, offset: u32) -> *mut u32 {
        (self.base + offset as usize) as *mut u32
    }

    fn read(&self, offset: u32) -> u32 {
        unsafe { core::ptr::read_volatile(self.reg(offset)) }
    }

    fn write(&mut self, offset: u32, value: u32) {
        unsafe { core::ptr::write_volatile(self.reg(offset), value) }
    }

    fn update_bits(&mut self, offset: u32, mask: u32, value: u32) {
        let current = self.read(offset);
        self.write(offset, (current & !mask) | (mask << 16) | (value & mask));
    }

    fn clrsetreg(&mut self, offset: u32, clr: u32, set: u32) {
        self.update_bits(offset, clr, set);
    }

    fn clrreg(&mut self, offset: u32, clr: u32) {
        self.update_bits(offset, clr, 0);
    }

    fn setreg(&mut self, offset: u32, set: u32) {
        self.update_bits(offset, set, set);
    }
}

impl ResetOp for Cru {
    fn reset_assert(&mut self, id: RstId) {
        self.reset.reset_assert(id);
    }

    fn reset_deassert(&mut self, id: RstId) {
        self.reset.reset_deassert(id);
    }
}

impl ClockOp for Cru {
    fn clk_enable(&mut self, id: ClkId) -> ClockResult<()> {
        self.clk_enable(id)
    }

    fn clk_disable(&mut self, id: ClkId) -> ClockResult<()> {
        self.clk_disable(id)
    }

    fn clk_is_enabled(&self, id: ClkId) -> ClockResult<bool> {
        self.clk_is_enabled(id)
    }

    fn clk_get_rate(&self, id: ClkId) -> ClockResult<u64> {
        self.clk_get_rate(id)
    }

    fn clk_set_rate(&mut self, id: ClkId, rate_hz: u64) -> ClockResult<u64> {
        self.clk_set_rate(id, rate_hz)
    }
}

const fn parent_clock_gate(id: ClkId) -> Option<ClockGate> {
    match id {
        ACLK_GMAC0 => Some(ClockGate {
            register: CLKGATE_CON14,
            mask: bit(8),
        }),
        PCLK_GMAC0 => Some(ClockGate {
            register: CLKGATE_CON14,
            mask: bit(10),
        }),
        CLK_MAC0_REFOUT => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(7),
        }),
        ACLK_GMAC1 => Some(ClockGate {
            register: CLKGATE_CON16,
            mask: bit(0),
        }),
        PCLK_GMAC1 => Some(ClockGate {
            register: CLKGATE_CON16,
            mask: bit(2),
        }),
        CLK_MAC1_REFOUT => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(5),
        }),
        DBCLK_GPIO1 | DBCLK_GPIO2 | DBCLK_GPIO3 | DBCLK_GPIO4 => Some(ClockGate {
            register: CLKGATE_CON32,
            mask: bit(11),
        }),
        _ => None,
    }
}

const fn clock_gate(id: ClkId) -> Option<ClockGate> {
    match id {
        CCLK_EMMC => Some(ClockGate {
            register: CLKGATE_CON09,
            mask: GATE_CCLK_EMMC,
        }),
        BCLK_EMMC => Some(ClockGate {
            register: CLKGATE_CON09,
            mask: GATE_BCLK_EMMC,
        }),
        ACLK_EMMC => Some(ClockGate {
            register: CLKGATE_CON09,
            mask: GATE_ACLK_EMMC,
        }),
        HCLK_EMMC => Some(ClockGate {
            register: CLKGATE_CON09,
            mask: GATE_HCLK_EMMC,
        }),
        TCLK_EMMC => Some(ClockGate {
            register: CLKGATE_CON09,
            mask: GATE_TCLK_EMMC,
        }),
        HCLK_SDMMC0 => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(0),
        }),
        CLK_SDMMC0 => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(1),
        }),
        HCLK_SDMMC1 => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(2),
        }),
        CLK_SDMMC1 => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(3),
        }),
        HCLK_SDMMC2 => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(0),
        }),
        CLK_SDMMC2 => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(1),
        }),
        CLK_XPCS_EEE => Some(ClockGate {
            register: CLKGATE_CON10,
            mask: bit(4),
        }),
        PCLK_XPCS => Some(ClockGate {
            register: CLKGATE_CON13,
            mask: bit(6),
        }),
        CLK_GMAC0_PTP_REF => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(4),
        }),
        ACLK_GMAC0 => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(5),
        }),
        PCLK_GMAC0 => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(6),
        }),
        CLK_MAC0_2TOP => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(7),
        }),
        CLK_MAC0_OUT => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(8),
        }),
        CLK_MAC0_REFOUT => Some(ClockGate {
            register: CLKGATE_CON15,
            mask: bit(12),
        }),
        CLK_GMAC1_PTP_REF => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(2),
        }),
        ACLK_GMAC1 => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(3),
        }),
        PCLK_GMAC1 => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(4),
        }),
        CLK_MAC1_2TOP => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(5),
        }),
        CLK_MAC1_OUT => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(6),
        }),
        CLK_MAC1_REFOUT => Some(ClockGate {
            register: CLKGATE_CON17,
            mask: bit(10),
        }),
        DBCLK_GPIO => Some(ClockGate {
            register: CLKGATE_CON32,
            mask: bit(11),
        }),
        PCLK_GPIO1 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(2),
        }),
        DBCLK_GPIO1 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(3),
        }),
        PCLK_GPIO2 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(4),
        }),
        DBCLK_GPIO2 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(5),
        }),
        PCLK_GPIO3 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(6),
        }),
        DBCLK_GPIO3 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(7),
        }),
        PCLK_GPIO4 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(8),
        }),
        DBCLK_GPIO4 => Some(ClockGate {
            register: CLKGATE_CON31,
            mask: bit(9),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rk3568_cru_offsets_match_u_boot_layout() {
        assert_eq!(clksel_con(28), 0x0170);
        assert_eq!(clkgate_con(9), 0x0324);
        assert_eq!(SOFTRST_CON_OFFSET, 0x0400);
        assert_eq!(emmc_con(0), 0x0598);
        assert_eq!(emmc_con(1), 0x059c);
    }

    #[test]
    fn emmc_delay_programs_drive_and_sample_delaynum() {
        let con0_mask =
            EMMC_CON0_DRV_ENABLE | EMMC_CON0_DRV_DELAYNUM_MASK | EMMC_CON0_DRV_DEGREE_MASK;
        let con0_value = EMMC_CON0_DRV_ENABLE | (EMMC_DELAYNUM << EMMC_CON0_DRV_DELAYNUM_SHIFT);
        let con1_mask =
            EMMC_CON1_SAMPLE_ENABLE | EMMC_CON1_SAMPLE_DELAYNUM_MASK | EMMC_CON1_SAMPLE_DEGREE_MASK;
        let con1_value =
            EMMC_CON1_SAMPLE_ENABLE | (EMMC_DELAYNUM << EMMC_CON1_SAMPLE_DELAYNUM_SHIFT);

        assert_eq!((con0_mask << 16) | con0_value, 0x0ffe_0900);
        assert_eq!((con1_mask << 16) | con1_value, 0x07ff_0480);
    }

    #[test]
    fn emmc_reset_ids_match_rk3568_dts() {
        let ids = EMMC_RESETS.map(|reset| reset.value());

        assert_eq!(ids, [0x78, 0x76, 0x75, 0x77, 0x79]);
    }

    #[test]
    fn emmc_rate_selector_uses_supported_rk3568_steps() {
        assert_eq!(rate_selector(400_000), Some((CCLK_EMMC_XIN_375K, 375_000)));
        assert_eq!(
            rate_selector(25 * MHZ),
            Some((CCLK_EMMC_CPLL_50M, 50 * MHZ))
        );
        assert_eq!(
            rate_selector(50 * MHZ),
            Some((CCLK_EMMC_CPLL_50M, 50 * MHZ))
        );
        assert_eq!(
            rate_selector(104 * MHZ),
            Some((CCLK_EMMC_CPLL_100M, 100 * MHZ))
        );
        assert_eq!(
            rate_selector(200 * MHZ),
            Some((CCLK_EMMC_GPLL_200M, 200 * MHZ))
        );
        assert_eq!(rate_selector(374_999), None);
        assert_eq!(rate_selector(201 * MHZ), None);
    }

    #[test]
    fn emmc_assigned_fixed_rates_are_accepted() {
        let mut regs = [0_u32; 0x600 / core::mem::size_of::<u32>()];
        let base = regs.as_mut_ptr() as usize;
        let mut cru = Cru {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 512),
        };

        assert_eq!(cru.clk_set_rate(BCLK_EMMC, 200 * MHZ).unwrap(), 200 * MHZ);
        assert_eq!(cru.clk_set_rate(TCLK_EMMC, OSC_HZ).unwrap(), OSC_HZ);
    }

    #[test]
    fn emmc_fixed_rates_reject_mismatched_assigned_rate() {
        let mut regs = [0_u32; 0x600 / core::mem::size_of::<u32>()];
        let base = regs.as_mut_ptr() as usize;
        let mut cru = Cru {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 512),
        };

        let err = cru.clk_set_rate(BCLK_EMMC, 100 * MHZ).unwrap_err();
        assert!(matches!(
            err,
            ClockError::InvalidRate {
                clk_id: BCLK_EMMC,
                rate_hz,
            } if rate_hz == 100 * MHZ
        ));
    }

    #[test]
    fn sdmmc_card_clocks_accept_rates_used_by_rk3568_dwmmc() {
        let mut regs = [0_u32; 0x600 / core::mem::size_of::<u32>()];
        let base = regs.as_mut_ptr() as usize;
        let mut cru = Cru {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 512),
        };

        let sdmmc0 = ClkId::new(0xb1);
        let sdmmc2 = ClkId::new(0xc2);

        assert_eq!(cru.clk_set_rate(sdmmc0, 50 * MHZ).unwrap(), 50 * MHZ);
        assert_eq!(cru.clk_get_rate(sdmmc0).unwrap(), 50 * MHZ);
        assert_eq!(cru.clk_set_rate(sdmmc2, 800_000).unwrap(), 750_000);
        assert_eq!(cru.clk_get_rate(sdmmc2).unwrap(), 750_000);
    }

    #[test]
    fn gmac_clocks_enable_and_select_rgmii_speeds() {
        let mut regs = [0_u32; 0x600 / core::mem::size_of::<u32>()];
        let base = regs.as_mut_ptr() as usize;
        let mut cru = Cru {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 512),
        };

        for clk in [
            ACLK_GMAC0,
            PCLK_GMAC0,
            CLK_MAC0_REFOUT,
            CLK_GMAC0_PTP_REF,
            SCLK_GMAC0,
            SCLK_GMAC0_RX_TX,
            ACLK_GMAC1,
            PCLK_GMAC1,
            CLK_MAC1_REFOUT,
            CLK_GMAC1_PTP_REF,
            SCLK_GMAC1,
            SCLK_GMAC1_RX_TX,
            PCLK_XPCS,
            CLK_XPCS_EEE,
        ] {
            cru.clk_enable(clk).unwrap();
            assert!(cru.clk_is_enabled(clk).unwrap());
        }

        assert_eq!(
            cru.clk_set_rate(SCLK_GMAC0_RX_TX, 125 * MHZ).unwrap(),
            125 * MHZ
        );
        assert_eq!(cru.clk_get_rate(SCLK_GMAC0_RX_TX).unwrap(), 125 * MHZ);
        assert_eq!(
            cru.clk_set_rate(SCLK_GMAC1_RX_TX, 25 * MHZ).unwrap(),
            25 * MHZ
        );
        assert_eq!(cru.clk_get_rate(SCLK_GMAC1_RX_TX).unwrap(), 25 * MHZ);
        assert_eq!(
            cru.clk_set_rate(SCLK_GMAC1_RX_TX, 2_500_000).unwrap(),
            2_500_000
        );
        assert_eq!(cru.clk_get_rate(SCLK_GMAC1_RX_TX).unwrap(), 2_500_000);

        cru.write(clksel_con(CLKSEL_CON30), 1 << 4);
        assert_eq!(cru.clk_get_rate(ACLK_GMAC0).unwrap(), 300 * MHZ);
        assert_eq!(cru.clk_get_rate(PCLK_GMAC0).unwrap(), 150 * MHZ);
        cru.write(clksel_con(CLKSEL_CON32), (1 << 4) | 1);
        assert_eq!(cru.clk_get_rate(ACLK_GMAC1).unwrap(), 200 * MHZ);
        assert_eq!(cru.clk_get_rate(PCLK_GMAC1).unwrap(), 100 * MHZ);
    }

    #[test]
    fn gmac_parent_routing_and_shared_parent_gates_work() {
        let mut regs = [0xffff_u32; 0x600 / core::mem::size_of::<u32>()];
        let base = regs.as_mut_ptr() as usize;
        let mut cru = Cru {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 512),
        };

        cru.clk_enable(ACLK_GMAC0).unwrap();
        cru.clk_enable(PCLK_GMAC0).unwrap();
        cru.clk_enable(CLK_MAC0_REFOUT).unwrap();
        assert_eq!(cru.read(clkgate_con(CLKGATE_CON14)) & (bit(8) | bit(10)), 0);
        assert_eq!(cru.read(clkgate_con(CLKGATE_CON15)) & bit(7), 0);

        cru.clk_enable(ACLK_GMAC1).unwrap();
        cru.clk_enable(PCLK_GMAC1).unwrap();
        cru.clk_enable(DBCLK_GPIO2).unwrap();
        cru.clk_enable(PCLK_GPIO2).unwrap();
        assert_eq!(cru.read(clkgate_con(CLKGATE_CON16)) & (bit(0) | bit(2)), 0);
        assert_eq!(cru.read(clkgate_con(CLKGATE_CON31)) & (bit(4) | bit(5)), 0);
        assert_eq!(cru.read(clkgate_con(CLKGATE_CON32)) & bit(11), 0);

        cru.clk_set_parent(SCLK_GMAC0_RX_TX, SCLK_GMAC0_RGMII_SPEED)
            .unwrap();
        cru.set_gmac_external_clkin(0, true).unwrap();
        assert_eq!(cru.read(clksel_con(CLKSEL_CON31)) & GMAC_RX_TX_MASK, 0);
        assert_eq!(
            cru.read(clksel_con(CLKSEL_CON31)) & GMAC_CLK_SEL_MASK,
            GMAC_CLK_SEL_CLKIN
        );

        cru.clk_set_parent(SCLK_GMAC1_RX_TX, SCLK_GMAC1_RMII_SPEED)
            .unwrap();
        cru.clk_set_parent(SCLK_GMAC1, CLK_MAC1_2TOP).unwrap();
        assert_eq!(
            cru.read(clksel_con(CLKSEL_CON33)) & GMAC_RX_TX_MASK,
            GMAC_RX_TX_RMII
        );
        assert_eq!(cru.read(clksel_con(CLKSEL_CON33)) & GMAC_CLK_SEL_MASK, 0);

        cru.clk_disable(PCLK_GMAC0).unwrap();
        assert_eq!(cru.read(clkgate_con(CLKGATE_CON14)) & bit(10), 0);
    }
}
