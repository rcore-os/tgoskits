//! Cross-kernel Synopsys DesignWare MAC 4.xx Ethernet driver.
//!
//! Exposes one fixed-CPU `rdif-eth` poll group with owned RX/TX DMA rings,
//! bounded quiesce and software-reset shutdown, and Clause 22 PHY link resolution.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, vec};
use core::time::Duration;

use dma_api::{DeviceDma, DmaConstraints};
use mmio_api::{MmioAddr, MmioOp};
use phy::{LinkSpeed, LinkStatus};
use rdif_eth::{
    NetControlEndpoint, NetDevice, NetDeviceInfo, NetDeviceParts, NetError, NetHardIrqEndpoint,
    NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot, NetIrqSourceId, NetPollGroupId,
    NetPollGroupParts, NetPollIrqControl, NetQueuePairParts, NetRearmResult, NetRxMode,
    QueueStopState,
};
use registers::*;
use ring::{RING_SIZE, RX_BUFFER_SIZE, Ring, RxQueue, TxQueue};

mod phy;
mod registers;
mod ring;

pub use phy::{LinkSpeed as DwmacLinkSpeed, LinkStatus as DwmacLinkStatus};
pub use registers::{
    DWMAC_MIN_MMIO_SIZE, axi_blen_mask, dma_irq_mask_for_version, mdio_csr_clock_code,
};

const DRIVER_NAME: &str = "dwmac4";

/// AXI master configuration programmed into `DMA_SYS_BUS_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxiConfig {
    /// Maximum outstanding AXI read requests (4-bit field).
    pub rd_osr_limit: u8,
    /// Maximum outstanding AXI write requests (4-bit field).
    pub wr_osr_limit: u8,
    /// Encoded burst-length bits (`DMA_AXI_BLEN*`, bits 7..=1).
    pub blen_mask: u32,
    /// Enable mixed burst mode when supported by the bus fabric.
    pub mixed_burst: bool,
    /// Enable fixed burst mode (takes precedence over mixed burst).
    pub fixed_burst: bool,
}

impl Default for AxiConfig {
    fn default() -> Self {
        Self {
            rd_osr_limit: 8,
            wr_osr_limit: 4,
            blen_mask: axi_blen_mask(&[16, 8, 4]),
            mixed_burst: true,
            fixed_burst: false,
        }
    }
}

/// Platform-supplied parameters for initializing one DWMAC 4.xx instance.
#[derive(Debug, Clone, Copy)]
pub struct DwmacConfig {
    /// CSR/APB clock frequency in hertz used for MDIO divider and 1 us TIC counter.
    pub csr_clk_hz: u32,
    /// Optional preferred Clause 22 PHY address (`0..=31`).
    pub phy_addr: Option<u8>,
    /// Optional MAC address provided by firmware/device tree.
    ///
    /// When `None`, the driver preserves the valid unicast address already
    /// programmed into `GMAC_ADDR0_HIGH`/`LOW` before DMA software reset.
    pub mac_address: Option<[u8; 6]>,
    /// AXI master tuning parameters.
    pub axi: AxiConfig,
    /// Wait for PHY auto-negotiation link up during initialization.
    pub wait_for_link: bool,
}

/// Errors returned while mapping, probing, or initializing a DWMAC 4.xx controller.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Mapping the register window failed.
    #[error("MMIO mapping failed: {0}")]
    Mmio(
        /// Underlying MMIO mapping error.
        #[from]
        mmio_api::MapError,
    ),
    /// The register aperture is smaller than required, misaligned, or overflows.
    #[error("invalid DWMAC MMIO window")]
    InvalidMmioWindow,
    /// The controller reported an unsupported Synopsys IP core version.
    #[error("unsupported DWMAC version {0:#010x}")]
    UnsupportedVersion(
        /// Raw `GMAC_VERSION` register value.
        u32,
    ),
    /// Neither firmware configuration nor `GMAC_ADDR0` provided a valid unicast MAC.
    #[error("no valid unicast MAC address available")]
    InvalidMacAddress,
    /// No Clause 22 PHY responded with a valid identifier on MDIO.
    #[error("no Clause 22 PHY found on MDIO bus")]
    PhyNotFound,
    /// A bounded hardware polling loop expired.
    #[error("hardware timeout during {operation}")]
    Timeout {
        /// Short description of the timed-out operation.
        operation: &'static str,
    },
    /// DMA backing constraints could not satisfy the controller's hardware width.
    #[error("invalid DMA address width")]
    InvalidDmaConstraints,
}

