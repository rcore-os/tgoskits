//! Register definitions and low-level MMIO access for Synopsys DWMAC 4.xx.

use alloc::sync::Arc;
use core::time::Duration;

use mmio_api::Mmio;

use crate::Error;

/// Minimum MMIO register window size required to cover MAC, MTL, and DMA channel 0.
pub const DWMAC_MIN_MMIO_SIZE: usize = 0x1200;

// MAC core registers.
pub(crate) const GMAC_CONFIG: usize = 0x0000;
pub(crate) const GMAC_PACKET_FILTER: usize = 0x0008;
pub(crate) const GMAC_RX_FLOW_CTRL: usize = 0x0090;
pub(crate) const GMAC_RXQ_CTRL0: usize = 0x00a0;
pub(crate) const GMAC_INT_EN: usize = 0x00b4;
pub(crate) const GMAC_ONEUS_TIC_COUNTER: usize = 0x00dc;
pub(crate) const GMAC_VERSION: usize = 0x0110;
pub(crate) const GMAC_HW_FEATURE0: usize = 0x011c;
pub(crate) const GMAC_HW_FEATURE1: usize = 0x0120;
pub(crate) const GMAC_MDIO_ADDR: usize = 0x0200;
pub(crate) const GMAC_MDIO_DATA: usize = 0x0204;
pub(crate) const GMAC_ADDR0_HIGH: usize = 0x0300;
pub(crate) const GMAC_ADDR0_LOW: usize = 0x0304;

// MMC interrupt mask registers (valid when HW_FEATURE0.MMCSEL is set).
pub(crate) const MMC_RX_INTR_MASK: usize = 0x070c;
pub(crate) const MMC_TX_INTR_MASK: usize = 0x0710;
pub(crate) const MMC_IPC_RX_INTR_MASK: usize = 0x0800;

// MTL registers (queue 0).
pub(crate) const MTL_RXQ_DMA_MAP0: usize = 0x0c30;
pub(crate) const MTL_CHAN0_TX_OP_MODE: usize = 0x0d00;
pub(crate) const MTL_CHAN0_RX_OP_MODE: usize = 0x0d30;

// DMA global registers.
pub(crate) const DMA_BUS_MODE: usize = 0x1000;
pub(crate) const DMA_SYS_BUS_MODE: usize = 0x1004;

// DMA channel 0 registers.
pub(crate) const DMA_CHAN0_CONTROL: usize = 0x1100;
pub(crate) const DMA_CHAN0_TX_CONTROL: usize = 0x1104;
pub(crate) const DMA_CHAN0_RX_CONTROL: usize = 0x1108;
pub(crate) const DMA_CHAN0_TX_BASE_ADDR_HI: usize = 0x1110;
pub(crate) const DMA_CHAN0_TX_BASE_ADDR: usize = 0x1114;
pub(crate) const DMA_CHAN0_RX_BASE_ADDR_HI: usize = 0x1118;
pub(crate) const DMA_CHAN0_RX_BASE_ADDR: usize = 0x111c;
pub(crate) const DMA_CHAN0_TX_END_ADDR: usize = 0x1120;
pub(crate) const DMA_CHAN0_RX_END_ADDR: usize = 0x1128;
pub(crate) const DMA_CHAN0_TX_RING_LEN: usize = 0x112c;
pub(crate) const DMA_CHAN0_RX_RING_LEN: usize = 0x1130;
pub(crate) const DMA_CHAN0_INTR_ENA: usize = 0x1134;
pub(crate) const DMA_CHAN0_STATUS: usize = 0x1160;

// GMAC_CONFIG bits.
pub(crate) const GMAC_CONFIG_RE: u32 = 1 << 0;
pub(crate) const GMAC_CONFIG_TE: u32 = 1 << 1;
pub(crate) const GMAC_CONFIG_DCRS: u32 = 1 << 9;
pub(crate) const GMAC_CONFIG_DM: u32 = 1 << 13;
pub(crate) const GMAC_CONFIG_FES: u32 = 1 << 14;
pub(crate) const GMAC_CONFIG_PS: u32 = 1 << 15;
pub(crate) const GMAC_CONFIG_JE: u32 = 1 << 16;
pub(crate) const GMAC_CONFIG_JD: u32 = 1 << 17;
pub(crate) const GMAC_CONFIG_BE: u32 = 1 << 18;
pub(crate) const GMAC_CONFIG_SPEED_MASK: u32 = GMAC_CONFIG_PS | GMAC_CONFIG_FES;
pub(crate) const GMAC_CORE_INIT: u32 =
    GMAC_CONFIG_JD | GMAC_CONFIG_PS | GMAC_CONFIG_BE | GMAC_CONFIG_DCRS | GMAC_CONFIG_JE;

