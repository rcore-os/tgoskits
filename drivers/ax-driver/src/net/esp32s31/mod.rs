//! ESP32-S31 DWMAC 3.70a Ethernet driver (RGMII, YT8531 PHY).
//!
//! The GMAC and its descriptors exchange DMA traffic through the internal
//! SRAM coherent pool at `0x2F04_0000` (56 KiB); the PSRAM region has an
//! uncached alias and is not usable for coherent DMA without extra cache
//! maintenance around every descriptor and buffer access. The driver owns a
//! fixed free list over that pool and implements [`DmaOp`] directly so that
//! `rd-net` queue buffers, replacement tokens and descriptor rings all stay
//! inside the same 32-bit coherent aperture.

mod dma;
mod phy;
mod soc;

use alloc::{boxed::Box, format, sync::Arc, vec};
use core::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use ax_sync::RawSpinLock;
use dma::{
    BUF_SIZE, DES0_ES, DES0_FL_MASK, DES0_FL_SHIFT, DES0_FS, DES0_LS, DES0_OWN, DESC_SIZE,
    DESC_WORDS, DMA_ABNORMAL_EVENTS, DMA_EVENT_MASK, DMA_LINE_INTR, DMA_NORMAL_SUMMARY,
    DMA_RX_COMPLETE, DMA_RX_STOPPED, DMA_TX_STOPPED, ERDES1_SAC, ESP32S31_DMA, RING_ALIGN,
    RX_DESCS, TDES0_FS, TDES0_LS, TDES0_TCH, TX_DESCS, desc_read, desc_write, dma_fence,
    init_dma_pool, init_rx_descriptor_chain, init_tx_descriptor_chain, snapshot_from_status,
};
use dma_api::{DeviceDma, DmaCoherency, DmaConstraints, DmaDeviceInfo, DmaDomainId};
use log::{info, warn};
use rd_net::{
    DmaBuffer, IRxQueue, ITxQueue, NetControlEndpoint, NetDevice, NetDeviceInfo, NetDeviceParts,
    NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot,
    NetIrqSourceId, NetPollGroupId, NetPollGroupParts, NetPollIrqControl, NetQueueId,
    NetQueuePairParts, NetRearmResult, NetRxMode, QueueConfig, RxCompletion, SubmitError,
};
use rdrive::{probe::OnProbeError, register::ProbeFdt};
use soc::{
    CNNT_EMAC_REF_CTRL, DMA_AAL, DMA_ATDS, DMA_AXI_BUS_MODE, DMA_BUS_MODE, DMA_CONTROL,
    DMA_HW_FEATURE, DMA_INTR_ENA, DMA_MB, DMA_OP_FTF, DMA_OP_OSF, DMA_OP_SR, DMA_OP_ST,
    DMA_RCV_BASE_ADDR, DMA_RCV_POLL_DEMAND, DMA_RX_WATCHDOG, DMA_STATUS, DMA_SWR, DMA_TX_BASE_ADDR,
    DMA_XMT_POLL_DEMAND, EMAC_BASE, GMAC_ADDR0_HIGH, GMAC_ADDR0_LOW, GMAC_CONTROL,
    GMAC_FRAME_FILTER, GMAC_RGSMIIIS, GMAC_VERSION, MAC_DM, MAC_FES, MAC_IPC, MAC_PS, MAC_RE,
    MAC_TE, Regs, valid_mac,
};

use crate::{DriverGeneric, binding_info_from_fdt, net::PlatformDeviceNet};

const DEVICE_NAME: &str = "esp32s31-dwmac";
const DRIVER_COMPATIBLE: &str = "esp,esp32s31-dwmac";

const LINK_POLL_INTERVAL_NS: u64 = 500_000_000;
const TX_POLL_INTERVAL_NS: u64 = 1_000_000;

const ETH_HEADER_AND_FCS: usize = 18;
const FCS_LEN: usize = 4;

const QUEUE_ID: NetQueueId = NetQueueId::new(0);
const GROUP_ID: NetPollGroupId = NetPollGroupId::new(0);
const IRQ_SOURCE: NetIrqSourceId = NetIrqSourceId::new(0);

const DEFAULT_MAC_ADDRESS: [u8; 6] = [0x02, 0x53, 0x31, 0x00, 0x00, 0x01];

