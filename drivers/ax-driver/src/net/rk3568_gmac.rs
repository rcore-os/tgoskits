//! Rockchip RK3568 DWMAC 4.20a FDT adapter.

use alloc::{format, string::String, vec::Vec};
use core::time::Duration;

use dwmac::{
    AxiConfig, DWMAC_MIN_MMIO_SIZE, Dwmac, DwmacConfig, axi_blen_mask, is_valid_unicast_mac,
};
use fdt_edit::Phandle;
use log::{info, warn};
use mmio_api::Mmio;
use rdrive::{
    probe::{
        OnProbeError,
        fdt::{NodeType, ResourcePrepareConfig, clock_lines},
    },
    register::{FdtInfo, ProbeFdt},
};

use crate::{BindingInfo, binding_irq_from_named_fdt_interrupt, net::register_net};

const DRIVER_NAME: &str = "rk3568-gmac";
const RK3568_GMAC0_BASE: u64 = 0xfe2a_0000;
const RK3568_GMAC1_BASE: u64 = 0xfe01_0000;
const RK3568_GRF_MIN_SIZE: usize = 0x0390;
const RK3568_CRU_MIN_SIZE: usize = 0x0500;
const RK3568_GPIO_MIN_SIZE: usize = 0x0010;

// RK3568 SYS_GRF GMAC and pin-routing register offsets (matches Linux dwmac-rk.c / pinctrl-rockchip.c).
const RK3568_GRF_IOFUNC_SEL0: usize = 0x0300;
const RK3568_GRF_GMAC0_CON0: usize = 0x0380;
const RK3568_GRF_GMAC0_CON1: usize = 0x0384;
const RK3568_GRF_GMAC1_CON0: usize = 0x0388;
const RK3568_GRF_GMAC1_CON1: usize = 0x038c;
const GRF_GMAC1_IOMUX_SEL_BIT: u32 = 8;

// RK3568 CRU register offsets (matches Linux clk-rk3568.c / dt-bindings/clock/rk3568-cru.h).
const CRU_CLKSEL_CON30: usize = 0x0100 + 30 * 4;
const CRU_CLKSEL_CON31: usize = 0x0100 + 31 * 4;
const CRU_CLKSEL_CON32: usize = 0x0100 + 32 * 4;
const CRU_CLKSEL_CON33: usize = 0x0100 + 33 * 4;
const CRU_CLKGATE_CON14: usize = 0x0300 + 14 * 4;
const CRU_CLKGATE_CON15: usize = 0x0300 + 15 * 4;
const CRU_CLKGATE_CON16: usize = 0x0300 + 16 * 4;
const CRU_CLKGATE_CON17: usize = 0x0300 + 17 * 4;
const CRU_SOFTRST_CON13: usize = 0x0400 + 13 * 4;
const CRU_SOFTRST_CON14: usize = 0x0400 + 14 * 4;

const CRU_SCLK_GMAC0: u32 = 386;
const CRU_SCLK_GMAC0_RGMII_SPEED: u32 = 387;
const CRU_SCLK_GMAC0_RMII_SPEED: u32 = 388;
const CRU_SCLK_GMAC0_RX_TX: u32 = 389;
const CRU_SCLK_GMAC1: u32 = 390;
const CRU_SCLK_GMAC1_RGMII_SPEED: u32 = 391;
const CRU_SCLK_GMAC1_RMII_SPEED: u32 = 392;
const CRU_SCLK_GMAC1_RX_TX: u32 = 393;

const CRU_GMAC_RX_TX_MASK: u32 = 0x3;
const CRU_GMAC_CLK_SEL_SHIFT: u32 = 2;
const CRU_GMAC_CLK_SEL_MASK: u32 = 0x1 << CRU_GMAC_CLK_SEL_SHIFT;
const CRU_GMAC_ROUTING_MASK: u32 = CRU_GMAC_RX_TX_MASK | CRU_GMAC_CLK_SEL_MASK;