// GMAC_PACKET_FILTER bits.
pub(crate) const GMAC_PACKET_FILTER_PR: u32 = 1 << 0;
pub(crate) const GMAC_PACKET_FILTER_PM: u32 = 1 << 4;

// GMAC_RXQ_CTRL0 bits.
pub(crate) const GMAC_RX_DCB_QUEUE0_ENABLE: u32 = 0x2;

// GMAC_HW_FEATURE0 bits.
pub(crate) const GMAC_HW_FEAT_MMCSEL: u32 = 1 << 8;

// GMAC_MDIO_ADDR fields.
pub(crate) const MII_ADDR_GBUSY: u32 = 1 << 0;
pub(crate) const MII_GMAC4_WRITE: u32 = 1 << 2;
pub(crate) const MII_GMAC4_READ: u32 = 3 << 2;
pub(crate) const MII_CSR_SHIFT: u32 = 8;
pub(crate) const MII_REG_SHIFT: u32 = 16;
pub(crate) const MII_PA_SHIFT: u32 = 21;
pub(crate) const MII_DATA_MASK: u32 = 0xffff;

// GMAC_ADDR0_HIGH bits.
pub(crate) const GMAC_HI_REG_AE: u32 = 1 << 31;

// MTL operation mode bits.
pub(crate) const MTL_OP_MODE_TSF: u32 = 1 << 1;
pub(crate) const MTL_OP_MODE_TXQEN_DCB: u32 = 1 << 3;
pub(crate) const MTL_OP_MODE_TQS_SHIFT: u32 = 16;
pub(crate) const MTL_OP_MODE_RSF: u32 = 1 << 5;
pub(crate) const MTL_OP_MODE_DIS_TCP_EF: u32 = 1 << 6;
pub(crate) const MTL_OP_MODE_EHFC: u32 = 1 << 7;
pub(crate) const MTL_OP_MODE_RFA_SHIFT: u32 = 8;
pub(crate) const MTL_OP_MODE_RFD_SHIFT: u32 = 14;
pub(crate) const MTL_OP_MODE_RQS_SHIFT: u32 = 20;

// DMA_BUS_MODE bits.
pub(crate) const DMA_BUS_MODE_SFT_RESET: u32 = 1 << 0;

// DMA_SYS_BUS_MODE bits.
pub(crate) const DMA_SYS_BUS_FB: u32 = 1 << 0;
pub(crate) const DMA_SYS_BUS_AAL: u32 = 1 << 12;
pub(crate) const DMA_SYS_BUS_EAME: u32 = 1 << 11;
pub(crate) const DMA_SYS_BUS_MB: u32 = 1 << 14;
pub(crate) const DMA_AXI_BLEN_MASK: u32 = 0x7f << 1;
pub(crate) const DMA_AXI_RD_OSR_SHIFT: u32 = 16;
pub(crate) const DMA_AXI_RD_OSR_MASK: u32 = 0xf << DMA_AXI_RD_OSR_SHIFT;
pub(crate) const DMA_AXI_WR_OSR_SHIFT: u32 = 24;
pub(crate) const DMA_AXI_WR_OSR_MASK: u32 = 0xf << DMA_AXI_WR_OSR_SHIFT;

// DMA channel 0 control bits.
pub(crate) const DMA_CHAN_CTRL_PBLX8: u32 = 1 << 16;
pub(crate) const DMA_CONTROL_ST: u32 = 1 << 0;
pub(crate) const DMA_CONTROL_OSP: u32 = 1 << 4;
pub(crate) const DMA_CHAN_TX_CTRL_TXPBL_SHIFT: u32 = 16;
pub(crate) const DMA_CONTROL_SR: u32 = 1 << 0;
pub(crate) const DMA_RBSZ_SHIFT: u32 = 1;
pub(crate) const DMA_CHAN_RX_CTRL_RXPBL_SHIFT: u32 = 16;
pub(crate) const DEFAULT_DMA_PBL: u32 = 8;