crate::model_register!(
    name: "ESP32-S31 DWMAC",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &[DRIVER_COMPATIBLE],
        on_probe: probe_fdt,
    }],
);

fn mac_from_fdt(node: rdrive::probe::fdt::NodeType<'_>) -> Option<[u8; 6]> {
    for name in ["local-mac-address", "mac-address"] {
        let Some(property) = node.as_node().get_property(name) else {
            continue;
        };
        let bytes = &property.data;
        if bytes.len() >= 6 {
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&bytes[..6]);
            if valid_mac(mac) {
                return Some(mac);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Device state and probe
// ---------------------------------------------------------------------------

struct GmacState {
    regs: Regs,
    phy_addr: u32,
    tx_ring: dma_api::CoherentArray<u32>,
    rx_ring: dma_api::CoherentArray<u32>,
    tx_buffers: [Option<DmaBuffer>; TX_DESCS],
    rx_buffers: [Option<DmaBuffer>; RX_DESCS],
    tx_next: usize,
    tx_busy: usize,
    rx_fill: usize,
    rx_busy: usize,
    started: bool,
    link_up: bool,
    speed_mbps: u32,
    full_duplex: bool,
    next_link_poll_ns: u64,
}

impl GmacState {
    fn take_hardware_status(&self) -> u32 {
        let status = self.regs.read(DMA_STATUS);
        if status == 0 || status == u32::MAX {
            return 0;
        }
        self.regs.write(DMA_STATUS, status);
        if status & DMA_LINE_INTR != 0 {
            let _ = self.regs.read(GMAC_RGSMIIIS);
        }
        status & DMA_EVENT_MASK
    }

    fn handle_status(&mut self, status: u32) {
        if status == 0 {
            return;
        }
        if status & DMA_LINE_INTR != 0 {
            let _ = self.regs.read(GMAC_RGSMIIIS);
        }
        if status & DMA_ABNORMAL_EVENTS != 0 {
            warn!(
                "{DEVICE_NAME}: DMA error status={status:#010x}, bus={:#010x}, axi={:#010x}",
                self.regs.read(DMA_BUS_MODE),
                self.regs.read(DMA_AXI_BUS_MODE)
            );
        }
        // Restart suspended engines; a normal completion never sets these.
        if status & DMA_TX_STOPPED != 0 {
            self.regs.update(DMA_CONTROL, |v| v | DMA_OP_ST);
            self.regs.write(DMA_XMT_POLL_DEMAND, 0);
        }
        if status & DMA_RX_STOPPED != 0 {
            self.regs.update(DMA_CONTROL, |v| v | DMA_OP_SR);
            self.regs.write(DMA_RCV_POLL_DEMAND, 0);
        }
    }

    fn apply_link(&self) {
        let hz = match self.speed_mbps {
            1000 => 125_000_000,
            100 => 25_000_000,
            _ => 2_500_000,
        };
        self.regs.set_ref_clock(hz);
        self.regs.update(GMAC_CONTROL, |mut ctrl| {
            ctrl &= !(MAC_PS | MAC_FES | MAC_DM);
            if self.speed_mbps != 1000 {
                ctrl |= MAC_PS;
            }
            if self.speed_mbps == 100 {
                ctrl |= MAC_FES;
            }
            if self.full_duplex {
                ctrl |= MAC_DM;
            }
            ctrl
        });
        info!(
            "{DEVICE_NAME}: link up at {} Mb/s {} duplex (ref_ctrl={:#010x})",
            self.speed_mbps,
            if self.full_duplex { "full" } else { "half" },
            self.regs.read_cnnt(CNNT_EMAC_REF_CTRL)
        );
    }

    fn maybe_poll_link(&mut self, now_nanos: u64) -> bool {
        if now_nanos < self.next_link_poll_ns {
            return false;
        }
        self.next_link_poll_ns = now_nanos.saturating_add(LINK_POLL_INTERVAL_NS);
        let (up, speed, full) = self.regs.phy_link(self.phy_addr);
        if up == self.link_up && (!up || (speed == self.speed_mbps && full == self.full_duplex)) {
            return false;
        }
        if up {
            self.link_up = true;
            self.speed_mbps = speed;
            self.full_duplex = full;
            self.apply_link();
        } else {
            self.link_up = false;
            info!("{DEVICE_NAME}: link down");
        }
        true
    }

    fn rx_posted(&self) -> usize {
        self.rx_buffers
            .iter()
            .filter(|buffer| buffer.is_some())
            .count()
    }

    fn tx_pending(&self) -> bool {
        self.tx_buffers.iter().any(Option::is_some)
    }

    fn start_engines(&mut self) {
        let rx_ring_dma = self.rx_ring.dma_addr().as_u64() as u32;
        let tx_ring_dma = self.tx_ring.dma_addr().as_u64() as u32;
        dma_fence();
        self.regs.write(DMA_RCV_BASE_ADDR, rx_ring_dma);
        self.regs.write(DMA_TX_BASE_ADDR, tx_ring_dma);
        self.regs.write(DMA_RX_WATCHDOG, 0);
        self.regs.write(DMA_INTR_ENA, 0);
        self.regs.write(DMA_STATUS, u32::MAX);
        // Starting TX DMA before MAC TE can hang the MAC on this revision.
        self.regs.update(GMAC_CONTROL, |v| v | MAC_TE);
        self.regs.update(DMA_CONTROL, |v| v | DMA_OP_ST);
        self.regs.update(DMA_CONTROL, |v| v | DMA_OP_SR);
        self.regs.update(GMAC_CONTROL, |v| v | MAC_RE);
        self.regs
            .write(DMA_INTR_ENA, DMA_RX_COMPLETE | DMA_NORMAL_SUMMARY);
        self.started = true;
        info!(
            "{DEVICE_NAME}: DMA started (gmii={:#010x} hw={:#010x} bus={:#010x} op={:#010x})",
            self.regs.read(GMAC_VERSION),
            self.regs.read(DMA_HW_FEATURE),
            self.regs.read(DMA_BUS_MODE),
            self.regs.read(DMA_CONTROL),
        );
    }

    fn reset_dma(&self) -> Result<(), NetError> {
        self.regs.update(DMA_BUS_MODE, |v| v | DMA_SWR);
        for _ in 0..200_000 {
            if self.regs.read(DMA_BUS_MODE) & DMA_SWR == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        warn!("{DEVICE_NAME}: DMA soft reset timed out");
        Err(NetError::DmaShutdownUnconfirmed)
    }

    fn mac_init(&self, mac: [u8; 6]) {
        self.regs
            .write(GMAC_CONTROL, MAC_PS | MAC_FES | MAC_DM | MAC_IPC);
        self.regs.write(GMAC_FRAME_FILTER, 0);
        let [m0, m1, m2, m3, m4, m5] = mac;
        self.regs
            .write(GMAC_ADDR0_HIGH, ((m5 as u32) << 8 | m4 as u32) | (1 << 31));
        self.regs.write(
            GMAC_ADDR0_LOW,
            (m3 as u32) << 24 | (m2 as u32) << 16 | (m1 as u32) << 8 | m0 as u32,
        );
    }

    fn dma_init(&self) -> Result<(), NetError> {
        // Both thresholds are 64 bytes; RX has only 256 bytes of FIFO.
        self.regs.write(DMA_CONTROL, DMA_OP_FTF);
        for _ in 0..200_000 {
            if self.regs.read(DMA_CONTROL) & DMA_OP_FTF == 0 {
                self.regs.write(DMA_CONTROL, DMA_OP_OSF);
                // Shared 16-beat PBL, no x8 multiplier on the S31 AXI bus.
                self.regs
                    .write(DMA_BUS_MODE, DMA_MB | DMA_AAL | (16 << 8) | DMA_ATDS);
                return Ok(());
            }
            core::hint::spin_loop();
        }
        warn!("{DEVICE_NAME}: TX FIFO flush timed out");
        Err(NetError::DmaShutdownUnconfirmed)
    }
}

struct GmacNet {
    inner: Arc<RawSpinLock<GmacState>>,
    irq_state: Arc<GmacIrqState>,
    mac_address: [u8; 6],
}

impl DriverGeneric for GmacNet {
    fn name(&self) -> &str {
        DEVICE_NAME
    }
}

struct GmacIrqState {
    pending_status: AtomicU32,
}

impl GmacIrqState {
    const fn new() -> Self {
        Self {
            pending_status: AtomicU32::new(0),
        }
    }

    fn publish(&self, status: u32) {
        self.pending_status.fetch_or(status, Ordering::Release);
    }

    fn take(&self) -> u32 {
        self.pending_status.swap(0, Ordering::AcqRel)
    }
}

struct GmacIrqHandler {
    inner: Arc<RawSpinLock<GmacState>>,
    irq_state: Arc<GmacIrqState>,
}

impl NetHardIrqHandler for GmacIrqHandler {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        let events = {
            let inner = self.inner.lock_irqsave();
            let status = inner.regs.read(DMA_STATUS);
            if status == 0 || status == u32::MAX {
                return NetHardIrqResult::Spurious;
            }
            inner.regs.write(DMA_STATUS, status);
            if status & DMA_LINE_INTR != 0 {
                let _ = inner.regs.read(GMAC_RGSMIIIS);
            }
            let events = status & DMA_EVENT_MASK;
            if events == 0 {
                return NetHardIrqResult::Spurious;
            }
            inner.regs.write(DMA_INTR_ENA, 0);
            events
        };
        self.irq_state.publish(events);
        NetHardIrqResult::Schedule(snapshot_from_status(events))
    }
}

struct GmacIrqControl {
    inner: Arc<RawSpinLock<GmacState>>,
    irq_state: Arc<GmacIrqState>,
}

impl NetPollIrqControl for GmacIrqControl {
    fn quiesce(&mut self) -> Result<(), NetError> {
        self.inner.lock_irqsave().regs.write(DMA_INTR_ENA, 0);
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), NetError> {
        let mut inner = self.inner.lock_irqsave();
        inner.regs.write(DMA_INTR_ENA, 0);
        inner
            .regs
            .update(DMA_CONTROL, |v| v & !(DMA_OP_SR | DMA_OP_ST));
        inner.regs.update(GMAC_CONTROL, |v| v & !(MAC_RE | MAC_TE));
        inner.started = false;
        dma_fence();
        inner.reset_dma()
    }

    fn rearm_and_check(&mut self, now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let mut inner = self.inner.lock_irqsave();
        let mut pending = self.irq_state.take();
        pending |= inner.take_hardware_status();

        let link_changed = inner.maybe_poll_link(now_nanos);
        if !inner.started && inner.rx_posted() > 0 {
            inner.start_engines();
        }
        inner.handle_status(pending);

        if pending != 0 {
            return Ok(NetRearmResult::WorkPending(snapshot_from_status(pending)));
        }
        if link_changed {
            return Ok(NetRearmResult::WorkPending(NetIrqSnapshot::ERROR));
        }

        inner
            .regs
            .write(DMA_INTR_ENA, DMA_RX_COMPLETE | DMA_NORMAL_SUMMARY);
        dma_fence();
        let mut raced = self.irq_state.take();
        raced |= inner.take_hardware_status();
        if raced != 0 {
            inner.regs.write(DMA_INTR_ENA, 0);
            inner.handle_status(raced);
            return Ok(NetRearmResult::WorkPending(snapshot_from_status(raced)));
        }

        let mut deadline = inner.next_link_poll_ns;
        if inner.tx_pending() {
            deadline = deadline.min(now_nanos.saturating_add(TX_POLL_INTERVAL_NS));
        }
        let deadline = deadline.max(now_nanos.saturating_add(1));
        Ok(NetRearmResult::RetryAt {
            deadline_nanos: deadline,
        })
    }
}

struct GmacTxQueue {
    inner: Arc<RawSpinLock<GmacState>>,
}

impl ITxQueue for GmacTxQueue {
    fn id(&self) -> NetQueueId {
        QUEUE_ID
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: u32::MAX as u64,
            align: RING_ALIGN,
            buf_size: BUF_SIZE,
            ring_size: TX_DESCS,
        }
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        let len = buffer.len();
        if len == 0 || len > BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        let bus_addr = buffer.bus_addr();
        if bus_addr > u32::MAX as u64 {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        let mut inner = self.inner.lock_irqsave();
        if !inner.link_up {
            return Err(SubmitError::new(buffer, NetError::LinkDown));
        }
        let index = inner.tx_next;
        if inner.tx_buffers[index].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        let status = desc_read(inner.tx_ring.as_ptr().cast(), index, 0);
        if status & DES0_OWN != 0 {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        let ring_dma = inner.tx_ring.dma_addr().as_u64() as u32;
        let next = ring_dma + ((index + 1) % TX_DESCS) as u32 * DESC_SIZE as u32;
        dma_fence();
        desc_write(inner.tx_ring.as_ptr().cast(), index, 3, next);
        desc_write(inner.tx_ring.as_ptr().cast(), index, 2, bus_addr as u32);
        desc_write(inner.tx_ring.as_ptr().cast(), index, 1, len as u32);
        dma_fence();
        let flags = TDES0_FS | TDES0_LS | TDES0_TCH;
        desc_write(inner.tx_ring.as_ptr().cast(), index, 0, flags | DES0_OWN);
        dma_fence();
        inner.tx_buffers[index] = Some(buffer);
        inner.tx_next = (index + 1) % TX_DESCS;
        inner.regs.write(DMA_XMT_POLL_DEMAND, 0);
        Ok(())
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        let mut inner = self.inner.lock_irqsave();
        let index = inner.tx_busy;
        inner.tx_buffers[index].as_ref()?;
        let status = desc_read(inner.tx_ring.as_ptr().cast(), index, 0);
        if status & DES0_OWN != 0 {
            return None;
        }
        if status & DES0_ES != 0 {
            warn!("{DEVICE_NAME}: TX descriptor error at {index}: status={status:#010x}");
        }
        let ring_dma = inner.tx_ring.dma_addr().as_u64() as u32;
        let next = ring_dma + ((index + 1) % TX_DESCS) as u32 * DESC_SIZE as u32;
        desc_write(inner.tx_ring.as_ptr().cast(), index, 0, TDES0_TCH);
        desc_write(inner.tx_ring.as_ptr().cast(), index, 1, 0);
        desc_write(inner.tx_ring.as_ptr().cast(), index, 2, 0);
        desc_write(inner.tx_ring.as_ptr().cast(), index, 3, next);
        let buffer = inner.tx_buffers[index].take()?;
        inner.tx_busy = (index + 1) % TX_DESCS;
        Some(buffer)
    }
}

struct GmacRxQueue {
    inner: Arc<RawSpinLock<GmacState>>,
}

impl IRxQueue for GmacRxQueue {
    fn id(&self) -> NetQueueId {
        QUEUE_ID
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: u32::MAX as u64,
            align: RING_ALIGN,
            buf_size: BUF_SIZE,
            ring_size: RX_DESCS,
        }
    }

    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        if buffer.capacity() < BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        let bus_addr = buffer.bus_addr();
        if bus_addr > u32::MAX as u64 {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        let mut inner = self.inner.lock_irqsave();
        let index = inner.rx_fill;
        if inner.rx_buffers[index].is_some() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        let status = desc_read(inner.rx_ring.as_ptr().cast(), index, 0);
        if status & DES0_OWN != 0 {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        let ring_dma = inner.rx_ring.dma_addr().as_u64() as u32;
        let next = ring_dma + ((index + 1) % RX_DESCS) as u32 * DESC_SIZE as u32;
        dma_fence();
        desc_write(inner.rx_ring.as_ptr().cast(), index, 3, next);
        desc_write(inner.rx_ring.as_ptr().cast(), index, 2, bus_addr as u32);
        desc_write(
            inner.rx_ring.as_ptr().cast(),
            index,
            1,
            BUF_SIZE as u32 | ERDES1_SAC,
        );
        dma_fence();
        desc_write(inner.rx_ring.as_ptr().cast(), index, 0, DES0_OWN);
        dma_fence();
        inner.rx_buffers[index] = Some(buffer);
        inner.rx_fill = (index + 1) % RX_DESCS;
        if inner.started {
            inner.regs.write(DMA_RCV_POLL_DEMAND, 0);
        }
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        let mut inner = self.inner.lock_irqsave();
        let index = inner.rx_busy;
        inner.rx_buffers[index].as_ref()?;
        let status = desc_read(inner.rx_ring.as_ptr().cast(), index, 0);
        if status & DES0_OWN != 0 {
            return None;
        }
        let length = ((status & DES0_FL_MASK) >> DES0_FL_SHIFT) as usize;
        let ring_dma = inner.rx_ring.dma_addr().as_u64() as u32;
        let next = ring_dma + ((index + 1) % RX_DESCS) as u32 * DESC_SIZE as u32;
        desc_write(inner.rx_ring.as_ptr().cast(), index, 3, next);
        desc_write(inner.rx_ring.as_ptr().cast(), index, 2, 0);
        desc_write(
            inner.rx_ring.as_ptr().cast(),
            index,
            1,
            BUF_SIZE as u32 | ERDES1_SAC,
        );
        desc_write(inner.rx_ring.as_ptr().cast(), index, 0, 0);
        let buffer = inner.rx_buffers[index].take()?;
        inner.rx_busy = (index + 1) % RX_DESCS;
        let valid = status & DES0_ES == 0
            && status & (DES0_FS | DES0_LS) == (DES0_FS | DES0_LS)
            && (ETH_HEADER_AND_FCS..=BUF_SIZE).contains(&length)
            && length <= buffer.capacity();
        if !valid {
            if status & (DES0_ES | DES0_FS | DES0_LS) != (DES0_FS | DES0_LS) {
                warn!(
                    "{DEVICE_NAME}: dropping bad RX descriptor at {index}: status={status:#010x} \
                     len={length}"
                );
            }
            return Some(RxCompletion {
                buffer,
                packet_len: 0,
            });
        }
        Some(RxCompletion {
            buffer,
            packet_len: length - FCS_LEN,
        })
    }
}

struct GmacControl {
    inner: Arc<RawSpinLock<GmacState>>,
    mac_address: [u8; 6],
}

impl NetControlEndpoint for GmacControl {
    fn mac_address(&mut self) -> Result<[u8; 6], NetError> {
        Ok(self.mac_address)
    }

    fn set_rx_mode(&mut self, mode: NetRxMode) -> Result<(), NetError> {
        let filter = match mode {
            NetRxMode::Normal => 0,
            NetRxMode::AllUnicast | NetRxMode::Promiscuous => 1 << 0,
        };
        self.inner
            .lock_irqsave()
            .regs
            .write(GMAC_FRAME_FILTER, filter);
        Ok(())
    }
}

impl NetDevice for GmacNet {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let Self {
            inner,
            irq_state,
            mac_address,
        } = *self;
        let handler = GmacIrqHandler {
            inner: Arc::clone(&inner),
            irq_state: Arc::clone(&irq_state),
        };
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new(DEVICE_NAME, mac_address),
            control: Box::new(GmacControl {
                inner: Arc::clone(&inner),
                mac_address,
            }),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: GROUP_ID,
                queues: NetQueuePairParts {
                    tx: Box::new(GmacTxQueue {
                        inner: Arc::clone(&inner),
                    }),
                    rx: Box::new(GmacRxQueue {
                        inner: Arc::clone(&inner),
                    }),
                },
                irq_control: Box::new(GmacIrqControl { inner, irq_state }),
                owner_startup: None,
                irq_endpoints: vec![NetHardIrqEndpoint::new(IRQ_SOURCE, Box::new(handler))],
            }],
        })
    }
}