// Rockchip GPIO bank register offsets (SWPORT_DR and SWPORT_DDR).
const GPIO_SWPORT_DR_L: usize = 0x00;
const GPIO_SWPORT_DR_H: usize = 0x04;
const GPIO_SWPORT_DDR_L: usize = 0x08;
const GPIO_SWPORT_DDR_H: usize = 0x0c;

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
const DEFAULT_PHY_RESET_ASSERT_US: u32 = 20_000;
const DEFAULT_PHY_RESET_POST_US: u32 = 100_000;
const CLOCK_SETTLE_DELAY: Duration = Duration::from_millis(5);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CruGmacRegs {
    bus_clksel: usize,
    mac_clksel: usize,
    bus_clkgate: usize,
    mac_clkgate: usize,
    softrst: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GmacClockRouting {
    rx_tx_sel: u32,
    external_clkin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClockSpec {
    phandle: Phandle,
    selector: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhyResetSpec {
    gpio_phandle: Phandle,
    pin: u32,
    active_low: bool,
    delays_us: [u32; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HardwareDiag {
    bus_clksel: u32,
    mac_clksel: u32,
    bus_clkgate: u32,
    mac_clkgate: u32,
    softrst: u32,
    grf_con0: u32,
    grf_con1: u32,
    iofunc_sel0: u32,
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
    let clock_input = parse_clock_input(info.node);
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
    let phy_reset = parse_phy_reset(info.node);
    let routing = parse_gmac_clock_routing(info, gmac_id, phy_mode, clock_input)?;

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

    let cru = map_cru(info)?;
    let cru_regs = cru_gmac_regs(gmac_id)
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] invalid GMAC id {gmac_id}")))?;
    configure_cru_routing(&cru, cru_regs, routing);
    if is_rgmii(phy_mode)
        && let Some(speed_clk) = info.find_optional_clock_line_by_name("clk_mac_speed")?
        && let Err(err) = speed_clk.set_rate(125_000_000)
    {
        warn!("[{node_name}] failed to initialize clk_mac_speed to 125MHz: {err:?}");
    }
    axklib::time::busy_wait(CLOCK_SETTLE_DELAY);

    let grf = map_grf(info)?;
    let grf_regs = grf_gmac_regs(gmac_id)
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] invalid GMAC id {gmac_id}")))?;
    configure_grf(&grf, grf_regs, phy_mode, tx_delay, rx_delay);
    apply_default_pinctrl(info, &grf)?;

    if let Some(reset) = phy_reset {
        reset_phy_via_gpio(info, &grf, reset)?;
    } else {
        info!("[{node_name}] no snps,reset-gpio property; skipping PHY hard reset");
    }

    let before_diag = snapshot_hw_diag(&cru, cru_regs, &grf, grf_regs);
    info!(
        "[{node_name}] pre-init: phy_mode={phy_mode:?} clk_in={} routing=(rx_tx={},ext={}) \
         csr_hz={csr_clk_hz} clksel=({:#x},{:#x}) clkgate=({:#x},{:#x}) softrst={:#x} \
         grf=({:#x},{:#x}) iofunc={:#x}",
        clock_input,
        routing.rx_tx_sel,
        routing.external_clkin,
        before_diag.bus_clksel,
        before_diag.mac_clksel,
        before_diag.bus_clkgate,
        before_diag.mac_clkgate,
        before_diag.softrst,
        before_diag.grf_con0,
        before_diag.grf_con1,
        before_diag.iofunc_sel0,
    );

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
    let init_start_ns = axklib::time::monotonic_nanos();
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
    .map_err(|err| {
        let elapsed_us = axklib::time::monotonic_nanos().saturating_sub(init_start_ns) / 1_000;
        let after_diag = snapshot_hw_diag(&cru, cru_regs, &grf, grf_regs);
        OnProbeError::other(format!(
            "[{node_name}] DWMAC init failed after {elapsed_us}us: {err} (clksel=({:#x},{:#x}) \
             clkgate=({:#x},{:#x}) softrst={:#x} grf=({:#x},{:#x}) iofunc={:#x})",
            after_diag.bus_clksel,
            after_diag.mac_clksel,
            after_diag.bus_clkgate,
            after_diag.mac_clkgate,
            after_diag.softrst,
            after_diag.grf_con0,
            after_diag.grf_con1,
            after_diag.iofunc_sel0,
        ))
    })?;

    let link = device.link_status();
    if is_rgmii(phy_mode)
        && let Some(speed_clk) = info.find_optional_clock_line_by_name("clk_mac_speed")?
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
    register_net(
        probe.into_platform_device(),
        DRIVER_NAME,
        device,
        dma,
        binding,
        None,
    )
}

fn map_grf(info: &FdtInfo<'_>) -> Result<Mmio, OnProbeError> {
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
    map_node_mmio(grf_node, RK3568_GRF_MIN_SIZE, "GRF")
}

fn map_cru(info: &FdtInfo<'_>) -> Result<Mmio, OnProbeError> {
    let node_name = info.node.name();
    let cru_ref = info
        .find_clk_by_name("stmmaceth")
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] missing stmmaceth clock")))?;
    let cru_node = info
        .get_by_phandle(cru_ref.phandle)
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] CRU provider not found")))?;
    map_node_mmio(cru_node, RK3568_CRU_MIN_SIZE, "CRU")
}

fn map_node_mmio(node: NodeType<'_>, min_size: usize, label: &str) -> Result<Mmio, OnProbeError> {
    let node_name = node.name();
    let reg = node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{node_name}] {label} node has no reg")))?;
    let size = reg
        .size
        .and_then(|s| usize::try_from(s).ok())
        .unwrap_or(min_size);
    if size < min_size {
        return Err(OnProbeError::other(format!(
            "[{node_name}] {label} aperture too small: {size:#x} < {min_size:#x}"
        )));
    }
    let addr = usize::try_from(reg.address)
        .map_err(|_| OnProbeError::other(format!("[{node_name}] {label} address out of range")))?;
    axklib::mmio::ioremap(addr.into(), size)
        .map_err(|err| OnProbeError::other(format!("[{node_name}] {label} map failed: {err}")))
}

