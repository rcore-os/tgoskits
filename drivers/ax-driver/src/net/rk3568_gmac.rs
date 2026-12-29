//! Rockchip RK3568 DWMAC 4.20a FDT adapter.

use alloc::{format, vec::Vec};

use dwmac::{
    AxiConfig, DWMAC_MIN_MMIO_SIZE, Dwmac, DwmacConfig, axi_blen_mask, is_valid_unicast_mac,
};
use fdt_edit::Phandle;
use log::{info, warn};
use rdrive::{
    probe::{
        OnProbeError,
        fdt::{NodeType, ResourcePrepareConfig},
    },
    register::{FdtInfo, ProbeFdt},
};

use crate::{BindingInfo, binding_irq_from_named_fdt_interrupt, net::PlatformDeviceNet};

const DRIVER_NAME: &str = "rk3568-gmac";
const RK3568_GMAC0_BASE: u64 = 0xfe2a_0000;
const RK3568_GMAC1_BASE: u64 = 0xfe01_0000;
const RK3568_GRF_MIN_SIZE: usize = 0x0390;

// RK3568 SYS_GRF GMAC control register offsets (matches Linux dwmac-rk.c).
const RK3568_GRF_GMAC0_CON0: usize = 0x0380;
const RK3568_GRF_GMAC0_CON1: usize = 0x0384;
const RK3568_GRF_GMAC1_CON0: usize = 0x0388;
const RK3568_GRF_GMAC1_CON1: usize = 0x038c;

const GRF_PHY_INTF_SEL_MASK: u16 = 0x0070;
const GRF_PHY_INTF_SEL_SHIFT: u32 = 4;
const GRF_PHY_INTF_RGMII: u16 = 1;
const GRF_PHY_INTF_RMII: u16 = 4;
const GRF_RXCLK_DLY_ENABLE: u32 = (1 << 1) | (1 << 17);
const GRF_TXCLK_DLY_ENABLE: u32 = (1 << 0) | (1 << 16);
const GRF_RX_DL_MASK: u16 = 0x7f00;
const GRF_RX_DL_SHIFT: u32 = 8;
const GRF_TX_DL_MASK: u16 = 0x007f;

const DEFAULT_TX_DELAY: u32 = 0x30;
const DEFAULT_RX_DELAY: u32 = 0x10;
const DEFAULT_CSR_CLK_HZ: u32 = 150_000_000;