fn probe_fdt(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let binding = binding_info_from_fdt(probe.info())?;
    if binding.irq().is_none() {
        return Err(OnProbeError::other(format!(
            "[{}] ESP32-S31 DWMAC requires an interrupt binding",
            probe.info().node.name()
        )));
    }
    let node = probe.info().node;
    let reg = node.regs().into_iter().next().ok_or_else(|| {
        OnProbeError::other(format!(
            "[{}] ESP32-S31 DWMAC has no register aperture",
            node.name()
        ))
    })?;
    if reg.address != EMAC_BASE as u64 {
        return Err(OnProbeError::other(format!(
            "[{}] unexpected DWMAC base {:#x}, expected {EMAC_BASE:#x}",
            node.name(),
            reg.address
        )));
    }
    let size = reg.size.unwrap_or(0);
    if size < 0x1100 {
        return Err(OnProbeError::other(format!(
            "[{}] DWMAC aperture too small: {size:#x}",
            node.name()
        )));
    }

    let regs = Regs::map().map_err(OnProbeError::other)?;
    init_dma_pool().map_err(OnProbeError::other)?;

    let mac_address = mac_from_fdt(node)
        .or_else(|| regs.read_mac_from_efuse())
        .unwrap_or(DEFAULT_MAC_ADDRESS);
    if !valid_mac(mac_address) {
        return Err(OnProbeError::other(format!(
            "invalid ESP32-S31 MAC address {mac_address:02x?}"
        )));
    }

    // The GMAC samples the interface mode at reset, so select RGMII before
    // clock_init pulses the reset.
    regs.rgmii_init();
    regs.clock_init();
    regs.set_ref_clock(125_000_000);
    regs.mdio_init();
    regs.phy_reset();
    let phy_addr = regs
        .find_phy()
        .ok_or_else(|| OnProbeError::other("ESP32-S31 DWMAC: YT8531 PHY not found on MDIO bus"))?;
    regs.mdio_write(phy_addr, 0, 0x8000)
        .map_err(|()| OnProbeError::other("ESP32-S31 DWMAC: PHY soft reset failed"))?;
    axklib::time::busy_wait(Duration::from_millis(100));
    regs.yt8531_start(phy_addr).map_err(|()| {
        OnProbeError::other("ESP32-S31 DWMAC: YT8531 RGMII delay configuration failed")
    })?;
    info!(
        "{DEVICE_NAME}: MAC {mac_address:02x?}, phy {phy_addr}, MPLL={} MHz",
        regs.mpll_hz() / 1_000_000
    );

    regs.update(DMA_INTR_ENA, |_| 0);
    regs.update(DMA_CONTROL, |v| v & !(DMA_OP_SR | DMA_OP_ST));
    let dma = DeviceDma::new(
        DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::Coherent,
            DmaConstraints::new(u32::MAX as u64),
        ),
        &ESP32S31_DMA,
    );

    let tx_ring = dma
        .coherent_array_zero_with_align::<u32>(TX_DESCS * DESC_WORDS, RING_ALIGN)
        .map_err(|err| {
            OnProbeError::other(format!("TX descriptor ring allocation failed: {err}"))
        })?;
    let rx_ring = dma
        .coherent_array_zero_with_align::<u32>(RX_DESCS * DESC_WORDS, RING_ALIGN)
        .map_err(|err| {
            OnProbeError::other(format!("RX descriptor ring allocation failed: {err}"))
        })?;
    if tx_ring.dma_addr().as_u64() > u32::MAX as u64
        || rx_ring.dma_addr().as_u64() > u32::MAX as u64
    {
        return Err(OnProbeError::other(
            "ESP32-S31 DWMAC descriptor rings are above the 32-bit DMA window",
        ));
    }
    init_tx_descriptor_chain(tx_ring.as_ptr().cast(), tx_ring.dma_addr().as_u64() as u32);
    init_rx_descriptor_chain(rx_ring.as_ptr().cast(), rx_ring.dma_addr().as_u64() as u32);

    let state = GmacState {
        regs,
        phy_addr,
        tx_ring,
        rx_ring,
        tx_buffers: core::array::from_fn(|_| None),
        rx_buffers: core::array::from_fn(|_| None),
        tx_next: 0,
        tx_busy: 0,
        rx_fill: 0,
        rx_busy: 0,
        started: false,
        link_up: false,
        speed_mbps: 100,
        full_duplex: true,
        next_link_poll_ns: 0,
    };
    state.reset_dma().map_err(|err| {
        OnProbeError::other(format!("ESP32-S31 DWMAC: DMA soft reset failed: {err:?}"))
    })?;
    state.mac_init(mac_address);
    state
        .dma_init()
        .map_err(|err| OnProbeError::other(format!("ESP32-S31 DWMAC DMA init failed: {err:?}")))?;

    let net = GmacNet {
        inner: Arc::new(RawSpinLock::new(state)),
        irq_state: Arc::new(GmacIrqState::new()),
        mac_address,
    };
    probe
        .into_platform_device()
        .register_net_with_info(DEVICE_NAME, net, dma, binding)?;
    Ok(())
}