fn configure_cru_routing(cru: &Mmio, regs: CruGmacRegs, routing: GmacClockRouting) {
    let val = encode_cru_gmac_routing(routing);
    cru.write(regs.mac_clksel, val.to_le());
    let _ = cru.read::<u32>(regs.mac_clksel);
}

fn configure_grf(grf: &Mmio, regs: GrfGmacRegs, phy_mode: PhyMode, tx_delay: u32, rx_delay: u32) {
    let (con0_val, con1_val) = encode_rk3568_grf(phy_mode, tx_delay, rx_delay);
    grf.write(regs.con1, con1_val.to_le());
    if let Some(con0) = con0_val {
        grf.write(regs.con0, con0.to_le());
    }
    let _ = grf.read::<u32>(regs.con1);
}

fn apply_default_pinctrl(info: &FdtInfo<'_>, grf: &Mmio) -> Result<(), OnProbeError> {
    let node_name = info.node.name();
    let Some(pinctrl_prop) = info.node.as_node().get_property("pinctrl-0") else {
        return Ok(());
    };
    let mut configured = 0usize;
    for phandle in pinctrl_prop.get_u32_iter().map(Phandle::from) {
        let Some(group) = info.get_by_phandle(phandle) else {
            return Err(OnProbeError::other(format!(
                "[{node_name}] pinctrl-0 phandle {phandle:?} not found"
            )));
        };
        let Some(pins) = group.as_node().get_property("rockchip,pins") else {
            continue;
        };
        let cells: Vec<u32> = pins.get_u32_iter().collect();
        let (pins, tail) = cells.as_chunks::<4>();
        if !tail.is_empty() {
            return Err(OnProbeError::other(format!(
                "[{node_name}] pinctrl node [{}] has malformed rockchip,pins length {}",
                group.name(),
                cells.len()
            )));
        }
        for &[bank, pin, mux, _] in pins {
            if bank == 0 {
                warn!("[{node_name}] skipping PMU-domain pinctrl pin gpio{bank}_{pin} mux={mux}");
                continue;
            }
            write_rk3568_sys_grf_iomux(grf, bank, pin, mux)
                .map_err(|msg| OnProbeError::other(format!("[{node_name}] pinctrl {msg}")))?;
            if let Some(route_val) = rk3568_gmac_mux_route(bank, pin, mux) {
                grf.write(RK3568_GRF_IOFUNC_SEL0, route_val.to_le());
            }
            configured += 1;
        }
    }
    let _ = grf.read::<u32>(RK3568_GRF_IOFUNC_SEL0);
    info!("[{node_name}] applied {configured} SYS_GRF pinctrl mux entries");
    Ok(())
}