crate::model_register!(
    name: "Rockchip RK3568 GMAC Network",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["rockchip,rk3568-gmac"],
        on_probe: probe_fdt,
    }],
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhyMode {
    Rgmii,
    RgmiiId,
    RgmiiRxId,
    RgmiiTxId,
    Rmii,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GrfGmacRegs {
    con0: usize,
    con1: usize,
}

fn probe_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let info = probe.info();
    let node_name = info.node.name();
    let reg = info.node.regs().into_iter().next().ok_or_else(|| {
        OnProbeError::other(format!("[{node_name}] has no GMAC register aperture"))
    })?;
    let mmio_size = reg
        .size
        .and_then(|size| usize::try_from(size).ok())
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] has invalid GMAC reg size")))?;
    if mmio_size < DWMAC_MIN_MMIO_SIZE {
        return Err(OnProbeError::other(format!(
            "[{node_name}] GMAC aperture too small: {mmio_size:#x} < {DWMAC_MIN_MMIO_SIZE:#x}"
        )));
    }
    let gmac_id = rk3568_gmac_id(reg.address).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{node_name}] unrecognized RK3568 GMAC base {:#x}",
            reg.address
        ))
    })?;

    let mac_irq = binding_irq_from_named_fdt_interrupt(&info.node, "macirq")?
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] is missing macirq")))?;
    let binding = BindingInfo::with_binding_irq(Some(mac_irq));

    let phy_mode = parse_phy_mode(info.node)?;
    let tx_delay = info
        .node
        .as_node()
        .get_property("tx_delay")
        .and_then(|p| p.get_u32())
        .unwrap_or(DEFAULT_TX_DELAY);
    let rx_delay = info
        .node
        .as_node()
        .get_property("rx_delay")
        .and_then(|p| p.get_u32())
        .unwrap_or(DEFAULT_RX_DELAY);
    let phy_addr = parse_phy_addr(info);
    let mac_address = parse_fdt_mac(info.node);
    let axi = parse_axi_config(info);

    let resources = info.prepare_resources(
        ResourcePrepareConfig::default()
            .with_optional_clock_providers()
            .with_named_clock_rate("aclk_mac")
            .with_named_clock_rate("pclk_mac"),
    )?;
    let csr_clk_hz = resources
        .clock_rate("pclk_mac")
        .or_else(|| resources.clock_rate("aclk_mac"))
        .and_then(|hz| u32::try_from(hz).ok())
        .filter(|&hz| hz >= 20_000_000)
        .unwrap_or(DEFAULT_CSR_CLK_HZ);

    configure_grf(info, gmac_id, phy_mode, tx_delay, rx_delay)?;

    let mmio_addr = usize::try_from(reg.address).map_err(|_| {
        OnProbeError::other(format!(
            "[{node_name}] GMAC address out of range: {:#x}",
            reg.address
        ))
    })?;
    let dma = axklib::dma::device(dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        crate::binding_resolver::dma_coherency_from_fdt(info),
        dma_api::DmaConstraints::new(u64::MAX),
    ));
    let device = Dwmac::new(
        mmio_addr,
        mmio_size,
        dma,
        axklib::mmio::op(),
        axklib::time::busy_wait,
        DwmacConfig {
            csr_clk_hz,
            phy_addr,
            mac_address,
            axi,
            wait_for_link: true,
        },
    )
    .map_err(|err| OnProbeError::other(format!("[{node_name}] DWMAC init failed: {err}")))?;

    let link = device.link_status();
    if matches!(
        phy_mode,
        PhyMode::Rgmii | PhyMode::RgmiiId | PhyMode::RgmiiRxId | PhyMode::RgmiiTxId
    ) && let Some(speed_clk) = info.find_optional_clock_line_by_name("clk_mac_speed")?
        && let Err(err) = speed_clk.set_rate(link.speed.rgmii_clock_hz())
    {
        warn!("[{node_name}] failed to update clk_mac_speed: {err:?}");
    }

    if !link.up {
        warn!(
            "[{node_name}] link is down after init (phy={})",
            link.phy_addr
        );
    } else {
        info!(
            "[{node_name}] link up: speed={:?}, full_duplex={}, mac={:02x?}",
            link.speed,
            link.full_duplex,
            device.mac_address()
        );
    }

    let dma = device.dma();
    probe
        .into_platform_device()
        .register_net_with_info(DRIVER_NAME, device, dma, binding)
}

fn configure_grf(
    info: &FdtInfo<'_>,
    gmac_id: usize,
    phy_mode: PhyMode,
    tx_delay: u32,
    rx_delay: u32,
) -> Result<(), OnProbeError> {
    let node_name = info.node.name();
    let grf_phandle = info
        .node
        .as_node()
        .get_property("rockchip,grf")
        .and_then(|prop| prop.get_u32())
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] missing rockchip,grf")))?;
    let grf_node = info
        .get_by_phandle(Phandle::from(grf_phandle))
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] rockchip,grf not found")))?;
    let grf_reg = grf_node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] GRF node has no reg")))?;
    let grf_size = grf_reg
        .size
        .and_then(|s| usize::try_from(s).ok())
        .unwrap_or(RK3568_GRF_MIN_SIZE);
    if grf_size < RK3568_GRF_MIN_SIZE {
        return Err(OnProbeError::other(format!(
            "[{node_name}] GRF aperture too small: {grf_size:#x}"
        )));
    }
    let grf_addr = usize::try_from(grf_reg.address)
        .map_err(|_| OnProbeError::other(format!("[{node_name}] GRF address out of range")))?;
    let grf = axklib::mmio::ioremap(grf_addr.into(), grf_size)
        .map_err(|err| OnProbeError::other(format!("[{node_name}] GRF map failed: {err}")))?;

    let regs = grf_gmac_regs(gmac_id)
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] invalid GMAC id {gmac_id}")))?;
    let (con0_val, con1_val) = encode_rk3568_grf(phy_mode, tx_delay, rx_delay);
    grf.write(regs.con1, con1_val.to_le());
    if let Some(con0) = con0_val {
        grf.write(regs.con0, con0.to_le());
    }
    let _ = grf.read::<u32>(regs.con1);
    Ok(())
}

