//! One fixed-owner poll group. Only the RX interrupt mask and cause register
//! are shared with the hard action. All DMA and crypto run in task context.
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec};
use core::{
    pin::Pin,
    task::{Context, Poll, Waker},
};

use ax_sync::RawSpinLock;
use intel_ax210::gen3::{
    BootError, Credentials, Prepared, ScanInterrupt, ScanMode, ScanRequest, ScanWait, Station,
    StationEvent,
};
use rd_net::{
    DmaBuffer, IRxQueue, ITxQueue, NetControlEndpoint, NetDevice, NetDeviceInfo, NetDeviceParts,
    NetError, NetHardIrqEndpoint, NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot,
    NetIrqSourceId, NetPollGroupId, NetPollGroupParts, NetPollIrqControl, NetQueueId,
    NetQueuePairParts, NetRearmResult, QueueConfig, RxCompletion, SubmitError, TxNotify,
    TxSubmitOptions, WifiControl, WifiControlProgress, WifiOperation, WifiTransaction,
};

use super::super::ax210_tx::{TxTokens, Wake};

pub(super) struct Firmware {
    pub policy: super::StationPolicy,
    pub bar: Arc<intel_ax210::Mmio>,
    pub ucode: Box<[u8]>,
    pub pnvm: Box<[u8]>,
    pub dma: dma_api::DeviceDma,
    pub revision: u16,
}

impl Firmware {
    async fn connect(
        &self,
        line: &Arc<ScanInterrupt>,
        ssid: &[u8],
        key: &rd_net::Wpa2Pmk,
        nonce: &[u8; 32],
    ) -> Result<Station, NetError> {
        let image = intel_ax210::firmware::runtime(&self.ucode).map_err(|_| NetError::LinkDown)?;
        // All attempts share the queue owner's original deadline. Only a
        // failure before authentication leaves the supplied nonce unused.
        let mut restarts = 0;
        loop {
            let mut prepared = Prepared::for_scan(&self.dma, self.revision, &image)
                .map_err(|_| NetError::LinkDown)?;
            self.policy.apply(&mut prepared);
            let request = ScanRequest {
                ssid,
                mode: ScanMode::Station,
                credentials: Some(Credentials::new(*key.bytes(), *nonce)),
                irq: line.clone(),
                waiter: Box::new(QueueWait),
            };
            // SAFETY: The sole queue owner retains PCI decoding and the DMA
            // domain. Each failed station is dropped before the next attempt,
            // and an unconfirmed stop immediately terminates the transaction.
            let result = unsafe {
                prepared
                    .connect_async(
                        self.bar.clone(),
                        axklib::time::busy_wait,
                        &self.pnvm,
                        request,
                    )
                    .await
            };
            match result {
                Ok((report, station)) => {
                    if let Some(scan) = report.scan
                        && let Some(channel) = scan.channel
                    {
                        log::info!(
                            "AX210 station associated channel={channel} ap_ht20_rx_mcs={:?} \
                             ap_wmm={} ht20_common_mcs={:?} scan_signal_dbm={:?}",
                            scan.ht20_rx_mcs,
                            scan.wmm_parameters,
                            scan.ht20_common_mcs,
                            scan.target_signal_dbm
                        );
                    }
                    if let Some(stats) = station.stats() {
                        log::info!("AX210 station dtim_power_save={}", stats.dtim_power_save);
                    }
                    return Ok(station);
                }
                Err(_) if line.failed() => return Err(NetError::DmaShutdownUnconfirmed),
                Err(error) => {
                    let stage = match &error {
                        BootError::NoCandidate { .. } if restarts < 2 => "scan",
                        _ if restarts < 2 && error.is_phy_setup_fault() => "PHY",
                        _ => {
                            log::warn!("AX210 reconnect: {error}");
                            return Err(NetError::LinkDown);
                        }
                    };
                    restarts += 1;
                    line.take_notice();
                    log::warn!("AX210 {stage} restart {restarts}: {error}");
                }
            }
        }
    }
}