fn reset_phy_via_gpio(
    info: &FdtInfo<'_>,
    grf: &Mmio,
    spec: PhyResetSpec,
) -> Result<(), OnProbeError> {
    let node_name = info.node.name();
    let gpio_node = info.get_by_phandle(spec.gpio_phandle).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{node_name}] snps,reset-gpio controller {:?} not found",
            spec.gpio_phandle
        ))
    })?;
    let bank = parse_gpio_bank_index(gpio_node.name()).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{node_name}] cannot determine GPIO bank index from [{}]",
            gpio_node.name()
        ))
    })?;
    if spec.pin >= 32 {
        return Err(OnProbeError::other(format!(
            "[{node_name}] invalid reset GPIO pin gpio{bank}_{}",
            spec.pin
        )));
    }
    if bank == 0 {
        return Err(OnProbeError::other(format!(
            "[{node_name}] PMU GPIO0 PHY reset pin gpio0_{} is unsupported",
            spec.pin
        )));
    }

    // Enable the GPIO bank clocks through the resource API before touching MMIO.
    for clock in clock_lines(gpio_node)? {
        clock.enable()?;
    }

    write_rk3568_sys_grf_iomux(grf, bank, spec.pin, 0)
        .map_err(|msg| OnProbeError::other(format!("[{node_name}] PHY reset {msg}")))?;
    let gpio = map_node_mmio(gpio_node, RK3568_GPIO_MIN_SIZE, "GPIO")?;

    let [pre_us, assert_us, post_us] = spec.delays_us;
    let start_ns = axklib::time::monotonic_nanos();
    if pre_us != 0 {
        axklib::time::busy_wait(Duration::from_micros(u64::from(pre_us)));
    }
    // Active-low reset drives 0 to assert and 1 to release.
    let assert_level = !spec.active_low;
    let release_level = spec.active_low;
    write_gpio_pin_masked(
        &gpio,
        GPIO_SWPORT_DR_L,
        GPIO_SWPORT_DR_H,
        spec.pin,
        assert_level,
    );
    write_gpio_pin_masked(&gpio, GPIO_SWPORT_DDR_L, GPIO_SWPORT_DDR_H, spec.pin, true);
    let _ = gpio.read::<u32>(GPIO_SWPORT_DR_H);
    if assert_us != 0 {
        axklib::time::busy_wait(Duration::from_micros(u64::from(assert_us)));
    }
    write_gpio_pin_masked(
        &gpio,
        GPIO_SWPORT_DR_L,
        GPIO_SWPORT_DR_H,
        spec.pin,
        release_level,
    );
    let _ = gpio.read::<u32>(GPIO_SWPORT_DR_H);
    if post_us != 0 {
        axklib::time::busy_wait(Duration::from_micros(u64::from(post_us)));
    }
    let elapsed_us = axklib::time::monotonic_nanos().saturating_sub(start_ns) / 1_000;
    info!(
        "[{node_name}] PHY reset via gpio{bank}_{} (active_low={}) \
         delays=({pre_us},{assert_us},{post_us})us elapsed={elapsed_us}us",
        spec.pin, spec.active_low
    );
    Ok(())
}