fn parse_phy_mode(node: NodeType<'_>) -> Result<PhyMode, OnProbeError> {
    let raw = node
        .as_node()
        .get_property("phy-mode")
        .or_else(|| node.as_node().get_property("phy-connection-type"))
        .and_then(|prop| prop.as_str())
        .unwrap_or("rgmii");
    match raw {
        "rgmii" => Ok(PhyMode::Rgmii),
        "rgmii-id" => Ok(PhyMode::RgmiiId),
        "rgmii-rxid" => Ok(PhyMode::RgmiiRxId),
        "rgmii-txid" => Ok(PhyMode::RgmiiTxId),
        "rmii" => Ok(PhyMode::Rmii),
        other => Err(OnProbeError::other(format!(
            "[{}] unsupported phy-mode {other}",
            node.name()
        ))),
    }
}

fn parse_phy_addr(info: &FdtInfo<'_>) -> Option<u8> {
    let phandle = info
        .node
        .as_node()
        .get_property("phy-handle")
        .and_then(|prop| prop.get_u32())?;
    let phy_node = info.get_by_phandle(Phandle::from(phandle))?;
    let addr = phy_node.as_node().get_property("reg")?.get_u32()?;
    (addr < 32).then_some(addr as u8)
}

fn parse_fdt_mac(node: NodeType<'_>) -> Option<[u8; 6]> {
    for prop_name in ["mac-address", "local-mac-address"] {
        let Some(prop) = node.as_node().get_property(prop_name) else {
            continue;
        };
        let Ok(bytes): Result<[u8; 6], _> = prop.data.as_slice().try_into() else {
            continue;
        };
        if is_valid_unicast_mac(bytes) {
            return Some(bytes);
        }
    }
    None
}

fn parse_axi_config(info: &FdtInfo<'_>) -> AxiConfig {
    let mut cfg = AxiConfig {
        mixed_burst: info
            .node
            .as_node()
            .get_property("snps,mixed-burst")
            .is_some(),
        ..AxiConfig::default()
    };
    let Some(phandle) = info
        .node
        .as_node()
        .get_property("snps,axi-config")
        .and_then(|prop| prop.get_u32())
    else {
        return cfg;
    };
    let Some(axi_node) = info.get_by_phandle(Phandle::from(phandle)) else {
        return cfg;
    };
    let node = axi_node.as_node();
    if let Some(wr) = node
        .get_property("snps,wr_osr_lmt")
        .and_then(|p| p.get_u32())
    {
        cfg.wr_osr_limit = wr.min(0xf) as u8;
    }
    if let Some(rd) = node
        .get_property("snps,rd_osr_lmt")
        .and_then(|p| p.get_u32())
    {
        cfg.rd_osr_limit = rd.min(0xf) as u8;
    }
    if let Some(prop) = node.get_property("snps,blen") {
        let blen: Vec<u32> = prop.get_u32_iter().collect();
        let mask = axi_blen_mask(&blen);
        if mask != 0 {
            cfg.blen_mask = mask;
        }
    }
    if node.get_property("snps,fb").is_some() {
        cfg.fixed_burst = true;
    }
    cfg
}