/// Prepared DWMAC 4.xx controller ready to be consumed into `rdif-eth` parts.
pub struct Dwmac {
    regs: Registers,
    dma: DeviceDma,
    mac: [u8; 6],
    irq_mask: u32,
    link: LinkStatus,
    delay: fn(Duration),
}

impl rdif_eth::DriverGeneric for Dwmac {
    fn name(&self) -> &str {
        DRIVER_NAME
    }
}

impl Dwmac {
    /// Maps, resets, probes the PHY, and configures a DWMAC 4.xx controller.
    ///
    /// MAC TX/RX remain disabled until [`NetDevice::into_parts`] publishes the
    /// DMA rings, allowing platform adapters to adjust external speed clocks
    /// using [`Self::link_status`] first.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if the MMIO window is invalid, reset or MDIO times
    /// out, no valid MAC address is available, or no Clause 22 PHY is found.
    pub fn new(
        base: impl Into<MmioAddr>,
        size: usize,
        dma: DeviceDma,
        mmio_op: &'static dyn MmioOp,
        delay: fn(Duration),
        config: DwmacConfig,
    ) -> Result<Self, Error> {
        let base = base.into();
        if !mmio_window_valid(base.as_usize(), size) {
            return Err(Error::InvalidMmioWindow);
        }
        mmio_api::init(mmio_op);
        let regs = Registers::new(mmio_api::ioremap(base, size)?);

        let version = regs.read(GMAC_VERSION);
        let snpsver = (version & 0xff) as u8;
        if snpsver < 0x40 || version == u32::MAX {
            return Err(Error::UnsupportedVersion(version));
        }

        // Capture any U-Boot-programmed MAC before soft reset wipes registers.
        let existing_mac = regs.read_mac_addr0();
        let mac = select_mac_address(config.mac_address, existing_mac)?;

        // Always stop any firmware DMA before modifying rings or core state.
        regs.soft_reset(delay)?;

        let features = HwFeatures::decode(regs.read(GMAC_HW_FEATURE0), regs.read(GMAC_HW_FEATURE1));
        let constraints = dma
            .info()
            .constraints()
            .intersect(DmaConstraints::new(features.dma_addr_mask()));
        let dma = dma.with_constraints(constraints);

        let csr_code = mdio_csr_clock_code(config.csr_clk_hz);
        let link = phy::probe_and_resolve_link(
            &regs,
            config.phy_addr,
            csr_code,
            config.wait_for_link,
            delay,
        )?;

        let irq_mask = dma_irq_mask_for_version(snpsver);
        configure_core(&regs, mac, features, link, config);

        log::info!(
            "DWMAC {snpsver:#04x} ready: mac={mac:02x?}, phy={} (id={:#010x}), link_up={}, \
             speed={:?}, duplex={}, dma_bits={}, tx_fifo={}, rx_fifo={}",
            link.phy_addr,
            link.phy_id,
            link.up,
            link.speed,
            if link.full_duplex { "full" } else { "half" },
            features.dma_addr_bits,
            features.tx_fifo_bytes,
            features.rx_fifo_bytes,
        );

        Ok(Self {
            regs,
            dma,
            mac,
            irq_mask,
            link,
            delay,
        })
    }

    /// Returns the DMA capability clamped to the controller's hardware width.
    pub fn dma(&self) -> DeviceDma {
        self.dma.clone()
    }

    /// Returns the resolved link status measured during initialization.
    pub const fn link_status(&self) -> LinkStatus {
        self.link
    }

    /// Returns the active unicast Ethernet MAC address.
    pub const fn mac_address(&self) -> [u8; 6] {
        self.mac
    }
}

impl NetDevice for Dwmac {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self {
            regs,
            dma,
            mac,
            irq_mask,
            link: _,
            delay,
        } = *self;

        let stop = QueueStopState::new();
        // Allocate and validate both descriptor rings before publishing to hardware.
        let mut tx_ring = Ring::new(dma.clone(), stop.clone())?;
        let mut rx_ring = Ring::new(dma, stop.clone())?;
        let tx_base = tx_ring.base();
        let rx_base = rx_ring.base();
        let eame = regs.read(DMA_SYS_BUS_MODE) & DMA_SYS_BUS_EAME != 0;