fn write_rk3568_sys_grf_iomux(grf: &Mmio, bank: u32, pin: u32, mux: u32) -> Result<(), String> {
    let Some((offset, value)) = encode_rk3568_sys_grf_iomux(bank, pin, mux) else {
        return Err(format!("invalid SYS_GRF pin gpio{bank}_{pin} mux={mux}"));
    };
    grf.write(offset, value.to_le());
    Ok(())
}

fn write_gpio_pin_masked(gpio: &Mmio, low_offset: usize, high_offset: usize, pin: u32, high: bool) {
    let (offset, value) = encode_gpio_hiword_bit(low_offset, high_offset, pin, high);
    gpio.write(offset, value.to_le());
}

fn snapshot_hw_diag(
    cru: &Mmio,
    cru_regs: CruGmacRegs,
    grf: &Mmio,
    grf_regs: GrfGmacRegs,
) -> HardwareDiag {
    HardwareDiag {
        bus_clksel: u32::from_le(cru.read(cru_regs.bus_clksel)),
        mac_clksel: u32::from_le(cru.read(cru_regs.mac_clksel)),
        bus_clkgate: u32::from_le(cru.read(cru_regs.bus_clkgate)),
        mac_clkgate: u32::from_le(cru.read(cru_regs.mac_clkgate)),
        softrst: u32::from_le(cru.read(cru_regs.softrst)),
        grf_con0: u32::from_le(grf.read(grf_regs.con0)),
        grf_con1: u32::from_le(grf.read(grf_regs.con1)),
        iofunc_sel0: u32::from_le(grf.read(RK3568_GRF_IOFUNC_SEL0)),
    }
}

fn parse_clock_input(node: NodeType<'_>) -> bool {
    node.as_node()
        .get_property("clock_in_out")
        .and_then(|prop| prop.as_str())
        != Some("output")
}

fn parse_gmac_clock_routing(
    info: &FdtInfo<'_>,
    gmac_id: usize,
    phy_mode: PhyMode,
    clock_input: bool,
) -> Result<GmacClockRouting, OnProbeError> {
    let mut routing = GmacClockRouting {
        rx_tx_sel: if phy_mode == PhyMode::Rmii { 1 } else { 0 },
        external_clkin: clock_input,
    };
    let cru_phandle = info.find_clk_by_name("stmmaceth").map(|clk| clk.phandle);
    let assigned = parse_clock_spec_list(info, "assigned-clocks")?;
    let parents = parse_clock_spec_list(info, "assigned-clock-parents")?;
    let (sclk_gmac, sclk_rgmii, sclk_rmii, sclk_rx_tx) = if gmac_id == 0 {
        (
            CRU_SCLK_GMAC0,
            CRU_SCLK_GMAC0_RGMII_SPEED,
            CRU_SCLK_GMAC0_RMII_SPEED,
            CRU_SCLK_GMAC0_RX_TX,
        )
    } else {
        (
            CRU_SCLK_GMAC1,
            CRU_SCLK_GMAC1_RGMII_SPEED,
            CRU_SCLK_GMAC1_RMII_SPEED,
            CRU_SCLK_GMAC1_RX_TX,
        )
    };

    for (clock, parent) in assigned.into_iter().zip(parents) {
        if Some(clock.phandle) != cru_phandle {
            continue;
        }
        match clock.selector {
            Some(sel) if sel == sclk_rx_tx => {
                if Some(parent.phandle) == cru_phandle {
                    match parent.selector {
                        Some(p) if p == sclk_rgmii => routing.rx_tx_sel = 0,
                        Some(p) if p == sclk_rmii => routing.rx_tx_sel = 1,
                        _ => {}
                    }
                }
            }
            Some(sel) if sel == sclk_gmac => {
                routing.external_clkin = Some(parent.phandle) != cru_phandle;
            }
            _ => {}
        }
    }
    Ok(routing)
}