const fn rk3568_gmac_id(base: u64) -> Option<usize> {
    match base {
        RK3568_GMAC0_BASE => Some(0),
        RK3568_GMAC1_BASE => Some(1),
        _ => None,
    }
}

const fn grf_gmac_regs(id: usize) -> Option<GrfGmacRegs> {
    match id {
        0 => Some(GrfGmacRegs {
            con0: RK3568_GRF_GMAC0_CON0,
            con1: RK3568_GRF_GMAC0_CON1,
        }),
        1 => Some(GrfGmacRegs {
            con0: RK3568_GRF_GMAC1_CON0,
            con1: RK3568_GRF_GMAC1_CON1,
        }),
        _ => None,
    }
}

const fn grf_wm16(mask: u16, shifted_val: u16) -> u32 {
    ((mask as u32) << 16) | ((shifted_val & mask) as u32)
}

const fn encode_rk3568_grf(phy_mode: PhyMode, tx_delay: u32, rx_delay: u32) -> (Option<u32>, u32) {
    let (intf_sel, delays) = match phy_mode {
        PhyMode::Rgmii => (GRF_PHY_INTF_RGMII, Some((tx_delay, rx_delay))),
        PhyMode::RgmiiId => (GRF_PHY_INTF_RGMII, Some((0, 0))),
        PhyMode::RgmiiRxId => (GRF_PHY_INTF_RGMII, Some((tx_delay, 0))),
        PhyMode::RgmiiTxId => (GRF_PHY_INTF_RGMII, Some((0, rx_delay))),
        PhyMode::Rmii => (GRF_PHY_INTF_RMII, None),
    };
    let mut con1 = grf_wm16(GRF_PHY_INTF_SEL_MASK, intf_sel << GRF_PHY_INTF_SEL_SHIFT);
    let con0 = if let Some((tx, rx)) = delays {
        con1 |= GRF_RXCLK_DLY_ENABLE | GRF_TXCLK_DLY_ENABLE;
        let rx_field = ((rx as u16) << GRF_RX_DL_SHIFT) & GRF_RX_DL_MASK;
        let tx_field = (tx as u16) & GRF_TX_DL_MASK;
        Some(grf_wm16(GRF_RX_DL_MASK, rx_field) | grf_wm16(GRF_TX_DL_MASK, tx_field))
    } else {
        None
    };
    (con0, con1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rk3568_gmac_id_and_grf_offsets_match_dts() {
        assert_eq!(rk3568_gmac_id(0xfe2a_0000), Some(0));
        assert_eq!(rk3568_gmac_id(0xfe01_0000), Some(1));
        assert_eq!(rk3568_gmac_id(0x1000_0000), None);
        assert_eq!(
            grf_gmac_regs(0),
            Some(GrfGmacRegs {
                con0: 0x0380,
                con1: 0x0384,
            })
        );
        assert_eq!(
            grf_gmac_regs(1),
            Some(GrfGmacRegs {
                con0: 0x0388,
                con1: 0x038c,
            })
        );
    }

    #[test]
    fn grf_encoding_matches_dwmac_rk_for_rgmii_and_rmii() {
        let (con0, con1) = encode_rk3568_grf(PhyMode::Rgmii, 0x3e, 0x32);
        assert_eq!(con0, Some(0x7f7f_323e));
        assert_eq!(con1, 0x0073_0013);

        let (con0_id, con1_id) = encode_rk3568_grf(PhyMode::RgmiiId, 0x3e, 0x32);
        assert_eq!(con0_id, Some(0x7f7f_0000));
        assert_eq!(con1_id, 0x0073_0013);

        let (con0_rmii, con1_rmii) = encode_rk3568_grf(PhyMode::Rmii, 0x3e, 0x32);
        assert_eq!(con0_rmii, None);
        assert_eq!(con1_rmii, 0x0070_0040);
    }
}
