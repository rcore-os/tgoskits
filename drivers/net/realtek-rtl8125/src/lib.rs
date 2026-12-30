//! Realtek RTL8125 PCI Ethernet controller driver.
//!
//! The driver initializes RTL8125A/B hardware and exposes link diagnostics,
//! serialized receive-filter control, and portable RDIF poll groups with
//! isolated TX and RX queues.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::RawSpinLock;
use descriptor::{RING_END, RxDesc, RxDescV3, RxRing, TxDesc};
use dma_api::DeviceDma;
use log::info;
use mmio_api::{Mmio, MmioAddr, MmioOp};
use queue::{QueueStart, QueueStartState, Rtl8125RxQueue, Rtl8125TxQueue};
use rdif_eth::{
    NetControlEndpoint, NetDevice, NetDeviceInfo, NetDeviceParts, NetError, NetHardIrqEndpoint,
    NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot, NetIrqSourceId, NetPollControl,
    NetPollGroupId, NetPollGroupParts, NetQueueCounts, NetQueues, NetRearmResult, NetRxMode,
};
use registers::*;

mod descriptor;
mod hw;
mod queue;
mod registers;

const DRIVER_NAME: &str = "realtek-rtl8125";
const QUEUE_SIZE: usize = 256;
const RX_QUEUE_CONFIG_SIZE: usize = QUEUE_SIZE + 1;
const RX_START_THRESHOLD: usize = QUEUE_SIZE;
const MAX_PACKET: usize = 2048;
const RX_BUF_SIZE: usize = 2048;
const DMA_ALIGN: usize = 256;
const LINK_DOWN_DROP_LOG_INTERVAL: u64 = 64;
const TX_SUBMIT_LOG_INTERVAL: u64 = 16;
const TX_RECLAIM_LOG_INTERVAL: u64 = 64;
const RX_RECLAIM_LOG_INTERVAL: u64 = 64;
const OCP_STD_PHY_BASE: u32 = 0xa400;

/// Per-instance RX address-filter policy and the serialization guard for this
/// device's `RX_CONFIG` read-modify-write sequences.
///
/// The queue-start path, the shutdown path, and the hypervisor control
/// endpoint all update `RX_CONFIG::ACCEPT_*` on the same register window. One
/// guard per instance keeps those read-modify-writes ordered, so a control
/// request that lands between a queue read and its write cannot lose the
/// update. An `AtomicBool` on its own stores the policy but does not serialize
/// the surrounding register sequence.
///
/// The shared guard also *owns* the mapped register window, so the `Regs` raw
/// pointer stays valid for as long as any queue owner or control endpoint holds
/// the filter.
pub(crate) struct RxFilter {
    regs: Regs,
    _mmio: Arc<Mmio>,
    /// Receive policy for this device instance.  The default accepts the
    /// device MAC plus multicast/broadcast traffic.
    mode: RawSpinLock<Option<NetRxMode>>,
}

impl RxFilter {
    pub(crate) fn new(regs: Regs, mmio: Arc<Mmio>) -> Arc<Self> {
        Arc::new(Self {
            regs,
            _mmio: mmio,
            mode: RawSpinLock::new(Some(NetRxMode::normal())),
        })
    }

    /// Programs the accept bits from the stored policy. Callers must hold the
    /// guard ([`Self::program_start`], [`Self::close`], or
    /// [`Self::set_rx_mode`]) so the sequence is serialized.
    fn program_accept(&self, mode: NetRxMode) {
        self.regs.set_multicast_filter_all();
        self.regs.set_rx_accept_all_unicast(matches!(
            mode,
            NetRxMode::AllUnicast | NetRxMode::Promiscuous
        ));
    }

    /// Writes the plain default `RX_CONFIG` value under the guard.
    pub(crate) fn write_default(&self) {
        let _guard = self.mode.lock();
        self.regs.write_default_rx_config();
    }

    /// Writes the queue-start `8125b` default `RX_CONFIG` value and then the
    /// accept filter as one guarded unit, so a concurrent policy update is not
    /// lost between the two writes.
    pub(crate) fn program_start(&self) {
        let mode = self.mode.lock();
        if let Some(mode) = *mode {
            self.regs.write_default_rx_config_8125b();
            self.program_accept(mode);
        }
    }

    fn close(&self) {
        let mut mode = self.mode.lock();
        *mode = None;
        self.regs.close_rx();
    }

    /// Records the policy and immediately applies it to hardware.
    ///
    /// This is what lets a hypervisor make an already-started NIC accept guest
    /// MACs before its uplink becomes reachable: the request does not only
    /// store a flag for the next rearm, it programs `RX_CONFIG` under the same
    /// guard the queue owners use.
    pub(crate) fn set_rx_mode(&self, mode: NetRxMode) -> core::result::Result<(), NetError> {
        if matches!(mode, NetRxMode::Promiscuous) {
            return Err(NetError::NotSupported);
        }
        let mut current = self.mode.lock();
        let Some(active) = current.as_mut() else {
            return Err(NetError::InvalidParts);
        };
        *active = mode;
        self.program_accept(mode);
        self.regs.commit();
        Ok(())
    }
}

/// Silicon revision decoded from the RTL8125 transmit-configuration XID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipVersion {
    /// First-generation RTL8125A silicon.
    Rtl8125A,
    /// Second-generation RTL8125B silicon.
    Rtl8125B,
    /// Unrecognized XID value reported by the controller.
    Unknown(
        /// Raw XID value extracted from the transmit configuration register.
        u16,
    ),
}