type Connection = Pin<Box<dyn Future<Output = Result<Station, NetError>> + Send>>;

pub(super) struct Device {
    pub station: Option<Station>,
    pub profile: Option<WifiTransaction>,
    pub mac: [u8; 6],
    pub firmware: Arc<Firmware>,
    pub line: Arc<ScanInterrupt>,
    pub pending: Option<Connection>,
    pub endpoint: pcie::Endpoint,
    pub original: Option<pcie::CommandRegister>,
    pub transitioning: bool,
}
impl Drop for Device {
    fn drop(&mut self) {
        if let Ok(resources) = self.begin_stop() {
            drop(resources);
            let _ = self.finish_stop();
        }
    }
}
impl Device {
    fn enable(&mut self) -> Result<(), NetError> {
        use pcie::CommandRegister as Command;
        let original = self.original.ok_or(NetError::Stopped)?;
        let mut active = original
            | Command::MEMORY_ENABLE
            | Command::INTERRUPT_DISABLE
            | Command::BUS_MASTER_ENABLE;
        self.endpoint.write(4, u32::from(active.bits()));
        if !self.endpoint.command().contains(active) {
            return Err(NetError::LinkDown);
        }
        self.line.disarm();
        active.remove(Command::INTERRUPT_DISABLE);
        self.endpoint.write(4, u32::from(active.bits()));
        let command = self.endpoint.command();
        if !command.contains(active) || command.contains(Command::INTERRUPT_DISABLE) {
            return Err(NetError::LinkDown);
        }
        Ok(())
    }

    // Called only after the previous station or cancelled future has stopped.
    fn idle(&mut self) {
        if let Some(original) = self.original {
            self.endpoint.write(4, u32::from(original.bits()));
        }
        self.transitioning = false;
        self.profile = None;
    }

    fn begin_stop(&mut self) -> Result<(Option<Connection>, Option<Station>), NetError> {
        // Only the owner may stop PCI decoding. A detached control future
        // can still hold active DMA even when both fields are empty.
        if self.transitioning && self.pending.is_none() {
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        // Keep PCI decoding active and reject a new connection while the
        // exclusive queue owner runs both destructors outside the lock.
        self.transitioning = true;
        Ok((self.pending.take(), self.station.take()))
    }

    fn finish_stop(&mut self) -> Result<(), NetError> {
        if let Some(original) = self.original.take() {
            self.endpoint.write(4, u32::from(original.bits()));
        }
        self.transitioning = false;
        if self.line.failed() {
            Err(NetError::DmaShutdownUnconfirmed)
        } else {
            Ok(())
        }
    }
}
impl rdrive::DriverGeneric for Device {
    fn name(&self) -> &str {
        "wlan0"
    }
}

struct Irq(Arc<ScanInterrupt>);
impl NetHardIrqHandler for Irq {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        if self.0.handle() {
            NetHardIrqResult::Schedule(NetIrqSnapshot::all_queue_work())
        } else {
            NetHardIrqResult::Spurious
        }
    }
}

const CAPACITY: usize = 32;
fn config() -> QueueConfig {
    QueueConfig {
        dma_mask: u64::MAX,
        align: 64,
        buf_size: 2048,
        ring_size: CAPACITY + 1,
    }
}

struct Queues {
    device: Device,
    tx: TxTokens<DmaBuffer>,
    free: VecDeque<DmaBuffer>,
    ready: VecDeque<RxCompletion>,
    ethernet: vec::Vec<u8>,
    failed: bool,
    lost: bool,
}
impl Queues {
    fn flush_tx(&mut self) {
        let Some(first) = self.tx.deferred.take() else {
            return;
        };
        if !self.failed
            && !self.lost
            && let Some(station) = self.device.station.as_mut()
            && let Ok(index) = first.read_with_cpu(first.len(), |frame| station.transmit(frame))
        {
            self.tx
                .submitted(index, first, None, axklib::time::monotonic_nanos());
        } else {
            // The runtime already transferred ownership and flush cannot return an error.
            self.tx.done.push_back(first);
            self.lost = true;
        }
    }