        if eame {
            regs.write(DMA_CHAN0_TX_BASE_ADDR_HI, (tx_base >> 32) as u32);
            regs.write(DMA_CHAN0_RX_BASE_ADDR_HI, (rx_base >> 32) as u32);
        }
        regs.write(DMA_CHAN0_TX_BASE_ADDR, tx_base as u32);
        regs.write(DMA_CHAN0_RX_BASE_ADDR, rx_base as u32);
        regs.write(DMA_CHAN0_TX_RING_LEN, RING_SIZE as u32 - 1);
        regs.write(DMA_CHAN0_RX_RING_LEN, RING_SIZE as u32 - 1);
        regs.write(DMA_CHAN0_TX_END_ADDR, tx_base as u32);
        regs.write(DMA_CHAN0_RX_END_ADDR, rx_base as u32);
        regs.write(DMA_CHAN0_STATUS, u32::MAX);
        regs.write(DMA_CHAN0_INTR_ENA, 0);
        regs.update(GMAC_CONFIG, 0, GMAC_CONFIG_TE | GMAC_CONFIG_RE);
        regs.update(DMA_CHAN0_TX_CONTROL, 0, DMA_CONTROL_ST);
        regs.commit();
        tx_ring.mark_exposed();
        rx_ring.mark_exposed();

        Ok(NetDeviceParts {
            info: NetDeviceInfo::new(DRIVER_NAME, mac),
            control: Box::new(Control {
                regs: regs.clone(),
                mac,
            }),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: NetPollGroupId::new(0),
                queues: NetQueuePairParts {
                    tx: Box::new(TxQueue::new(regs.clone(), tx_ring)),
                    rx: Box::new(RxQueue::new(regs.clone(), rx_ring)),
                },
                irq_control: Box::new(IrqControl {
                    regs: regs.clone(),
                    mac,
                    irq_mask,
                    delay,
                    stop,
                }),
                owner_startup: None,
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    NetIrqSourceId::new(0),
                    Box::new(IrqHandler { regs, irq_mask }),
                )],
            }],
        })
    }
}

struct Control {
    regs: Registers,
    mac: [u8; 6],
}

impl NetControlEndpoint for Control {
    fn mac_address(&mut self) -> Result<[u8; 6], NetError> {
        Ok(self.mac)
    }

    fn set_rx_mode(&mut self, mode: NetRxMode) -> Result<(), NetError> {
        let filter = match mode {
            NetRxMode::Normal => GMAC_PACKET_FILTER_PM,
            NetRxMode::AllUnicast | NetRxMode::Promiscuous => {
                GMAC_PACKET_FILTER_PM | GMAC_PACKET_FILTER_PR
            }
        };
        self.regs.write(GMAC_PACKET_FILTER, filter);
        self.regs.commit();
        Ok(())
    }
}

struct IrqControl {
    regs: Registers,
    mac: [u8; 6],
    irq_mask: u32,
    delay: fn(Duration),
    stop: QueueStopState,
}