/// Snapshot of the RTL8125 hardware registers used for status and debugging.
#[derive(Debug, Clone, Copy)]
pub struct Rtl8125Status {
    /// Raw PHY status register; bit 1 reports that the link is up.
    pub phy_status: u8,
    /// Raw chip-command register containing reset, TX, and RX enable state.
    pub chip_cmd: u8,
    /// Raw MCU status flags covering OOB, queue-empty, and link-list state.
    pub mcu: u8,
    /// Pending interrupt status bits.
    pub intr_status: u32,
    /// Currently enabled interrupt mask bits.
    pub intr_mask: u32,
    /// Raw receive configuration, including DMA burst and accept filters.
    pub rx_config: u32,
    /// Raw transmit configuration, including DMA burst and inter-frame gap.
    pub tx_config: u32,
    /// Raw CPLUS command register with PCI/DMA and checksum options.
    pub cplus_cmd: u16,
    /// DMA address currently programmed as the receive descriptor base.
    pub rx_desc_base: u64,
}

impl Rtl8125Status {
    /// Returns whether the PHY status snapshot reports an active link.
    pub const fn link_up(&self) -> bool {
        phy_status_link_up(self.phy_status)
    }
}

/// Errors returned while mapping, initializing, or configuring an RTL8125.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// The PCI vendor/device pair does not identify an RTL8125 controller.
    #[error("unsupported PCI id {vendor:#06x}:{device:#06x}")]
    UnsupportedPciId {
        /// PCI vendor identifier read from configuration space.
        vendor: u16,
        /// PCI device identifier read from configuration space.
        device: u16,
    },
    /// Mapping the controller register aperture failed.
    #[error("MMIO map failed")]
    MmioMap(
        /// Underlying MMIO mapping error.
        #[from]
        mmio_api::MapError,
    ),
    /// The PCI BAR does not cover the MAC register window.
    #[error("RTL8125 register aperture is too small")]
    ShortBar,
    /// A DMA allocation or constraint request failed.
    #[error("DMA allocation failed")]
    Dma(
        /// Underlying DMA API error.
        #[from]
        dma_api::DmaError,
    ),
    /// Neither the backup nor primary MAC register held a valid address.
    #[error("invalid MAC address")]
    InvalidMacAddress,
    /// The controller reset bit did not clear within its polling budget.
    #[error("hardware reset timed out")]
    ResetTimeout,
    /// A bounded wait for a hardware transition expired.
    #[error("wait for {operation} timed out")]
    HardwareTimeout {
        /// Short description of the hardware operation being awaited.
        operation: &'static str,
    },
    /// An OCP transaction was requested for an invalid register address.
    #[error("invalid OCP register address {reg:#x}")]
    InvalidOcpAddress {
        /// Rejected 32-bit OCP register address.
        reg: u32,
    },
}

/// Result type returned by RTL8125 operations.
pub type Result<T> = core::result::Result<T, Error>;

/// An initialized Realtek RTL8125 controller.
///
/// The value owns the mapped register window, DMA capability, detected chip
/// revision, cached link state, and the instance-wide receive-filter guard.
/// `NetDevice::into_parts` consumes it to publish RDIF control and queue parts.
pub struct Rtl8125 {
    regs: Regs,
    _mmio: Arc<Mmio>,
    dma: DeviceDma,
    mac: [u8; 6],
    chip: ChipVersion,
    rss: bool,
    second_tx: bool,
    phy_ocp_base: u32,
    queue_start: QueueStart,
    link_up: Arc<AtomicBool>,
    rx_filter: Arc<RxFilter>,
}

impl Rtl8125 {
    /// Returns whether `(vendor, device)` identifies an RTL8125 controller.
    ///
    /// The accepted PCI identity is vendor `0x10ec` and device `0x8125`.
    pub fn check_vid_did(vendor: u16, device: u16) -> bool {
        vendor == VENDOR_ID && device == DEVICE_ID_RTL8125
    }

    /// Maps, identifies, and initializes an RTL8125 controller.
    ///
    /// `bar_addr` and `bar_size` describe the MMIO aperture; at least the
    /// complete RTL8125 register window must be present. Initialization masks interrupts, resets the
    /// controller, loads a valid MAC address, programs receive/transmit
    /// defaults, configures the PHY, and caches the initial link state.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MmioMap`] if the register aperture cannot be mapped,
    /// or any error produced by [`Self::init`].
    pub fn new(
        bar_addr: impl Into<MmioAddr>,
        bar_size: usize,
        dma: DeviceDma,
        mmio_op: &'static dyn MmioOp,
    ) -> Result<Self> {
        if bar_size < RTL8125_REGS_SIZE {
            return Err(Error::ShortBar);
        }
        mmio_api::init(mmio_op);
        let mmio = Arc::new(mmio_api::ioremap(bar_addr.into(), RTL8125_REGS_SIZE)?);
        let regs = Regs::new(mmio.as_nonnull_ptr());
        let xid = rtl8125_xid(regs);
        let chip = chip_version(xid);

        let mut dev = Self {
            regs,
            rx_filter: RxFilter::new(regs, Arc::clone(&mmio)),
            _mmio: mmio,
            dma,
            mac: [0; 6],
            chip,
            rss: false,
            second_tx: false,
            phy_ocp_base: OCP_STD_PHY_BASE,
            queue_start: Arc::new(RawSpinLock::new(QueueStartState::default())),
            link_up: Arc::new(AtomicBool::new(false)),
        };
        dev.init()?;
        dev.link_up.store(dev.regs.link_up(), Ordering::Release);
        info!(
            "RTL8125 device initialized: chip={:?}, xid={:#x}, \
             mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, status={:?}",
            dev.chip,
            xid,
            dev.mac[0],
            dev.mac[1],
            dev.mac[2],
            dev.mac[3],
            dev.mac[4],
            dev.mac[5],
            dev.status(),
        );
        Ok(dev)
    }