    fn submit_tx(&mut self, buffer: DmaBuffer, notify: TxNotify) -> Result<(), SubmitError> {
        if self.failed {
            return Err(SubmitError::new(buffer, NetError::Stopped));
        }
        let used = self.tx.used();
        // Reserve room for both tokens before accepting the first. Recheck
        // eligibility because completions can change the selected rate.
        if !self.lost
            && notify == TxNotify::Deferred
            && used < CAPACITY
            && let Some(station) = self.device.station.as_mut()
            && buffer.read_with_cpu(buffer.len(), |frame| station.can_aggregate(frame))
        {
            if let Some(first) = self.tx.deferred.take() {
                let result = first.read_with_cpu(first.len(), |a| {
                    buffer.read_with_cpu(buffer.len(), |b| station.transmit_batch(a, Some(b)))
                });
                match result {
                    Ok(index) => {
                        self.tx.submitted(
                            index,
                            first,
                            Some(buffer),
                            axklib::time::monotonic_nanos(),
                        );
                        return Ok(());
                    }
                    // No descriptor was submitted. Flush the first frame
                    // below before trying the second as an ordinary packet.
                    Err(BootError::AggregationExpired) => self.tx.deferred = Some(first),
                    Err(_) => {
                        self.tx.done.push_back(first);
                        self.lost = true;
                        return Err(SubmitError::new(buffer, NetError::LinkDown));
                    }
                }
            } else if used + 2 <= CAPACITY {
                self.tx.deferred = Some(buffer);
                return Ok(());
            }
        }
        self.flush_tx();
        let Some(station) = self.device.station.as_mut().filter(|_| !self.lost) else {
            return Err(SubmitError::new(buffer, NetError::LinkDown));
        };
        if used >= CAPACITY || !station.can_send() {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        match buffer.read_with_cpu(buffer.len(), |frame| station.transmit(frame)) {
            Ok(index) => {
                self.tx
                    .submitted(index, buffer, None, axklib::time::monotonic_nanos());
                Ok(())
            }
            Err(_) => Err(SubmitError::new(buffer, NetError::LinkDown)),
        }
    }

    fn drain(&mut self) {
        for _ in 0..CAPACITY {
            if self.failed || !self.ready.is_empty() || !self.tx.done.is_empty() {
                break;
            }
            let Some(station) = self.device.station.as_mut() else {
                break;
            };
            match station.next_event_reusing(&mut self.ethernet) {
                Ok(None) => break,
                Ok(Some(StationEvent::Notification)) => {}
                Ok(Some(StationEvent::LinkLost)) => self.lost = true,
                Ok(Some(StationEvent::Complete {
                    index,
                    new_rate_500kbps,
                })) => {
                    if let Some(rate) = new_rate_500kbps {
                        log::info!("AX210 data TX rate {} kbit/s", u32::from(rate) * 500);
                    }
                    self.tx.complete(index);
                }
                Ok(Some(StationEvent::Receive(mut frame))) => {
                    // Recover the allocation even when the link is gone or
                    // the network stack has no suitable receive buffer.
                    if !self.lost
                        && let Some(mut buffer) = self.free.pop_front()
                    {
                        if frame.len() <= buffer.len() {
                            buffer.write_with_cpu(|bytes| {
                                bytes[..frame.len()].copy_from_slice(&frame)
                            });
                            self.ready
                                .push_back(RxCompletion::from_cpu(buffer, frame.len()));
                        } else {
                            self.free.push_front(buffer);
                        }
                    }
                    frame.clear();
                    self.ethernet = frame;
                }
                Err(error) => {
                    log::error!("AX210 completion: {error}");
                    self.failed = true;
                }
            }
        }
    }
}
#[derive(Clone)]
struct Owner(Arc<RawSpinLock<Queues>>);

impl NetControlEndpoint for Owner {
    fn mac_address(&mut self) -> Result<[u8; 6], NetError> {
        Ok(self.0.lock().device.mac)
    }