// DMA channel 0 interrupt enable/status bits.
pub(crate) const DMA_CHAN_INTR_ENA_TIE: u32 = 1 << 0;
pub(crate) const DMA_CHAN_INTR_ENA_RIE: u32 = 1 << 6;
pub(crate) const DMA_CHAN_INTR_ENA_RBU: u32 = 1 << 7;
pub(crate) const DMA_CHAN_INTR_ENA_RPS: u32 = 1 << 8;
pub(crate) const DMA_CHAN_INTR_ENA_FBE: u32 = 1 << 12;
pub(crate) const DMA_CHAN_INTR_ENA_AIE_4_10: u32 = 1 << 14;
pub(crate) const DMA_CHAN_INTR_ENA_NIE_4_10: u32 = 1 << 15;
pub(crate) const DMA_CHAN_INTR_ENA_AIE_4_00: u32 = 1 << 15;
pub(crate) const DMA_CHAN_INTR_ENA_NIE_4_00: u32 = 1 << 16;

pub(crate) const DMA_CHAN_STATUS_TI: u32 = 1 << 0;
pub(crate) const DMA_CHAN_STATUS_TPS: u32 = 1 << 1;
pub(crate) const DMA_CHAN_STATUS_TBU: u32 = 1 << 2;
pub(crate) const DMA_CHAN_STATUS_RI: u32 = 1 << 6;
pub(crate) const DMA_CHAN_STATUS_RBU: u32 = 1 << 7;
pub(crate) const DMA_CHAN_STATUS_RPS: u32 = 1 << 8;
pub(crate) const DMA_CHAN_STATUS_FBE: u32 = 1 << 12;

pub(crate) const DMA_TX_IRQ_EVENTS: u32 = DMA_CHAN_STATUS_TI | DMA_CHAN_STATUS_TBU;
pub(crate) const DMA_RX_IRQ_EVENTS: u32 =
    DMA_CHAN_STATUS_RI | DMA_CHAN_STATUS_RBU | DMA_CHAN_STATUS_RPS;
pub(crate) const DMA_ERR_IRQ_EVENTS: u32 = DMA_CHAN_STATUS_TPS | DMA_CHAN_STATUS_FBE;

/// Decoded subset of `GMAC_HW_FEATURE0/1` used during initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HwFeatures {
    pub has_mmc: bool,
    pub dma_addr_bits: u32,
    pub tx_fifo_bytes: u32,
    pub rx_fifo_bytes: u32,
}

impl HwFeatures {
    pub(crate) const fn decode(feat0: u32, feat1: u32) -> Self {
        let dma_addr_bits = match (feat1 >> 14) & 0x3 {
            1 => 40,
            2 => 48,
            _ => 32,
        };
        let rx_exp = feat1 & 0x1f;
        let tx_exp = (feat1 >> 6) & 0x1f;
        let rx_fifo_bytes = if rx_exp <= 10 {
            128u32 << rx_exp
        } else {
            128u32 << 10
        };
        let tx_fifo_bytes = if tx_exp <= 10 {
            128u32 << tx_exp
        } else {
            128u32 << 10
        };
        Self {
            has_mmc: feat0 & GMAC_HW_FEAT_MMCSEL != 0,
            dma_addr_bits,
            tx_fifo_bytes,
            rx_fifo_bytes,
        }
    }

    pub(crate) const fn dma_addr_mask(self) -> u64 {
        if self.dma_addr_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << self.dma_addr_bits) - 1
        }
    }
}

/// Computes the DWMAC 4.xx `CLK_CSR` divider field for an APB/CSR clock rate.
pub const fn mdio_csr_clock_code(csr_clk_hz: u32) -> u32 {
    if csr_clk_hz < 35_000_000 {
        2 // CSR / 16 (20-35 MHz)
    } else if csr_clk_hz < 60_000_000 {
        3 // CSR / 26 (35-60 MHz)
    } else if csr_clk_hz < 100_000_000 {
        0 // CSR / 42 (60-100 MHz)
    } else if csr_clk_hz < 150_000_000 {
        1 // CSR / 62 (100-150 MHz)
    } else if csr_clk_hz < 250_000_000 {
        4 // CSR / 102 (150-250 MHz)
    } else {
        5 // CSR / 124 (250-300 MHz)
    }
}

/// Computes the DWMAC 4.xx DMA channel interrupt enable mask for `snpsver`.
pub const fn dma_irq_mask_for_version(snpsver: u8) -> u32 {
    let summaries = if snpsver >= 0x41 {
        DMA_CHAN_INTR_ENA_NIE_4_10 | DMA_CHAN_INTR_ENA_AIE_4_10
    } else {
        DMA_CHAN_INTR_ENA_NIE_4_00 | DMA_CHAN_INTR_ENA_AIE_4_00
    };
    summaries
        | DMA_CHAN_INTR_ENA_TIE
        | DMA_CHAN_INTR_ENA_RIE
        | DMA_CHAN_INTR_ENA_RBU
        | DMA_CHAN_INTR_ENA_RPS
        | DMA_CHAN_INTR_ENA_FBE
}