    /// Enables two queue pairs after the platform has reserved MSI-X
    /// vectors 0, 1, 16, 18 and 21 for this device.
    pub fn enable_rss_pair(&mut self) -> core::result::Result<(), NetError> {
        self.enable_rss(NetQueueCounts { rx: 2, tx: 2 }).map(|_| ())
    }

    /// Requests two-way RSS with an independent transmit budget. The
    /// caller reserves MSI-X 0, 1, 16 and 21, plus 18 for the second TX.
    /// Single-RX platforms use the default legacy interrupt configuration.
    pub fn enable_rss(
        &mut self,
        requested: NetQueueCounts,
    ) -> core::result::Result<NetQueueCounts, NetError> {
        let counts = requested.negotiate(NetQueueCounts { rx: 2, tx: 2 })?;
        if self.chip != ChipVersion::Rtl8125B || counts.rx != 2 {
            return Err(NetError::NotSupported);
        }
        self.regs.disable_tx_rx();
        self.mac_ocp_modify(0xe63e, 3 << 10, (counts.tx - 1) << 10)
            .map_err(|_| NetError::InvalidParts)?;
        self.regs.configure_msix();
        self.rss = true;
        self.second_tx = counts.tx == 2;
        Ok(counts)
    }

    /// Resets and programs the controller into a running state.
    ///
    /// This masks and acknowledges interrupts, resets the MAC, applies chip
    /// initialization, loads the primary MAC address, enables DMA addressing,
    /// programs RX/TX defaults and the receive buffer limit, disables interrupt
    /// mitigation, starts the MAC, and configures the PHY.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ResetTimeout`] if reset never completes,
    /// [`Error::InvalidMacAddress`] if no usable MAC is present,
    /// [`Error::HardwareTimeout`] if a bounded PHY wait expires, or
    /// [`Error::InvalidOcpAddress`] if PHY configuration uses a bad OCP
    /// address.
    pub fn init(&mut self) -> Result<()> {
        self.regs.write_interrupt_mask(0);
        self.ack_events(u32::MAX);
        self.reset()?;
        self.hw_init_8125()?;

        self.mac = self.read_mac_address()?;
        self.set_mac_address(self.mac);
        self.regs
            .configure_cplus(self.dma.info().constraints().addr_mask);
        self.rx_filter.write_default();
        self.regs.write_default_tx_config();
        self.regs.write_rx_max_size(RX_BUF_SIZE as u16 + 1);
        self.regs.disable_interrupt_mitigation();
        self.hw_start_8125()?;
        self.hw_phy_config()?;
        Ok(())
    }

    /// Returns the six-byte Ethernet MAC address assigned to this controller.
    pub fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    /// Returns the silicon revision detected during initialization.
    pub fn chip_version(&self) -> ChipVersion {
        self.chip
    }

    /// Reads the PHY status register and returns whether the link is up.
    pub fn poll_link(&self) -> bool {
        self.status().link_up()
    }

    /// Reads and returns a diagnostic snapshot of the hardware registers.
    pub fn status(&self) -> Rtl8125Status {
        read_status(self.regs)
    }

    fn read_mac_address(&self) -> Result<[u8; 6]> {
        let mac = self.regs.read_backup_mac();
        if is_valid_mac(mac) {
            return Ok(mac);
        }

        let mac = self.regs.read_mac();
        if is_valid_mac(mac) {
            return Ok(mac);
        }

        Err(Error::InvalidMacAddress)
    }

    fn set_mac_address(&self, mac: [u8; 6]) {
        self.regs.unlock_config();
        self.regs.write_mac(mac);
        self.regs.lock_config();
    }

    fn reset(&self) -> Result<()> {
        self.regs.request_reset();
        for _ in 0..100_000 {
            if !self.regs.reset_pending() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::ResetTimeout)
    }
}

impl rdif_eth::DriverGeneric for Rtl8125 {
    fn name(&self) -> &str {
        DRIVER_NAME
    }
}