    fn wifi_power_save(&self) -> Result<bool, NetError> {
        let q = self.0.lock();
        if q.failed || q.device.line.failed() {
            return Err(NetError::Stopped);
        }
        Ok(q.device.firmware.policy.power == intel_ax210::gen3::StationPower::Dtim)
    }

    fn wifi_station(&self) -> Result<Option<rd_net::WifiStationInfo>, NetError> {
        let q = self.0.lock();
        if q.failed || q.device.line.failed() {
            return Err(NetError::Stopped);
        }
        if q.lost || q.device.transitioning {
            return Ok(None);
        }
        Ok(q.device
            .station
            .as_ref()
            .and_then(Station::status)
            .map(|link| rd_net::WifiStationInfo {
                bssid: link.bssid,
                frequency_mhz: super::super::ax210_frequency_mhz(link.channel),
                tx_bps: link.tx_bps,
                signal_dbm: link.signal_dbm,
            }))
    }
}

impl NetPollIrqControl for Owner {
    fn quiesce(&mut self) -> Result<(), NetError> {
        let q = self.0.lock();
        if q.device.station.is_some() || q.device.pending.is_some() {
            q.device.line.disarm();
        }
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), NetError> {
        let resources = self.0.lock().device.begin_stop()?;
        // Station reset alone includes a 5 ms busy wait. Never keep the
        // queue spin lock across reset or DMA allocation teardown.
        drop(resources);
        self.0.lock().device.finish_stop()
    }
    fn rearm_and_check(&mut self, now: u64) -> Result<NetRearmResult, NetError> {
        let mut q = self.0.lock();
        if q.device.line.failed() {
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        if q.failed {
            return Err(NetError::Stopped);
        }
        if !q.ready.is_empty()
            || !q.tx.done.is_empty()
            || match &q.device.station {
                Some(station) => station.rearm().map_err(|_| NetError::Stopped)?,
                None => q.device.pending.is_some() && q.device.line.rearm_control(),
            }
        {
            return Ok(NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work()));
        }
        let Some(station) = q.device.station.as_ref().filter(|_| !q.lost) else {
            return Ok(NetRearmResult::Idle);
        };
        let management = station
            .management_deadline()
            .map(|deadline| deadline.as_nanos().min(u64::MAX as u128) as u64);
        match q.tx.wake(now, management) {
            Wake::Idle => Ok(NetRearmResult::Idle),
            Wake::At(deadline_nanos) => Ok(NetRearmResult::RetryAt { deadline_nanos }),
            Wake::Stalled(slot) => {
                // Link retirement owns DMA shutdown and token return.
                q.lost = true;
                drop(q);
                log::warn!("AX210 TX completion timeout on slot {slot}");
                Ok(NetRearmResult::Idle)
            }
        }
    }
}
impl ITxQueue for Owner {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }
    fn config(&self) -> QueueConfig {
        config()
    }
    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        self.submit_with_options(buffer, TxSubmitOptions::default())
    }
    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        if options.checksum.is_some() {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        self.0.lock().submit_tx(buffer, options.notify)
    }
    fn flush(&mut self) {
        self.0.lock().flush_tx();
    }
    fn reclaim(&mut self) -> Option<DmaBuffer> {
        let mut q = self.0.lock();
        q.drain();
        q.tx.done.pop_front()
    }
}
impl IRxQueue for Owner {
    fn id(&self) -> NetQueueId {
        NetQueueId::new(0)
    }
    fn config(&self) -> QueueConfig {
        config()
    }
    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError> {
        let mut q = self.0.lock();
        if q.free.len() + q.ready.len() >= CAPACITY {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }
        q.free.push_back(buffer);
        Ok(())
    }
    fn reclaim(&mut self) -> Option<RxCompletion> {
        let mut q = self.0.lock();
        q.drain();
        q.ready.pop_front()
    }
}
// Only the queue owner polls this future. The IRQ endpoint schedules that
// owner directly, so a spurious owner poll must not consume a scan step.
struct QueueWait;
impl ScanWait for QueueWait {
    fn station_clock(&self) -> Option<fn() -> core::time::Duration> {
        Some(|| core::time::Duration::from_nanos(axklib::time::monotonic_nanos()))
    }