impl NetPollIrqControl for IrqControl {
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.regs.write(DMA_CHAN0_INTR_ENA, 0);
        self.regs.write(GMAC_INT_EN, 0);
        self.regs.commit();
        if self.regs.read(DMA_CHAN0_INTR_ENA) != 0 {
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        self.stop.begin_shutdown();
        self.quiesce()?;
        self.regs.stop_dma_and_mask();

        if !wait_dma_stopped(&self.regs, self.delay) {
            return Err(NetError::DmaShutdownUnconfirmed);
        }

        self.regs.write(DMA_BUS_MODE, DMA_BUS_MODE_SFT_RESET);
        self.regs.commit();
        if !wait_reset_cleared(&self.regs, self.delay) {
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        let tx_ctrl = self.regs.read(DMA_CHAN0_TX_CONTROL);
        let rx_ctrl = self.regs.read(DMA_CHAN0_RX_CONTROL);
        if !dma_channels_stopped(tx_ctrl, rx_ctrl) {
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        // Reset clears address slot zero. Preserve the station identity for a
        // chain-loaded kernel without re-enabling RX, TX, DMA or interrupts.
        self.regs.write_mac_addr0(self.mac);
        self.regs.commit();
        self.stop.confirm_stopped();
        Ok(())
    }

    fn rearm_and_check(&mut self, _now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let before = self.regs.read(DMA_CHAN0_STATUS);
        if before == u32::MAX {
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        self.regs.write(DMA_CHAN0_STATUS, before);
        self.regs.write(DMA_CHAN0_INTR_ENA, self.irq_mask);
        self.regs.commit();
        let after = self.regs.read(DMA_CHAN0_STATUS);
        let pending = irq_snapshot(before | after);
        if pending == NetIrqSnapshot::empty() {
            Ok(NetRearmResult::Idle)
        } else {
            self.quiesce()?;
            self.regs.write(DMA_CHAN0_STATUS, after);
            self.regs.commit();
            Ok(NetRearmResult::WorkPending(pending))
        }
    }
}

struct IrqHandler {
    regs: Registers,
    irq_mask: u32,
}

impl NetHardIrqHandler for IrqHandler {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        let status = self.regs.read(DMA_CHAN0_STATUS) & self.irq_mask;
        let pending = irq_snapshot(status);
        if pending == NetIrqSnapshot::empty() {
            return NetHardIrqResult::Spurious;
        }
        self.regs.write(DMA_CHAN0_INTR_ENA, 0);
        self.regs.write(DMA_CHAN0_STATUS, status);
        self.regs.commit();
        NetHardIrqResult::Schedule(pending)
    }
}

fn configure_core(
    regs: &Registers,
    mac: [u8; 6],
    features: HwFeatures,
    link: LinkStatus,
    config: DwmacConfig,
) {
    let mac_cfg = encode_mac_config(link.speed, link.full_duplex);
    regs.write(GMAC_CONFIG, mac_cfg);
    regs.write(
        GMAC_ONEUS_TIC_COUNTER,
        (config.csr_clk_hz / 1_000_000).saturating_sub(1),
    );
    regs.write_mac_addr0(mac);
    regs.write(GMAC_PACKET_FILTER, GMAC_PACKET_FILTER_PM);
    regs.write(GMAC_RX_FLOW_CTRL, 0);
    regs.write(GMAC_INT_EN, 0);

    if features.has_mmc {
        regs.write(MMC_RX_INTR_MASK, u32::MAX);
        regs.write(MMC_TX_INTR_MASK, u32::MAX);
        regs.write(MMC_IPC_RX_INTR_MASK, u32::MAX);
    }

    let tqs = (features.tx_fifo_bytes.max(256) / 256) - 1;
    let rqs = (features.rx_fifo_bytes.max(256) / 256) - 1;
    regs.write(
        MTL_CHAN0_TX_OP_MODE,
        (tqs << MTL_OP_MODE_TQS_SHIFT) | MTL_OP_MODE_TXQEN_DCB | MTL_OP_MODE_TSF,
    );
    let mut rx_mtl = (rqs << MTL_OP_MODE_RQS_SHIFT) | MTL_OP_MODE_RSF | MTL_OP_MODE_DIS_TCP_EF;
    if features.rx_fifo_bytes >= 4096 {
        let (rfd, rfa) = if features.rx_fifo_bytes == 4096 {
            (0x03, 0x01)
        } else {
            (0x07, 0x04)
        };
        rx_mtl |=
            MTL_OP_MODE_EHFC | (rfd << MTL_OP_MODE_RFD_SHIFT) | (rfa << MTL_OP_MODE_RFA_SHIFT);
    }
    regs.write(MTL_CHAN0_RX_OP_MODE, rx_mtl);
    regs.write(GMAC_RXQ_CTRL0, GMAC_RX_DCB_QUEUE0_ENABLE);
    regs.write(MTL_RXQ_DMA_MAP0, 0);

    let mut sys_bus = encode_sys_bus_mode(config.axi);
    if features.dma_addr_bits > 32 {
        sys_bus |= DMA_SYS_BUS_EAME;
    }
    regs.write(DMA_SYS_BUS_MODE, sys_bus);
    // Keep INTM=0 so level-triggered GIC SPIs stay asserted until status clears.
    regs.write(DMA_BUS_MODE, 0);
    regs.write(DMA_CHAN0_CONTROL, DMA_CHAN_CTRL_PBLX8);
    regs.write(
        DMA_CHAN0_TX_CONTROL,
        (DEFAULT_DMA_PBL << DMA_CHAN_TX_CTRL_TXPBL_SHIFT) | DMA_CONTROL_OSP,
    );
    regs.write(
        DMA_CHAN0_RX_CONTROL,
        (DEFAULT_DMA_PBL << DMA_CHAN_RX_CTRL_RXPBL_SHIFT)
            | ((RX_BUFFER_SIZE as u32) << DMA_RBSZ_SHIFT),
    );
    regs.write(DMA_CHAN0_INTR_ENA, 0);
    regs.write(DMA_CHAN0_STATUS, u32::MAX);
    regs.commit();
}

const fn encode_mac_config(speed: LinkSpeed, full_duplex: bool) -> u32 {
    let mut cfg = GMAC_CORE_INIT & !GMAC_CONFIG_SPEED_MASK;
    cfg |= match speed {
        LinkSpeed::Mbps10 => GMAC_CONFIG_PS,
        LinkSpeed::Mbps100 => GMAC_CONFIG_PS | GMAC_CONFIG_FES,
        LinkSpeed::Mbps1000 => 0,
    };
    if full_duplex {
        cfg |= GMAC_CONFIG_DM;
    }
    cfg
}

const fn encode_sys_bus_mode(axi: AxiConfig) -> u32 {
    let mut val = DMA_SYS_BUS_AAL
        | (axi.blen_mask & DMA_AXI_BLEN_MASK)
        | (((axi.rd_osr_limit as u32) << DMA_AXI_RD_OSR_SHIFT) & DMA_AXI_RD_OSR_MASK)
        | (((axi.wr_osr_limit as u32) << DMA_AXI_WR_OSR_SHIFT) & DMA_AXI_WR_OSR_MASK);
    if axi.fixed_burst {
        val |= DMA_SYS_BUS_FB;
    } else if axi.mixed_burst {
        val |= DMA_SYS_BUS_MB;
    }
    val
}

fn wait_dma_stopped(regs: &Registers, delay: fn(Duration)) -> bool {
    for _ in 0..5_000 {
        let tx = regs.read(DMA_CHAN0_TX_CONTROL);
        let rx = regs.read(DMA_CHAN0_RX_CONTROL);
        if dma_channels_stopped(tx, rx) {
            return true;
        }
        delay(Duration::from_micros(10));
    }
    false
}

const fn dma_channels_stopped(tx_ctrl: u32, rx_ctrl: u32) -> bool {
    tx_ctrl != u32::MAX
        && rx_ctrl != u32::MAX
        && tx_ctrl & DMA_CONTROL_ST == 0
        && rx_ctrl & DMA_CONTROL_SR == 0
}

fn wait_reset_cleared(regs: &Registers, delay: fn(Duration)) -> bool {
    for _ in 0..10_000 {
        let mode = regs.read(DMA_BUS_MODE);
        if mode != u32::MAX && mode & DMA_BUS_MODE_SFT_RESET == 0 {
            return true;
        }
        delay(Duration::from_micros(10));
    }
    false
}

fn irq_snapshot(status: u32) -> NetIrqSnapshot {
    if status == 0 || status == u32::MAX {
        return NetIrqSnapshot::empty();
    }
    let mut snapshot = NetIrqSnapshot::empty();
    if status & DMA_RX_IRQ_EVENTS != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::RX);
    }
    if status & DMA_TX_IRQ_EVENTS != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    if status & DMA_ERR_IRQ_EVENTS != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::ERROR);
    }
    snapshot
}