impl NetDevice for Rtl8125 {
    fn into_parts(self: Box<Self>) -> core::result::Result<NetDeviceParts, NetError> {
        let Rtl8125 {
            regs,
            _mmio,
            dma,
            mac,
            chip,
            rss,
            second_tx,
            phy_ocp_base: _,
            queue_start,
            link_up,
            rx_filter,
        } = *self;

        let mut poll_groups = vec![];
        for index in 0..if rss { 2 } else { 1 } {
            let tx = if index == 0 || second_tx {
                let mut tx_desc = dma
                    .coherent_array_zero_with_align::<TxDesc>(QUEUE_SIZE, DMA_ALIGN)
                    .map_err(NetError::from)?;
                tx_desc.set_cpu(
                    QUEUE_SIZE - 1,
                    TxDesc {
                        opts1: RING_END,
                        opts2: 0,
                        addr: 0,
                    },
                );

                Some(Rtl8125TxQueue {
                    tso: chip == ChipVersion::Rtl8125B,
                    dma: dma.clone(),
                    _mmio: _mmio.clone(),
                    index,
                    regs,
                    desc: tx_desc,
                    dma_mask: dma.info().constraints().addr_mask,
                    buffers: core::iter::repeat_with(|| None).take(QUEUE_SIZE).collect(),
                    next_submit: 0,
                    next_reclaim: 0,
                    link_up: Arc::clone(&link_up),
                    link_down_drops: 0,
                    submitted: 0,
                    reclaimed: 0,
                    notification: queue::TxNotificationState::default(),
                })
            } else {
                None
            };

            let rx_desc = if rss {
                RxRing::Rss(dma.coherent_array_zero_with_align::<RxDescV3>(QUEUE_SIZE, DMA_ALIGN)?)
            } else {
                RxRing::Legacy(dma.coherent_array_zero_with_align::<RxDesc>(QUEUE_SIZE, DMA_ALIGN)?)
            };
            {
                // SAFETY: setup is exclusive until all queue parts are returned.
                let mut start = unsafe { queue_start.lock_raw() };
                start.bases[index] = (
                    tx.as_ref().map(|q| q.desc.dma_addr().as_u64()),
                    rx_desc.base(),
                );
                start.rss = rss;
            }
            let rx = Rtl8125RxQueue {
                dma: dma.clone(),
                index,
                regs,
                desc: rx_desc,
                dma_mask: dma.info().constraints().addr_mask,
                start: queue_start.clone(),
                filter: Arc::clone(&rx_filter),
                buffers: core::iter::repeat_with(|| None).take(QUEUE_SIZE).collect(),
                next_submit: 0,
                next_reclaim: 0,
                submitted: 0,
                reclaimed: 0,
                rx_errors: 0,
            };

            let sources: &[u16] = match (rss, index) {
                (false, _) => &[0],
                (true, 0) => &[0, 16, 21],
                (true, _) if second_tx => &[1, 18],
                (true, _) => &[1],
            };
            let mask = if rss {
                sources.iter().fold(0u32, |mask, &id| mask | (1 << id))
            } else {
                0
            };
            let irq_endpoints = sources
                .iter()
                .map(|&id| {
                    NetHardIrqEndpoint::new(
                        NetIrqSourceId::new(id),
                        Box::new(Rtl8125IrqHandler {
                            regs,
                            link_up: link_up.clone(),
                            mask,
                            source: 1 << id,
                            _mmio: _mmio.clone(),
                        }),
                    )
                })
                .collect();
            poll_groups.push(NetPollGroupParts {
                id: NetPollGroupId::new(index as u16),
                owner: Box::new(NetQueues {
                    tx,
                    rx: Some(rx),
                    control: Rtl8125IrqControl {
                        regs,
                        filter: rx_filter.clone(),
                        chip,
                        first_link_sample: index == 0,
                        queue_start: queue_start.clone(),
                        link_up: link_up.clone(),
                        mask,
                    },
                }),
                irq_endpoints,
            });
        }
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new(DRIVER_NAME, mac),
            control: Box::new(Rtl8125NetControl {
                mac,
                filter: rx_filter,
            }),
            wifi_control: None,
            poll_groups,
        })
    }
}

/// Exclusive control endpoint for one RTL8125 instance.
///
/// The hypervisor glue reaches the hardware RX filter through this endpoint, so
/// the capability belongs to the exact device published behind an interface.
/// It holds the shared [`RxFilter`], which owns the mapped register window and
/// serializes every `RX_CONFIG` update with the queue owners.
struct Rtl8125NetControl {
    mac: [u8; 6],
    filter: Arc<RxFilter>,
}

impl NetControlEndpoint for Rtl8125NetControl {
    fn mac_address(&mut self) -> core::result::Result<[u8; 6], NetError> {
        Ok(self.mac)
    }