/// Computes `DMA_SYS_BUS_MODE` BLEN bits from Linux-style `snps,blen` entries.
pub const fn axi_blen_mask(blen: &[u32]) -> u32 {
    let mut mask = 0u32;
    let mut i = 0;
    while i < blen.len() {
        mask |= match blen[i] {
            4 => 1 << 1,
            8 => 1 << 2,
            16 => 1 << 3,
            32 => 1 << 4,
            64 => 1 << 5,
            128 => 1 << 6,
            256 => 1 << 7,
            _ => 0,
        };
        i += 1;
    }
    mask
}

/// Shared handle to a mapped DWMAC 4.xx register window.
///
/// Register ownership is partitioned across endpoints: control owns
/// `GMAC_PACKET_FILTER`, queue owners own TX/RX tail registers, and the IRQ
/// handler/control own `DMA_CHAN0_INTR_ENA` and `DMA_CHAN0_STATUS`.
#[derive(Clone)]
pub(crate) struct Registers(Arc<Mmio>);

impl Registers {
    pub(crate) fn new(mmio: Mmio) -> Self {
        Self(Arc::new(mmio))
    }

    pub(crate) fn read(&self, offset: usize) -> u32 {
        u32::from_le(self.0.read(offset))
    }

    pub(crate) fn write(&self, offset: usize, value: u32) {
        self.0.write(offset, value.to_le());
    }

    pub(crate) fn update(&self, offset: usize, clear: u32, set: u32) {
        self.write(offset, (self.read(offset) & !clear) | set);
    }

    pub(crate) fn commit(&self) {
        mbarrier::mb();
        let _ = self.read(DMA_CHAN0_INTR_ENA);
    }

    pub(crate) fn wait_clear(
        &self,
        offset: usize,
        mask: u32,
        delay: fn(Duration),
        iters: usize,
        step: Duration,
        operation: &'static str,
    ) -> Result<(), Error> {
        for _ in 0..iters {
            let value = self.read(offset);
            if value != u32::MAX && value & mask == 0 {
                return Ok(());
            }
            delay(step);
        }
        Err(Error::Timeout { operation })
    }

    pub(crate) fn read_mac_addr0(&self) -> [u8; 6] {
        let hi = self.read(GMAC_ADDR0_HIGH);
        let lo = self.read(GMAC_ADDR0_LOW);
        let lo_bytes = lo.to_le_bytes();
        let hi_bytes = hi.to_le_bytes();
        [
            lo_bytes[0],
            lo_bytes[1],
            lo_bytes[2],
            lo_bytes[3],
            hi_bytes[0],
            hi_bytes[1],
        ]
    }