fn parse_clock_spec_list(
    info: &FdtInfo<'_>,
    prop_name: &str,
) -> Result<Vec<ClockSpec>, OnProbeError> {
    let node_name = info.node.name();
    let Some(prop) = info.node.as_node().get_property(prop_name) else {
        return Ok(Vec::new());
    };
    let cells: Vec<u32> = prop.get_u32_iter().collect();
    let mut specs = Vec::new();
    let mut idx = 0;
    while idx < cells.len() {
        let phandle = Phandle::from(cells[idx]);
        idx += 1;
        let provider = info.get_by_phandle(phandle).ok_or_else(|| {
            OnProbeError::other(format!(
                "[{node_name}] {prop_name} provider {phandle:?} not found"
            ))
        })?;
        let ncells = provider
            .as_node()
            .get_property("#clock-cells")
            .and_then(|p| p.get_u32())
            .ok_or_else(|| {
                OnProbeError::other(format!(
                    "[{node_name}] {prop_name} provider [{}] missing #clock-cells",
                    provider.name()
                ))
            })? as usize;
        if idx + ncells > cells.len() {
            return Err(OnProbeError::other(format!(
                "[{node_name}] {prop_name} truncated for provider [{}]",
                provider.name()
            )));
        }
        let selector = (ncells > 0).then(|| cells[idx]);
        idx += ncells;
        specs.push(ClockSpec { phandle, selector });
    }
    Ok(specs)
}

fn parse_phy_reset(node: NodeType<'_>) -> Option<PhyResetSpec> {
    let fdt_node = node.as_node();
    let prop = fdt_node.get_property("snps,reset-gpio")?;
    let cells: Vec<u32> = prop.get_u32_iter().collect();
    if cells.len() < 3 {
        warn!(
            "[{}] ignoring malformed snps,reset-gpio with {} cells",
            node.name(),
            cells.len()
        );
        return None;
    }
    let active_low =
        fdt_node.get_property("snps,reset-active-low").is_some() || (cells[2] & 1 != 0);
    let mut delays_us = [0, DEFAULT_PHY_RESET_ASSERT_US, DEFAULT_PHY_RESET_POST_US];
    if let Some(delay_prop) = fdt_node.get_property("snps,reset-delays-us") {
        let parsed: Vec<u32> = delay_prop.get_u32_iter().collect();
        if parsed.len() >= 3 {
            delays_us = [parsed[0], parsed[1], parsed[2]];
        }
    }
    Some(PhyResetSpec {
        gpio_phandle: Phandle::from(cells[0]),
        pin: cells[1],
        active_low,
        delays_us,
    })
}