    fn frame_observer(&self) -> Option<intel_ax210::gen3::FrameObserver> {
        crate::net::ax210_pcap::observer()
    }

    fn poll_wait(&mut self, line: &ScanInterrupt) -> Poll<bool> {
        if line.take_notice() {
            Poll::Ready(true)
        } else {
            Poll::Pending
        }
    }
}

struct Control {
    owner: Owner,
    deadline: u64,
}

impl WifiControl for Control {
    fn start(
        &mut self,
        operation: &WifiOperation,
        now: u64,
    ) -> Result<WifiControlProgress, NetError> {
        let next = match operation {
            WifiOperation::Disconnect => None,
            WifiOperation::Connect {
                ssid,
                pmk: Some(key),
                entropy: Some(nonce),
            } if (1..=32).contains(&ssid.len()) => {
                Some((ssid.clone(), key.clone(), zeroize::Zeroizing::new(*nonce)))
            }
            _ => return Err(NetError::NotSupported),
        };
        let action = if next.is_some() {
            "connect"
        } else {
            "disconnect"
        };
        log::info!("AX210 owner starting {action}");
        let (old, fw, line, mac) = {
            let mut q = self.owner.0.lock();
            let device = &mut q.device;
            if device.transitioning || device.original.is_none() || device.line.failed() {
                return Err(NetError::Stopped);
            }
            device.transitioning = true;
            device.profile = None;
            (
                device.station.take(),
                device.firmware.clone(),
                device.line.clone(),
                device.mac,
            )
        };
        // The executor quiesced INTx. Free firmware mappings outside the
        // spinlock, before returning the corresponding software tokens.
        // A beacon gap can leave the old association alive at the AP.
        if let Some(station) = old {
            if let Some(reason) = station.link_loss() {
                log::warn!("AX210 station link loss: {reason:?}");
            }
            if let Some(stats) = station.stats() {
                log::info!("AX210 station counters: {stats:?}");
            }
            if let Err(error) = station.leave() {
                log::warn!("AX210 leave unconfirmed: {error}");
            }
        }
        if line.failed() {
            self.owner.0.lock().device.idle();
            return Err(NetError::DmaShutdownUnconfirmed);
        }
        line.take_notice();
        {
            let mut q = self.owner.0.lock();
            q.lost = false;
            q.tx.disconnect();
            while let Some(frame) = q.ready.pop_front() {
                q.free.push_back(frame.buffer);
            }
        }
        let Some((ssid, key, nonce)) = next else {
            self.owner.0.lock().device.idle();
            return Ok(WifiControlProgress::Complete);
        };
        {
            let mut q = self.owner.0.lock();
            if let Err(error) = q.device.enable() {
                q.device.idle();
                return Err(error);
            }
        }
        self.owner.0.lock().device.profile =
            Some(WifiTransaction::connect_wpa2_pmk(ssid.clone(), key.clone()));
        let connection: Connection = Box::pin(async move {
            let station = fw.connect(&line, ssid.as_bytes(), &key, &nonce).await?;
            if station.address() != mac {
                return Err(NetError::LinkDown);
            }
            Ok(station)
        });
        self.deadline = now.saturating_add(10_000_000_000);
        self.owner.0.lock().device.pending = Some(connection);
        log::info!("AX210 connection pending, deadline_ns={}", self.deadline);
        self.advance(now)
    }