    fn set_rx_mode(&mut self, mode: NetRxMode) -> core::result::Result<(), NetError> {
        self.filter.set_rx_mode(mode)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Shutdown {
    Gated(u64),
    Drain(u64),
    Drain8125B(u64),
    Settling(u64),
    Resetting(u64),
    Unconfirmed,
    Stopped,
}

struct Rtl8125IrqControl {
    mask: u32,
    regs: Regs,
    filter: Arc<RxFilter>,
    chip: ChipVersion,
    first_link_sample: bool,
    queue_start: QueueStart,
    link_up: Arc<AtomicBool>,
}

impl NetPollControl for Rtl8125IrqControl {
    fn quiesce(&mut self) -> core::result::Result<(), NetError> {
        if self.mask != 0 {
            self.regs.mask_vectors(self.mask);
        } else {
            self.regs.write_interrupt_mask(0);
        }
        self.regs.commit();
        Ok(())
    }

    fn poll_shutdown(
        &mut self,
        now_nanos: u64,
    ) -> core::result::Result<core::task::Poll<()>, NetError> {
        use core::task::Poll;

        use Shutdown::*;
        const GATE_DELAY_NS: u64 = 2_000_000;
        // Linux waits up to 42 x 100 us per FIFO condition, then still
        // attempts reset. Only reset completion can release the rings.
        const FIFO_TIMEOUT_NS: u64 = 4_200_000;
        // r8169 rtl_hw_reset allows 100 x 100 us for CmdReset to clear.
        const RESET_TIMEOUT_NS: u64 = 10_000_000;

        // SAFETY: all owners have quiesced. Only task context advances the
        // shared MAC state, releasing the guard between every hardware check.
        // Both owners observe one terminal result even if startup stopped
        // before the final RX refill. Never restart a timed-out reset.
        let mut start = unsafe { self.queue_start.lock_raw() };
        let regs = self.regs;
        start.shutdown = Some(match start.shutdown {
            None => {
                // Flush the PCI bus-master disable before touching the MAC.
                regs.commit();
                if self.mask != 0 {
                    regs.mask_vectors(u32::MAX);
                    regs.ack_vectors(u32::MAX);
                } else {
                    regs.write_interrupt_mask(0);
                    regs.write_interrupt_status(u32::MAX);
                }
                self.filter.close();
                regs.enable_rxdv_gate();
                regs.commit();
                Gated(now_nanos.saturating_add(GATE_DELAY_NS))
            }
            Some(Gated(until)) if now_nanos >= until => {
                if self.chip == ChipVersion::Rtl8125B {
                    regs.request_stop();
                    regs.commit();
                }
                Drain(now_nanos.saturating_add(FIFO_TIMEOUT_NS))
            }
            Some(Drain(until)) if regs.rxtx_empty() || now_nanos >= until => {
                if self.chip == ChipVersion::Rtl8125B {
                    Drain8125B(now_nanos.saturating_add(FIFO_TIMEOUT_NS))
                } else {
                    Settling(now_nanos.saturating_add(GATE_DELAY_NS))
                }
            }
            Some(Drain8125B(until)) if regs.rtl8125b_fifo_empty() || now_nanos >= until => {
                Settling(now_nanos.saturating_add(GATE_DELAY_NS))
            }
            Some(Settling(until)) if now_nanos >= until => {
                regs.request_reset();
                regs.commit();
                Resetting(now_nanos.saturating_add(RESET_TIMEOUT_NS))
            }
            Some(Resetting(_)) if !regs.reset_pending() => Stopped,
            Some(Resetting(until)) if now_nanos >= until => Unconfirmed,
            Some(Unconfirmed) => Unconfirmed,
            Some(Stopped) => Stopped,
            _ => return Ok(Poll::Pending),
        });
        match start.shutdown {
            Some(Stopped) => Ok(Poll::Ready(())),
            Some(Unconfirmed) => Err(NetError::DmaShutdownUnconfirmed),
            _ => Ok(Poll::Pending),
        }
    }

    fn rearm_and_check(
        &mut self,
        _now_nanos: u64,
    ) -> core::result::Result<NetRearmResult, NetError> {
        // Startup clears pending IRQs after probe. Resample once while
        // masked, and wake TX if a link event was lost in that window.
        // Only the owner of the link vector may publish this sample.
        if self.first_link_sample {
            // SAFETY: the startup guard serializes the final RX refill.
            if self.mask == 0 && !unsafe { self.queue_start.lock_raw() }.started {
                return Err(NetError::InvalidParts);
            }
            self.first_link_sample = false;
            let up = self.regs.link_up();
            if self.link_up.swap(up, Ordering::AcqRel) != up {
                return Ok(NetRearmResult::WorkPending(NetIrqSnapshot::TX));
            }
        }
        if self.mask != 0 {
            // The first owner may arm before its peer has filled RX. The
            // last refill starts DMA without modifying the V2 interrupt mask.
            let before = self.regs.pending_vectors(self.mask);
            self.regs.ack_vectors(before);
            self.regs.arm_vectors(self.mask);
            self.regs.commit();
            let after = self.regs.pending_vectors(self.mask);
            if before | after == 0 {
                return Ok(NetRearmResult::Idle);
            }
            self.regs.mask_vectors(self.mask);
            self.regs.ack_vectors(after);
            self.regs.commit();
            return Ok(NetRearmResult::WorkPending(vector_snapshot(
                self.regs,
                &self.link_up,
                before | after,
            )));
        }
        let before_status = self.regs.read_interrupt_status();
        let before = rtl8125_irq_snapshot(before_status);
        self.regs.write_interrupt_status(before_status);
        self.regs.write_interrupt_mask(DEFAULT_IRQ_MASK);
        self.regs.commit();
        let after_status = self.regs.read_interrupt_status();
        let pending = before.union(rtl8125_irq_snapshot(after_status));
        if pending == NetIrqSnapshot::empty() {
            Ok(NetRearmResult::Idle)
        } else {
            self.regs.write_interrupt_mask(0);
            self.regs.write_interrupt_status(after_status);
            self.regs.commit();
            if irq_has_link_change(before_status | after_status) {
                self.link_up.store(self.regs.link_up(), Ordering::Release);
            }
            Ok(NetRearmResult::WorkPending(pending))
        }
    }
}

struct Rtl8125IrqHandler {
    _mmio: Arc<Mmio>,
    mask: u32,
    source: u32,
    regs: Regs,
    link_up: Arc<AtomicBool>,
}

impl NetHardIrqHandler for Rtl8125IrqHandler {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        if self.mask != 0 {
            self.regs.mask_vectors(self.mask);
            self.regs.ack_vectors(self.source);
            self.regs.commit();
            return NetHardIrqResult::Schedule(vector_snapshot(
                self.regs,
                &self.link_up,
                self.source,
            ));
        }
        let status = self.regs.read_interrupt_status();
        let snapshot = rtl8125_irq_snapshot(status);
        if snapshot == NetIrqSnapshot::empty() {
            return NetHardIrqResult::Spurious;
        }

        self.regs.write_interrupt_mask(0);
        self.regs.write_interrupt_status(status);
        self.regs.commit();
        if irq_has_link_change(status) {
            self.link_up.store(self.regs.link_up(), Ordering::Release);
        }
        NetHardIrqResult::Schedule(snapshot)
    }
}

fn vector_snapshot(regs: Regs, link_up: &AtomicBool, bits: u32) -> NetIrqSnapshot {
    let mut snapshot = NetIrqSnapshot::empty();
    if bits & 3 != 0 {
        snapshot = NetIrqSnapshot::RX;
    }
    if bits & (1 << 21) != 0 {
        link_up.store(regs.link_up(), Ordering::Release);
    }
    if bits & ((1 << 16) | (1 << 18) | (1 << 21)) != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    snapshot
}

fn rtl8125_irq_snapshot(status: u32) -> NetIrqSnapshot {
    if status == 0 || status == u32::MAX {
        return NetIrqSnapshot::empty();
    }

    let mut snapshot = NetIrqSnapshot::empty();
    if irq_has_tx_event(status) {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    if irq_has_rx_event(status) {
        snapshot = snapshot.union(NetIrqSnapshot::RX);
    }
    if irq_has_link_change(status) {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    snapshot
}

fn rtl8125_xid(regs: Regs) -> u16 {
    ((regs.read_tx_config() >> 20) & 0x0fcf) as u16
}

fn read_status(regs: Regs) -> Rtl8125Status {
    Rtl8125Status {
        phy_status: regs.read_phy_status(),
        chip_cmd: regs.read_chip_cmd(),
        mcu: regs.read_mcu(),
        intr_status: regs.read_interrupt_status(),
        intr_mask: regs.read_interrupt_mask(),
        rx_config: regs.read_rx_config(),
        tx_config: regs.read_tx_config(),
        cplus_cmd: regs.read_cplus_cmd(),
        rx_desc_base: regs.read_rx_desc_base(),
    }
}

fn chip_version(xid: u16) -> ChipVersion {
    if xid & 0x07cf == 0x0641 {
        ChipVersion::Rtl8125B
    } else if xid & 0x07cf == 0x0609 {
        ChipVersion::Rtl8125A
    } else {
        ChipVersion::Unknown(xid)
    }
}

fn is_valid_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac != [0xff; 6] && mac[0] & 1 == 0
}

const _: () = {
    assert!(size_of::<TxDesc>() == 16);
    assert!(size_of::<RxDesc>() == 16);
};

#[cfg(test)]
mod tests {
    use core::{ptr::NonNull, sync::atomic::AtomicUsize};

    use mmio_api::{MapError, MmioRaw};

    use super::*;
    use crate::registers::RX_CONFIG;

    /// Minimal host lock backend for the `ax_sync` crate interface.
    ///
    /// `RxFilter` serializes its `RX_CONFIG` updates with `ax_sync::SpinLock`,
    /// and a host test binary has no kernel runtime to provide that interface,
    /// so this module links a plain atomic spin backend for the test, the same
    /// way the other driver host tests do.
    struct HostSpinOps;

    use ax_sync::spin::{RawSpinOps, SpinOps, SpinRequest, SpinState, SpinStorage};

    // SAFETY: this host fixture uses atomics for exclusive access and supplies
    // no kernel scheduling or IRQ operations. Every success is paired with one
    // Release store, using the same originating host thread's acquisition token.
    #[ax_sync::impl_extern_trait]
    unsafe impl SpinOps for HostSpinOps {
        fn init(_: &mut SpinStorage) {}

        fn lock(req: SpinRequest<'_>) -> SpinState {
            while !try_host_spin(req.storage()) {
                core::hint::spin_loop();
            }
            host_spin_state(&req)
        }

        fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
            try_host_spin(req.storage()).then(|| host_spin_state(&req))
        }

        unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
            release_host_spin(storage, state);
        }

        fn is_locked(storage: &SpinStorage) -> bool {
            host_spin_word(storage).load(Ordering::Acquire)
        }

        fn destroy(_: &mut SpinStorage) {}
    }