const fn mmio_window_valid(base: usize, size: usize) -> bool {
    size >= DWMAC_MIN_MMIO_SIZE
        && base.is_multiple_of(core::mem::align_of::<u32>())
        && base.checked_add(size).is_some()
}

/// Returns whether `mac` is a non-zero, non-broadcast unicast Ethernet address.
pub const fn is_valid_unicast_mac(mac: [u8; 6]) -> bool {
    let all_zero =
        mac[0] == 0 && mac[1] == 0 && mac[2] == 0 && mac[3] == 0 && mac[4] == 0 && mac[5] == 0;
    let all_ff = mac[0] == 0xff
        && mac[1] == 0xff
        && mac[2] == 0xff
        && mac[3] == 0xff
        && mac[4] == 0xff
        && mac[5] == 0xff;
    !all_zero && !all_ff && (mac[0] & 1 == 0)
}

fn select_mac_address(preferred: Option<[u8; 6]>, existing: [u8; 6]) -> Result<[u8; 6], Error> {
    if let Some(mac) = preferred
        && is_valid_unicast_mac(mac)
    {
        return Ok(mac);
    }
    if is_valid_unicast_mac(existing) {
        log::info!("DWMAC station address from register: {existing:02x?}");
        return Ok(existing);
    }
    Err(Error::InvalidMacAddress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_validation_and_selection_reject_group_and_empty_addresses() {
        let valid_a = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let valid_b = [0x06, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
        assert!(is_valid_unicast_mac(valid_a));
        assert!(!is_valid_unicast_mac([0; 6]));
        assert!(!is_valid_unicast_mac([0xff; 6]));
        assert!(!is_valid_unicast_mac([0x01, 0x00, 0x5e, 0x00, 0x00, 0x01]));
        assert_eq!(select_mac_address(Some(valid_a), valid_b).unwrap(), valid_a);
        assert_eq!(select_mac_address(None, valid_b).unwrap(), valid_b);
        assert!(matches!(
            select_mac_address(Some([0; 6]), [0xff; 6]),
            Err(Error::InvalidMacAddress)
        ));
    }

    #[test]
    fn shutdown_restores_station_address_only_after_reset() {
        extern crate std;
        use core::ptr::NonNull;

        use mmio_api::{MapError, MmioRaw};

        type Window = [u32; DWMAC_MIN_MMIO_SIZE / 4];
        struct MemoryMmio;
        impl MmioOp for MemoryMmio {
            fn ioremap(&self, addr: MmioAddr, size: usize) -> Result<MmioRaw, MapError> {
                if size != DWMAC_MIN_MMIO_SIZE {
                    return Err(MapError::Invalid);
                }
                let window = Box::new([0u32; DWMAC_MIN_MMIO_SIZE / 4]);
                let ptr = NonNull::from(Box::leak(window)).cast();
                // SAFETY: Each mapping owns a zeroed, u32-aligned window of exactly
                // size bytes until the last register handle releases it.
                Ok(unsafe { MmioRaw::new(addr, ptr, size) })
            }

            fn iounmap(&self, mmio: &MmioRaw) {
                // SAFETY: Mmio drops this backend's unique Window once, after
                // all register accesses through the shared mapping have ended.
                unsafe { drop(Box::from_raw(mmio.as_ptr().cast::<Window>())) };
            }
        }
        mmio_api::init(&MemoryMmio);
        std::thread_local! {
            static REGS: Registers = Registers::new(mmio_api::ioremap(0usize.into(), DWMAC_MIN_MMIO_SIZE).unwrap());
        }
        let regs = REGS.with(Clone::clone);
        let mac = [2, 0x11, 0x22, 0x33, 0x44, 0x55];
        let stop = QueueStopState::new();
        let mut control = IrqControl {
            regs: regs.clone(),
            mac,
            irq_mask: 1,
            delay: |_| {},
            stop: stop.clone(),
        };
        // A stuck reset must not publish a station address or confirm stop.
        assert!(matches!(
            control.shutdown(),
            Err(NetError::DmaShutdownUnconfirmed)
        ));
        assert_eq!(regs.read_mac_addr0(), [0; 6]);
        assert!(!stop.is_running());
        assert!(!stop.is_stopped());

        // Reset clearing while TX_CONTROL.ST remains set must not confirm stop.
        regs.write(DMA_BUS_MODE, 0);
        regs.write(DMA_CHAN0_TX_CONTROL, DMA_CONTROL_ST);
        regs.write(DMA_CHAN0_RX_CONTROL, 0);
        control.delay = |_| {
            REGS.with(|regs| {
                regs.write(DMA_BUS_MODE, 0);
                regs.write(DMA_CHAN0_TX_CONTROL, DMA_CONTROL_ST);
            });
        };
        assert!(matches!(
            control.shutdown(),
            Err(NetError::DmaShutdownUnconfirmed)
        ));
        assert!(!stop.is_running());
        assert!(!stop.is_stopped());

        regs.write(DMA_BUS_MODE, 0);
        regs.write_mac_addr0(mac);
        regs.write(DMA_CHAN0_INTR_ENA, 1);
        regs.write(DMA_CHAN0_TX_CONTROL, DMA_CONTROL_ST);
        regs.write(DMA_CHAN0_RX_CONTROL, DMA_CONTROL_SR);
        // Emulate hardware clearing slot zero before completing soft reset.
        control.delay = |_| {
            REGS.with(|regs| {
                assert_ne!(regs.read(DMA_BUS_MODE) & DMA_BUS_MODE_SFT_RESET, 0);
                regs.write(GMAC_ADDR0_HIGH, 0);
                regs.write(GMAC_ADDR0_LOW, 0);
                regs.write(DMA_BUS_MODE, 0);
            });
        };
        control.shutdown().unwrap();
        assert!(stop.is_stopped());
        assert_eq!(regs.read_mac_addr0(), mac);
        assert_eq!(regs.read(DMA_CHAN0_INTR_ENA), 0);
        assert_eq!(regs.read(DMA_CHAN0_TX_CONTROL) & DMA_CONTROL_ST, 0);
        assert_eq!(regs.read(DMA_CHAN0_RX_CONTROL) & DMA_CONTROL_SR, 0);
    }

    #[test]
    fn mac_config_encodes_dwmac4_speed_and_duplex() {
        let gig = encode_mac_config(LinkSpeed::Mbps1000, true);
        assert_eq!(gig & (GMAC_CONFIG_PS | GMAC_CONFIG_FES), 0);
        assert_ne!(gig & GMAC_CONFIG_DM, 0);

        let fast = encode_mac_config(LinkSpeed::Mbps100, false);
        assert_eq!(
            fast & (GMAC_CONFIG_PS | GMAC_CONFIG_FES),
            GMAC_CONFIG_PS | GMAC_CONFIG_FES
        );
        assert_eq!(fast & GMAC_CONFIG_DM, 0);

        let slow = encode_mac_config(LinkSpeed::Mbps10, true);
        assert_eq!(slow & (GMAC_CONFIG_PS | GMAC_CONFIG_FES), GMAC_CONFIG_PS);
        assert_ne!(slow & GMAC_CONFIG_DM, 0);
    }

    #[test]
    fn irq_snapshot_maps_dma_events_and_rejects_bus_fault_read() {
        assert_eq!(irq_snapshot(0), NetIrqSnapshot::empty());
        assert_eq!(irq_snapshot(u32::MAX), NetIrqSnapshot::empty());
        assert!(irq_snapshot(DMA_CHAN_STATUS_RI).contains(NetIrqSnapshot::RX));
        assert!(irq_snapshot(DMA_CHAN_STATUS_RBU).contains(NetIrqSnapshot::RX));
        assert!(irq_snapshot(DMA_CHAN_STATUS_TI).contains(NetIrqSnapshot::TX));
        assert!(irq_snapshot(DMA_CHAN_STATUS_FBE).contains(NetIrqSnapshot::ERROR));
    }

    #[test]
    fn mmio_and_sys_bus_helpers_enforce_bounds_and_flags() {
        assert!(mmio_window_valid(0xfe01_0000, 0x10000));
        assert!(!mmio_window_valid(0xfe01_0002, 0x10000));
        assert!(!mmio_window_valid(0xfe01_0000, DWMAC_MIN_MMIO_SIZE - 4));
        assert!(!mmio_window_valid(usize::MAX - 0x100, DWMAC_MIN_MMIO_SIZE));

        assert!(dma_channels_stopped(0, 0));
        assert!(!dma_channels_stopped(DMA_CONTROL_ST, 0));
        assert!(!dma_channels_stopped(0, DMA_CONTROL_SR));
        assert!(!dma_channels_stopped(u32::MAX, 0));
        assert!(!dma_channels_stopped(0, u32::MAX));

        let sys_bus = encode_sys_bus_mode(AxiConfig::default());
        assert_ne!(sys_bus & DMA_SYS_BUS_MB, 0);
        assert_ne!(sys_bus & DMA_SYS_BUS_AAL, 0);
        assert_eq!(sys_bus & DMA_SYS_BUS_FB, 0);
    }
}