    fn advance(&mut self, now: u64) -> Result<WifiControlProgress, NetError> {
        let mut connection = self
            .owner
            .0
            .lock()
            .device
            .pending
            .take()
            .ok_or(NetError::Stopped)?;
        if now >= self.deadline {
            // Report before dropping the future: device shutdown can itself
            // stall, and the caller must still wait for DMA ownership to end.
            log::warn!(
                "AX210 connection deadline reached, deadline_ns={} late_ns={}",
                self.deadline,
                now - self.deadline
            );
            drop(connection);
            self.owner.0.lock().device.idle();
            return Err(NetError::LinkDown);
        }
        match connection
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Pending => {
                self.owner.0.lock().device.pending = Some(connection);
                Ok(WifiControlProgress::WaitForInterruptUntil {
                    deadline_nanos: self.deadline,
                })
            }
            Poll::Ready(result) => {
                drop(connection);
                let mut q = self.owner.0.lock();
                let station = result.inspect_err(|_| q.device.idle())?;
                q.device.transitioning = false;
                q.device.station = Some(station);
                Ok(WifiControlProgress::Complete)
            }
        }
    }

    fn cancel(&mut self) -> Result<(), NetError> {
        let pending = self.owner.0.lock().device.pending.take();
        drop(pending);
        let mut q = self.owner.0.lock();
        if q.device.transitioning {
            q.device.idle();
        }
        if q.device.line.failed() {
            Err(NetError::DmaShutdownUnconfirmed)
        } else {
            Ok(())
        }
    }
    fn take_reconnect_request(&mut self) -> Option<WifiTransaction> {
        let mut q = self.owner.0.lock();
        if q.failed || q.device.station.is_none() {
            return None;
        }
        if q.lost {
            return q.device.profile.take();
        }
        // A saturated poll group can exhaust every budget before IRQ rearm.
        let Wake::Stalled(slot) = q.tx.wake(axklib::time::monotonic_nanos(), None) else {
            return None;
        };
        if !q.device.station.as_mut()?.tx_timeout_confirmed(slot) {
            return None;
        }
        q.lost = true;
        let profile = q.device.profile.take();
        drop(q);
        log::warn!("AX210 TX completion timeout on slot {slot}");
        profile
    }
    fn startup_transaction(&self) -> Option<WifiTransaction> {
        self.owner
            .0
            .lock()
            .device
            .station
            .is_none()
            .then(WifiTransaction::disconnect)
    }
}
impl NetDevice for Device {
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError> {
        let mac = self.mac;
        let mut ethernet = vec::Vec::new();
        ethernet
            .try_reserve_exact(config().buf_size)
            .map_err(|_| NetError::NoMemory)?;
        let irq = Irq(self.line.clone());
        let owner = Owner(Arc::new(RawSpinLock::new_initialized(Queues {
            device: *self,
            tx: TxTokens::new(CAPACITY),
            free: VecDeque::with_capacity(CAPACITY),
            ready: VecDeque::with_capacity(CAPACITY),
            ethernet,
            failed: false,
            lost: false,
        })));
        Ok(NetDeviceParts {
            info: NetDeviceInfo::new("wlan0", mac),
            control: Box::new(owner.clone()),
            wifi_control: Some(Box::new(Control {
                owner: owner.clone(),
                deadline: 0,
            })),
            poll_groups: vec![NetPollGroupParts {
                id: NetPollGroupId::new(0),
                queues: NetQueuePairParts {
                    rx: Box::new(owner.clone()),
                    tx: Box::new(owner.clone()),
                },
                irq_control: Box::new(owner),
                owner_startup: None,
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    NetIrqSourceId::new(0),
                    Box::new(irq),
                )],
            }],
        })
    }
}