fn parse_gpio_bank_index(node_name: &str) -> Option<u32> {
    let rest = node_name.strip_prefix("gpio")?;
    let digits = rest.split('@').next()?;
    if digits.is_empty() {
        return None;
    }
    let bank = digits.parse::<u32>().ok()?;
    (bank <= 4).then_some(bank)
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

const fn is_rgmii(phy_mode: PhyMode) -> bool {
    matches!(
        phy_mode,
        PhyMode::Rgmii | PhyMode::RgmiiId | PhyMode::RgmiiRxId | PhyMode::RgmiiTxId
    )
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

const fn cru_gmac_regs(id: usize) -> Option<CruGmacRegs> {
    match id {
        0 => Some(CruGmacRegs {
            bus_clksel: CRU_CLKSEL_CON30,
            mac_clksel: CRU_CLKSEL_CON31,
            bus_clkgate: CRU_CLKGATE_CON14,
            mac_clkgate: CRU_CLKGATE_CON15,
            softrst: CRU_SOFTRST_CON13,
        }),
        1 => Some(CruGmacRegs {
            bus_clksel: CRU_CLKSEL_CON32,
            mac_clksel: CRU_CLKSEL_CON33,
            bus_clkgate: CRU_CLKGATE_CON16,
            mac_clkgate: CRU_CLKGATE_CON17,
            softrst: CRU_SOFTRST_CON14,
        }),
        _ => None,
    }
}

const fn encode_cru_gmac_routing(routing: GmacClockRouting) -> u32 {
    let clkin = if routing.external_clkin {
        1 << CRU_GMAC_CLK_SEL_SHIFT
    } else {
        0
    };
    let val = (routing.rx_tx_sel & CRU_GMAC_RX_TX_MASK) | clkin;
    (CRU_GMAC_ROUTING_MASK << 16) | val
}

fn encode_rk3568_sys_grf_iomux(bank: u32, pin: u32, mux: u32) -> Option<(usize, u32)> {
    if !(1..=4).contains(&bank) || pin >= 32 || mux > 0xf {
        return None;
    }
    let offset = ((bank - 1) * 0x20 + (pin / 4) * 4) as usize;
    let shift = (pin % 4) * 4;
    let val = (0xf_u32 << (shift + 16)) | ((mux & 0xf) << shift);
    Some((offset, val))
}

const fn rk3568_gmac_mux_route(bank: u32, pin: u32, mux: u32) -> Option<u32> {
    match (bank, pin, mux) {
        // RK3568 GMAC1 IO mux M0 (GPIO3_B1) and M1 (GPIO4_A7) in SYS_GRF_IOFUNC_SEL0 bit 8.
        (3, 9, 3) => Some(1 << (GRF_GMAC1_IOMUX_SEL_BIT + 16)),
        (4, 7, 3) => Some((1 << (GRF_GMAC1_IOMUX_SEL_BIT + 16)) | (1 << GRF_GMAC1_IOMUX_SEL_BIT)),
        _ => None,
    }
}

const fn encode_gpio_hiword_bit(
    low_offset: usize,
    high_offset: usize,
    pin: u32,
    high: bool,
) -> (usize, u32) {
    let (offset, shift) = if pin < 16 {
        (low_offset, pin)
    } else {
        (high_offset, pin - 16)
    };
    let data = if high { 1_u32 << shift } else { 0 };
    let val = (1_u32 << (shift + 16)) | data;
    (offset, val)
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

    #[test]
    fn cru_routing_iomux_and_gpio_encodings_match_roc_rk3568_pc_se() {
        assert_eq!(
            encode_cru_gmac_routing(GmacClockRouting {
                rx_tx_sel: 0,
                external_clkin: true,
            }),
            0x0007_0004
        );
        assert_eq!(
            encode_cru_gmac_routing(GmacClockRouting {
                rx_tx_sel: 1,
                external_clkin: false,
            }),
            0x0007_0001
        );
        // GMAC1 reset GPIO2_D1 (pin 0x19) and GMAC0 reset GPIO2_D3 (pin 0x1b).
        assert_eq!(
            encode_rk3568_sys_grf_iomux(2, 0x19, 0),
            Some((0x38, 0x00f0_0000))
        );
        assert_eq!(
            encode_rk3568_sys_grf_iomux(2, 0x1b, 0),
            Some((0x38, 0xf000_0000))
        );
        assert_eq!(encode_rk3568_sys_grf_iomux(0, 1, 0), None);
        assert_eq!(rk3568_gmac_mux_route(4, 7, 3), Some(0x0100_0100));
        assert_eq!(rk3568_gmac_mux_route(3, 9, 3), Some(0x0100_0000));
        assert_eq!(
            encode_gpio_hiword_bit(GPIO_SWPORT_DR_L, GPIO_SWPORT_DR_H, 0x19, false),
            (GPIO_SWPORT_DR_H, 0x0200_0000)
        );
        assert_eq!(
            encode_gpio_hiword_bit(GPIO_SWPORT_DDR_L, GPIO_SWPORT_DDR_H, 0x1b, true),
            (GPIO_SWPORT_DDR_H, 0x0800_0800)
        );
        assert_eq!(parse_gpio_bank_index("gpio2@fe750000"), Some(2));
        assert_eq!(parse_gpio_bank_index("gpio5@0"), None);
    }
}