    // SAFETY: this host atomic operation does not change execution context.
    // The same word excludes all raw and ordinary contenders.
    #[ax_sync::impl_extern_trait]
    unsafe impl RawSpinOps for HostSpinOps {
        unsafe fn lock_raw(req: SpinRequest<'_>) -> SpinState {
            while !try_host_spin(req.storage()) {
                core::hint::spin_loop();
            }
            host_spin_state(&req)
        }

        unsafe fn try_lock_raw(req: SpinRequest<'_>) -> Option<SpinState> {
            try_host_spin(req.storage()).then(|| host_spin_state(&req))
        }

        unsafe fn unlock_raw(storage: &SpinStorage, state: SpinState) {
            release_host_spin(storage, state);
        }
    }

    fn host_spin_word(storage: &SpinStorage) -> &AtomicBool {
        // SAFETY: this provider never replaces its const-ready atomic word.
        unsafe { storage.native() }
    }

    fn try_host_spin(storage: &SpinStorage) -> bool {
        host_spin_word(storage)
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    fn host_spin_state(_req: &SpinRequest<'_>) -> SpinState {
        SpinState::new(())
    }

    fn release_host_spin(storage: &SpinStorage, state: SpinState) {
        // SAFETY: this provider always returns a unit token.
        unsafe { state.take::<()>() };
        host_spin_word(storage).store(false, Ordering::Release);
    }

    /// Independent page-aligned register windows the fake can hand out.
    const FAKE_WINDOW_COUNT: usize = 4;

    /// One page-aligned register window backed by static storage.
    ///
    /// A real MMIO window is page aligned, which also satisfies the alignment
    /// the opaque `Registers` block needs; a plain byte buffer would only be
    /// byte aligned. `repr(C)` is what makes the window start at its field, so
    /// the `base + index * size_of::<FakeWindow>()` and field-0 address used
    /// below are guaranteed rather than incidental.
    #[repr(C, align(4096))]
    struct FakeWindow(core::cell::UnsafeCell<[u8; RTL8125_REGS_SIZE]>);

    // SAFETY: `FakeMmio` claims a window before handing it out and releases it
    // in `iounmap`, so a window is behind at most one live mapping and its only
    // mutation is through that mapping's `*mut u8`.
    unsafe impl Sync for FakeWindow {}

    static FAKE_WINDOWS: [FakeWindow; FAKE_WINDOW_COUNT] =
        [const { FakeWindow(core::cell::UnsafeCell::new([0; RTL8125_REGS_SIZE])) };
            FAKE_WINDOW_COUNT];

    /// Fake `MmioOp` backed by those static windows.
    ///
    /// The windows are real memory, so the driver's register read-modify-writes
    /// run through the production `Regs`/`RxFilter` path instead of a modelled
    /// policy function. Each mapping is paired: `iounmap` releases the window it
    /// was handed, so nothing leaks.
    struct FakeMmio {
        claimed: AtomicUsize,
    }

    impl FakeMmio {
        /// Reserves one free window for the calling mapping.
        fn claim(&self) -> Option<usize> {
            let mask = (1usize << FAKE_WINDOW_COUNT) - 1;
            let mut claimed = self.claimed.load(Ordering::Relaxed);
            loop {
                let free = !claimed & mask;
                if free == 0 {
                    return None;
                }
                let index = free.trailing_zeros() as usize;
                match self.claimed.compare_exchange_weak(
                    claimed,
                    claimed | 1 << index,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return Some(index),
                    Err(current) => claimed = current,
                }
            }
        }

        /// Releases the window `iounmap` was called with.
        fn release(&self, mmio: &MmioRaw) {
            let base = FAKE_WINDOWS.as_ptr() as usize;
            let stride = core::mem::size_of::<FakeWindow>();
            let addr = mmio.as_ptr() as usize;
            assert!(
                addr >= base && (addr - base).is_multiple_of(stride),
                "iounmap of a mapping this fake did not hand out"
            );
            let index = (addr - base) / stride;
            assert!(
                index < FAKE_WINDOW_COUNT,
                "iounmap of an unknown fake window"
            );
            self.claimed.fetch_and(!(1 << index), Ordering::Release);
        }
    }

    impl MmioOp for FakeMmio {
        // The trait requires the prelude `Result`, which the crate-wide
        // `Result<T>` alias would otherwise shadow.
        fn ioremap(&self, _addr: MmioAddr, size: usize) -> core::result::Result<MmioRaw, MapError> {
            if size == 0 || size > RTL8125_REGS_SIZE {
                return Err(MapError::Invalid);
            }
            let index = self.claim().ok_or(MapError::NoMemory)?;
            let ptr = FAKE_WINDOWS[index].0.get().cast::<u8>();
            // SAFETY: the window was just claimed for this mapping, so no other
            // mapping aliases it, and it is at least `size` bytes long.
            unsafe { ptr.write_bytes(0, size) };
            // SAFETY: the claimed static window is page aligned and lives
            // until the paired iounmap releases the claim.
            Ok(unsafe { MmioRaw::new(MmioAddr::from(0usize), NonNull::new_unchecked(ptr), size) })
        }

        fn iounmap(&self, mmio: &MmioRaw) {
            self.release(mmio);
        }
    }

    static FAKE_MMIO: FakeMmio = FakeMmio {
        claimed: AtomicUsize::new(0),
    };

    /// Maps one fake register window and builds the production RX filter on it.
    fn rx_filter() -> (Regs, Arc<RxFilter>) {
        let mmio = Arc::new(
            mmio_api::ioremap(MmioAddr::from(0usize), RTL8125_REGS_SIZE)
                .expect("fake MMIO mapping"),
        );
        let regs = Regs::new(mmio.as_nonnull_ptr());
        (regs, RxFilter::new(regs, mmio))
    }

    fn rx_config(regs: Regs) -> u32 {
        regs.read_rx_config()
    }

    /// The one hardware bit that enables guest-MAC acceptance, taken from the
    /// `registers::RX_CONFIG` contract.
    const ACCEPT_ALL_PHYS_BIT: u32 = RX_CONFIG::ACCEPT_ALL_PHYS::SET.value;

    #[test]
    fn rx_filter_and_link_follow_device_start_and_shutdown() {
        mmio_api::init(&FAKE_MMIO);
        let (regs_a, filter_a) = rx_filter();
        let (regs_b, filter_b) = rx_filter();

        // Both instances start host-only and program the same value.
        filter_a.program_start();
        filter_b.program_start();
        let host_only_a = rx_config(regs_a);
        let host_only_b = rx_config(regs_b);
        assert_eq!(host_only_a, host_only_b);
        assert_eq!(host_only_a & ACCEPT_ALL_PHYS_BIT, 0);

        // Enabling guest-MAC acceptance on A sets exactly the ACCEPT_ALL_PHYS
        // bit and leaves every other `RX_CONFIG` bit as it was. B keeps its
        // host-only filter even across its own start, which a
        // process-wide flag would flip.
        filter_a.set_rx_mode(NetRxMode::all_unicast()).unwrap();
        let enabled_a = rx_config(regs_a);
        assert_eq!(enabled_a, host_only_a | ACCEPT_ALL_PHYS_BIT);
        filter_b.program_start();
        assert_eq!(rx_config(regs_b), host_only_b);

        // A keeps its guest-MAC mode across its own start.
        filter_a.program_start();
        assert_eq!(rx_config(regs_a), enabled_a);
        assert_eq!(rx_config(regs_b), host_only_b);

        // Disabling restores A's host-only filter and leaves B untouched.
        filter_a.set_rx_mode(NetRxMode::normal()).unwrap();
        assert_eq!(rx_config(regs_a), host_only_a);
        filter_b.program_start();
        assert_eq!(rx_config(regs_b), host_only_b);

        // A start after disabling stays host-only.
        filter_a.program_start();
        assert_eq!(rx_config(regs_a), host_only_a);

        let mut owner = Rtl8125IrqControl {
            regs: regs_a,
            filter: filter_a.clone(),
            chip: ChipVersion::Rtl8125B,
            mask: 1 | (1 << 16) | (1 << 21),
            first_link_sample: true,
            link_up: Arc::new(AtomicBool::new(true)),
            queue_start: Arc::new(RawSpinLock::new(QueueStartState {
                started: true,
                rss: true,
                ..Default::default()
            })),
        };
        // Probe saw carrier, but the pending link-down IRQ was cleared.
        assert_eq!(
            owner.rearm_and_check(0).unwrap(),
            NetRearmResult::WorkPending(NetIrqSnapshot::TX)
        );
        assert!(!owner.link_up.load(Ordering::Acquire));
        assert_eq!(owner.rearm_and_check(0).unwrap(), NetRearmResult::Idle);

        owner.quiesce().unwrap();
        assert!(owner.poll_shutdown(0).unwrap().is_pending());
        assert!(filter_a.set_rx_mode(NetRxMode::all_unicast()).is_err());
        assert_eq!(rx_config(regs_a), host_only_a & !0x3f);
        assert_eq!(rx_config(regs_b), host_only_b);

        assert!(owner.poll_shutdown(1_999_999).unwrap().is_pending());
        assert_eq!(regs_a.read_chip_cmd(), 0);
        assert!(owner.poll_shutdown(2_000_000).unwrap().is_pending());
        assert_eq!(regs_a.read_chip_cmd(), 0x80);
        regs_a.simulate_fifo_status(0x30, 0);
        assert!(owner.poll_shutdown(2_100_000).unwrap().is_pending());
        assert!(owner.poll_shutdown(2_200_000).unwrap().is_pending());
        regs_a.simulate_fifo_status(0x30, 0x0103);
        assert!(owner.poll_shutdown(2_300_000).unwrap().is_pending());
        assert!(owner.poll_shutdown(4_299_999).unwrap().is_pending());
        assert!(!regs_a.reset_pending());
        assert!(owner.poll_shutdown(4_300_000).unwrap().is_pending());
        assert!(regs_a.reset_pending());
        assert!(owner.poll_shutdown(4_400_000).unwrap().is_pending());
        regs_a.simulate_reset_complete();
        assert!(owner.poll_shutdown(4_500_000).unwrap().is_ready());

        check_incomplete_start_shutdown(regs_b, filter_b);
    }

    fn check_incomplete_start_shutdown(regs: Regs, filter: Arc<RxFilter>) {
        let start = Arc::new(RawSpinLock::new(QueueStartState {
            rss: true,
            rx_ready: 1,
            ..Default::default()
        }));
        let link_up = Arc::new(AtomicBool::new(false));
        let owner = |mask| Rtl8125IrqControl {
            regs,
            filter: filter.clone(),
            chip: ChipVersion::Rtl8125B,
            mask,
            first_link_sample: false,
            link_up: link_up.clone(),
            queue_start: start.clone(),
        };
        let mut first = owner(1 | (1 << 16) | (1 << 21));
        let mut second = owner((1 << 1) | (1 << 18));
        first.quiesce().unwrap();
        second.quiesce().unwrap();

        // Neither FIFO reports empty. Each wait has a separate deadline
        // shared by both owners, even when only one ring was filled.
        assert!(second.poll_shutdown(0).unwrap().is_pending());
        assert!(first.poll_shutdown(2_000_000).unwrap().is_pending());
        assert!(second.poll_shutdown(6_200_000).unwrap().is_pending());
        assert!(first.poll_shutdown(10_400_000).unwrap().is_pending());
        assert!(second.poll_shutdown(12_400_000).unwrap().is_pending());
        assert!(regs.reset_pending());
        assert!(first.poll_shutdown(22_399_999).unwrap().is_pending());
        assert!(matches!(
            second.poll_shutdown(22_400_000),
            Err(NetError::DmaShutdownUnconfirmed)
        ));
        // A late hardware completion cannot undo quarantine for the peer.
        regs.simulate_reset_complete();
        assert!(matches!(
            first.poll_shutdown(22_500_000),
            Err(NetError::DmaShutdownUnconfirmed)
        ));
    }
}