    pub(crate) fn write_mac_addr0(&self, mac: [u8; 6]) {
        let hi = u32::from(mac[4]) | (u32::from(mac[5]) << 8) | GMAC_HI_REG_AE;
        let lo = u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]);
        self.write(GMAC_ADDR0_HIGH, hi);
        self.write(GMAC_ADDR0_LOW, lo);
    }

    pub(crate) fn mdio_read_c22(
        &self,
        phy_addr: u8,
        reg: u8,
        csr_code: u32,
        delay: fn(Duration),
    ) -> Result<u16, Error> {
        self.wait_clear(
            GMAC_MDIO_ADDR,
            MII_ADDR_GBUSY,
            delay,
            1000,
            Duration::from_micros(10),
            "MDIO idle",
        )?;
        let cmd = (u32::from(phy_addr & 0x1f) << MII_PA_SHIFT)
            | (u32::from(reg & 0x1f) << MII_REG_SHIFT)
            | (csr_code << MII_CSR_SHIFT)
            | MII_GMAC4_READ
            | MII_ADDR_GBUSY;
        self.write(GMAC_MDIO_DATA, 0);
        self.write(GMAC_MDIO_ADDR, cmd);
        self.wait_clear(
            GMAC_MDIO_ADDR,
            MII_ADDR_GBUSY,
            delay,
            1000,
            Duration::from_micros(10),
            "MDIO read",
        )?;
        Ok((self.read(GMAC_MDIO_DATA) & MII_DATA_MASK) as u16)
    }

    pub(crate) fn mdio_write_c22(
        &self,
        phy_addr: u8,
        reg: u8,
        value: u16,
        csr_code: u32,
        delay: fn(Duration),
    ) -> Result<(), Error> {
        self.wait_clear(
            GMAC_MDIO_ADDR,
            MII_ADDR_GBUSY,
            delay,
            1000,
            Duration::from_micros(10),
            "MDIO idle",
        )?;
        let cmd = (u32::from(phy_addr & 0x1f) << MII_PA_SHIFT)
            | (u32::from(reg & 0x1f) << MII_REG_SHIFT)
            | (csr_code << MII_CSR_SHIFT)
            | MII_GMAC4_WRITE
            | MII_ADDR_GBUSY;
        self.write(GMAC_MDIO_DATA, u32::from(value));
        self.write(GMAC_MDIO_ADDR, cmd);
        self.wait_clear(
            GMAC_MDIO_ADDR,
            MII_ADDR_GBUSY,
            delay,
            1000,
            Duration::from_micros(10),
            "MDIO write",
        )
    }

    pub(crate) fn stop_dma_and_mask(&self) {
        self.write(DMA_CHAN0_INTR_ENA, 0);
        self.write(GMAC_INT_EN, 0);
        self.update(DMA_CHAN0_TX_CONTROL, DMA_CONTROL_ST, 0);
        self.update(DMA_CHAN0_RX_CONTROL, DMA_CONTROL_SR, 0);
        self.update(GMAC_CONFIG, GMAC_CONFIG_TE | GMAC_CONFIG_RE, 0);
        self.commit();
    }

    pub(crate) fn soft_reset(&self, delay: fn(Duration)) -> Result<(), Error> {
        self.stop_dma_and_mask();
        let before = self.read(DMA_BUS_MODE);
        self.write(DMA_BUS_MODE, before | DMA_BUS_MODE_SFT_RESET);
        self.commit();
        // Fast-poll briefly for normal resets, then allow Linux's full 1s bound.
        let fast = self.wait_clear(
            DMA_BUS_MODE,
            DMA_BUS_MODE_SFT_RESET,
            delay,
            100,
            Duration::from_micros(10),
            "DMA software reset",
        );
        if fast.is_ok() {
            return Ok(());
        }
        let result = self.wait_clear(
            DMA_BUS_MODE,
            DMA_BUS_MODE_SFT_RESET,
            delay,
            1_000,
            Duration::from_millis(1),
            "DMA software reset",
        );
        if result.is_err() {
            log::warn!(
                "DWMAC DMA software reset timeout: dma_bus_mode before={before:#010x}, \
                 after={:#010x}, status={:#010x}, version={:#010x}",
                self.read(DMA_BUS_MODE),
                self.read(DMA_CHAN0_STATUS),
                self.read(GMAC_VERSION),
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hw_features_decode_addr_width_and_fifo_sizes() {
        let feats = HwFeatures::decode(GMAC_HW_FEAT_MMCSEL, (1 << 14) | (6 << 6) | 5);
        assert!(feats.has_mmc);
        assert_eq!(feats.dma_addr_bits, 40);
        assert_eq!(feats.dma_addr_mask(), (1u64 << 40) - 1);
        assert_eq!(feats.tx_fifo_bytes, 8192);
        assert_eq!(feats.rx_fifo_bytes, 4096);
    }

    #[test]
    fn irq_mask_selects_version_summary_bits() {
        let v40 = dma_irq_mask_for_version(0x40);
        assert_ne!(v40 & DMA_CHAN_INTR_ENA_NIE_4_00, 0);
        assert_ne!(v40 & DMA_CHAN_INTR_ENA_AIE_4_00, 0);
        assert_eq!(v40 & DMA_CHAN_INTR_ENA_AIE_4_10, 0);

        let v42 = dma_irq_mask_for_version(0x42);
        assert_ne!(v42 & DMA_CHAN_INTR_ENA_NIE_4_10, 0);
        assert_ne!(v42 & DMA_CHAN_INTR_ENA_AIE_4_10, 0);
        assert_eq!(v42 & DMA_CHAN_INTR_ENA_NIE_4_00, 0);
    }

    #[test]
    fn csr_clock_and_axi_blen_encodings_match_dwmac4() {
        assert_eq!(mdio_csr_clock_code(25_000_000), 2);
        assert_eq!(mdio_csr_clock_code(50_000_000), 3);
        assert_eq!(mdio_csr_clock_code(75_000_000), 0);
        assert_eq!(mdio_csr_clock_code(125_000_000), 1);
        assert_eq!(mdio_csr_clock_code(200_000_000), 4);
        assert_eq!(mdio_csr_clock_code(300_000_000), 5);
        assert_eq!(axi_blen_mask(&[0, 0, 0, 0, 16, 8, 4]), 0x0e);
    }
}
