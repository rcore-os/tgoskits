//! Handoff from the bootstrap interrupt action to the network poll group.
use core::time::Duration;

use super::{
    BootError, InitReport, ManuallyDrop, Nic, Ordering, Prepared, ScanInterrupt, ScanMode,
    ScanRequest, fence,
};
use crate::{
    Mmio,
    gen3::{
        RX_COUNT,
        alloc::{sync::Arc, vec::Vec},
    },
};

/// First observed trigger for a station link-loss event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum StationLoss {
    /// Matching deauthentication frame and its advertised reason code.
    Deauthenticated(u16),
    /// Matching disassociation frame and its advertised reason code.
    Disassociated(u16),
    /// Consecutive misses reported by the firmware above the long threshold.
    MissedBeacons(u32),
    /// A standalone firmware software error requested station recovery.
    FirmwareFault,
    /// Protected station management processing failed.
    ManagementFailure,
    /// Firmware rejected a protected management transmission.
    ManagementTx(u8),
}

/// One completion observed by the exclusive queue worker.
pub enum StationEvent {
    /// An authenticated Ethernet frame for this interface.
    Receive(Vec<u8>),
    /// Index of the transmit descriptor returned by firmware.
    Complete {
        /// Reclaimed queue slot.
        index: u8,
        /// New confirmed data rate in 500 kbit/s units, only on a change.
        new_rate_500kbps: Option<u8>,
    },
    /// The association was lost. See [`Station::link_loss`] for the trigger.
    LinkLost,
    /// Another firmware notification was consumed.
    Notification,
}

/// Non-secret station measurements copied without accessing the NIC.
#[derive(Clone, Copy)]
pub struct StationInfo {
    /// Associated access point.
    pub bssid: [u8; 6],
    /// Primary channel of this association in the 2.4 or 5 GHz band.
    pub channel: u8,
    /// Selected data rate, excluding unconfirmed probes.
    pub tx_bps: u32,
    /// Strongest valid RX chain on the last sampled data frame.
    pub signal_dbm: Option<i8>,
}

pub(super) const TX_COUNT: usize = 128;

pub(super) struct TxResponse {
    pub(super) index: u8,
    pub(super) status: u8,
    bt_kills: u8,
    rts_failures: u8,
    pub(super) failures: u8,
    retry_bit: bool,
    pub(super) rate_flags: u32,
}

impl TxResponse {
    // The final MPDU can have Retry set with failure_frame still zero.
    // It gives a lower bound, not an exact retry count for rate selection.
    fn unacked_attempts(&self) -> u8 {
        self.failures
            .max(u8::from(self.status == 1 && self.retry_bit))
    }

    pub(super) fn single(queue: u16, seq: u16, data: &[u8]) -> Option<Self> {
        let index = seq as u8;
        // TX_RSP v6/v7: 40-byte header, one status and the trailing SCD SSN.
        let data = data.first_chunk::<48>()?;
        if data[0] != 1 || data[36..38] != queue.to_le_bytes() || usize::from(index) >= TX_COUNT {
            return None;
        }
        Some(Self {
            index,
            status: data[40],
            bt_kills: data[1],
            rts_failures: data[2],
            failures: data[3],
            retry_bit: data[35] & 0x08 != 0,
            rate_flags: u32::from_le_bytes(data[4..8].try_into().ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TxRate {
    pub(super) bps: u32,
    pub(super) ht20_mcs: Option<u8>,
}

pub(super) enum TxKind {
    Single,
    Aggregate,
    RateProbe,
}

// Aggregate and probe masks are disjoint. Priority is independent. Completion order
// need not match submission order, so classify by slot, not by FIFO position.
#[derive(Default)]
pub(super) struct PendingTx {
    slots: u128,
    aggregates: u128,
    probes: u128,
    high_pri: u128,
    // A recovery frame may report a retry limit after the fourth clean ACK.
    // Track membership at submission, independently of the remaining count.
    recovery_slots: u128,
    recovery_acks_left: u8,
}

impl PendingTx {
    pub(super) fn aggregation_ready(&self) -> bool {
        self.recovery_acks_left == 0
    }

    fn start_recovery(&mut self) {
        self.recovery_slots = 0;
        self.recovery_acks_left = 4;
    }

    pub(super) fn rate_changed(&mut self) {
        if self.aggregation_ready() {
            self.recovery_slots = 0;
        } else {
            self.start_recovery();
        }
    }

    pub(super) fn slots(&self) -> u128 {
        self.slots
    }

    pub(super) fn submit(
        &mut self,
        index: u8,
        kind: TxKind,
        high_pri: bool,
        stats: &mut StationStats,
    ) {
        let bit = 1u128 << index;
        self.slots |= bit;
        if !self.aggregation_ready() && !matches!(kind, TxKind::Aggregate) {
            self.recovery_slots |= bit;
        }
        if high_pri {
            self.high_pri |= bit;
            stats.tx_high_pri = stats.tx_high_pri.saturating_add(1);
            if matches!(kind, TxKind::Aggregate) {
                stats.tx_amsdu_high_pri = stats.tx_amsdu_high_pri.saturating_add(1);
            }
        }
        match kind {
            TxKind::Single => {}
            TxKind::Aggregate => {
                self.aggregates |= bit;
                stats.tx_amsdu = stats.tx_amsdu.saturating_add(1);
            }
            TxKind::RateProbe => {
                self.probes |= bit;
                stats.tx_rate_probes = stats.tx_rate_probes.saturating_add(1);
            }
        }
    }

    pub(super) fn reclaim(
        &mut self,
        response: TxResponse,
        stats: &mut StationStats,
        rate: Option<TxRate>,
        current_ht_bps: Option<u32>,
    ) -> Option<TxResponse> {
        let bit = 1u128 << response.index;
        if self.slots & bit == 0 {
            return None;
        }
        self.slots &= !bit;
        let high_pri = self.high_pri & bit != 0;
        self.high_pri &= !bit;
        let kind = if self.aggregates & bit != 0 {
            self.aggregates &= !bit;
            TxKind::Aggregate
        } else if self.probes & bit != 0 {
            self.probes &= !bit;
            TxKind::RateProbe
        } else {
            TxKind::Single
        };
        let recovery_frame = self.recovery_slots & bit != 0;
        self.recovery_slots &= !bit;
        if (matches!(kind, TxKind::Aggregate) || recovery_frame)
            && matches!(response.status, 0x82 | 0x83)
        {
            // Do not let late completions from the same burst prove recovery.
            self.start_recovery();
        } else if recovery_frame
            && !self.aggregation_ready()
            && matches!(kind, TxKind::Single)
            && rate.is_some_and(|r| Some(r.bps) == current_ht_bps)
            && response.status == 1
            && response.unacked_attempts() == 0
        {
            self.recovery_acks_left -= 1;
        }
        stats.record_tx(&response, rate, kind, high_pri);
        Some(response)
    }

    pub(super) fn snapshot(&self, stats: StationStats) -> StationStats {
        StationStats {
            tx_pending: self.slots.count_ones(),
            tx_amsdu_pending: self.aggregates.count_ones(),
            ..stats
        }
    }
}

/// Data traffic since this association, sampled before teardown.
#[derive(Clone, Copy, Debug, Default)]
pub struct StationStats {
    /// Both power table commands completed. This does not measure sleep residency.
    pub dtim_power_save: bool,
    /// The AP accepted WMM and the station applied its EDCA parameters.
    pub wmm: bool,
    /// Firmware queue assigned to TID 0, absent for non-QoS data TX.
    pub qos_queue: Option<u16>,
    /// Last accepted TID 0 Block Ack window, cleared on peer teardown.
    pub tx_ba_window: Option<u8>,
    /// Negotiated MCS bitmap enabled for probes on the confirmed data queue.
    pub ht20_mcs: Option<u8>,
    /// Two-frame A-MSDUs submitted since association, including failed attempts.
    pub tx_amsdu: u64,
    /// Subset of successful data descriptors carrying two Ethernet frames.
    pub tx_amsdu_success: u64,
    /// Subset of retry-limit responses for two-frame aggregates.
    pub tx_amsdu_retry_limit: u64,
    /// Outstanding two-frame aggregates, included in `tx_pending`.
    pub tx_amsdu_pending: u32,
    /// Data descriptors with a successful firmware response.
    pub tx_success: u64,
    /// Non-probe successes by HT20 MCS (0..=7) without a reported retry.
    /// An aggregate counts once. Firmware only identifies the initial rate.
    pub tx_ht20_clean: [u64; 8],
    /// Non-probe successes by initial HT20 MCS, including retried successes.
    pub tx_ht20_success: [u64; 8],
    /// Non-probe short and long retry limits by initial HT20 MCS.
    pub tx_ht20_retry_limit: [u64; 8],
    /// Raw firmware rate flags of the last acknowledged data frame.
    pub tx_last_success_rate_flags: Option<u32>,
    /// PHY rate of that frame when its notification encoding is supported.
    pub tx_last_success_bps: Option<u32>,
    /// Single frames sent to test a higher negotiated rate.
    pub tx_rate_probes: u64,
    /// Rate probes included in the retry-limit count, even after fallback.
    pub tx_probe_retry_limit: u64,
    /// Firmware initial rate of the last retry-limit response, if decodable.
    pub tx_last_limit_bps: Option<u32>,
    /// Submitted data descriptors carrying the firmware HIGH_PRI hint.
    pub tx_high_pri: u64,
    /// Hinted data descriptors that hit either retry limit.
    pub tx_high_pri_retry_limit: u64,
    /// Two-frame aggregates included in `tx_high_pri`.
    pub tx_amsdu_high_pri: u64,
    /// Two-frame aggregates included in `tx_high_pri_retry_limit`.
    pub tx_amsdu_high_pri_retry_limit: u64,
    /// Data descriptors that hit a retry limit.
    pub tx_retry_limit: u64,
    /// Short retry limits (0x82) included in tx_retry_limit. The rest are long limits (0x83).
    pub tx_short_retry_limit: u64,
    /// Failed request-to-send attempts reported by firmware.
    pub tx_rts_failures: u64,
    /// Attempts blocked by Bluetooth coexistence, including eventual successes.
    pub tx_bt_kills: u64,
    /// Other responses, including local cancellation and direct completion.
    pub tx_other: u64,
    /// Lower bound on unacknowledged attempts from failure counts and Retry bits.
    pub tx_unacked_attempts: u64,
    /// Outstanding descriptors without a response at sampling time.
    pub tx_pending: u32,
    /// Authenticated intact A-MSDUs accepted before Ethernet delivery.
    pub rx_amsdu: u64,
    /// Unauthenticated split RX descriptors discarded for this station.
    /// Counts matching descriptors, not distinct aggregates or deliveries.
    pub rx_amsdu_split_drops: u64,
    /// Ethernet frames emitted by the station, including individual subframes.
    pub rx_frames: u64,
}

impl StationStats {
    fn record_tx(
        &mut self,
        response: &TxResponse,
        rate: Option<TxRate>,
        kind: TxKind,
        high_pri: bool,
    ) {
        let bps = rate.map(|r| r.bps);
        // Use the same population for both sides of the retry-limit ratio.
        let mcs = match kind {
            TxKind::RateProbe => None,
            TxKind::Single | TxKind::Aggregate => rate.and_then(|r| r.ht20_mcs).map(usize::from),
        };
        let counter = match response.status {
            1 => {
                if matches!(kind, TxKind::Aggregate) {
                    self.tx_amsdu_success = self.tx_amsdu_success.saturating_add(1);
                }
                if let Some(i) = mcs {
                    self.tx_ht20_success[i] = self.tx_ht20_success[i].saturating_add(1);
                    if response.unacked_attempts() == 0 {
                        self.tx_ht20_clean[i] = self.tx_ht20_clean[i].saturating_add(1);
                    }
                }
                self.tx_last_success_bps = bps;
                self.tx_last_success_rate_flags = Some(response.rate_flags);
                &mut self.tx_success
            }
            0x82 | 0x83 => {
                if let Some(i) = mcs {
                    self.tx_ht20_retry_limit[i] = self.tx_ht20_retry_limit[i].saturating_add(1);
                }
                if high_pri {
                    self.tx_high_pri_retry_limit = self.tx_high_pri_retry_limit.saturating_add(1);
                    if matches!(kind, TxKind::Aggregate) {
                        self.tx_amsdu_high_pri_retry_limit =
                            self.tx_amsdu_high_pri_retry_limit.saturating_add(1);
                    }
                }
                if response.status == 0x82 {
                    self.tx_short_retry_limit = self.tx_short_retry_limit.saturating_add(1);
                }
                self.tx_last_limit_bps = bps;
                match kind {
                    TxKind::Aggregate => {
                        self.tx_amsdu_retry_limit = self.tx_amsdu_retry_limit.saturating_add(1)
                    }
                    TxKind::RateProbe => {
                        self.tx_probe_retry_limit = self.tx_probe_retry_limit.saturating_add(1)
                    }
                    TxKind::Single => {}
                }
                &mut self.tx_retry_limit
            }
            _ => &mut self.tx_other,
        };
        *counter = counter.saturating_add(1);
        self.tx_bt_kills = self
            .tx_bt_kills
            .saturating_add(u64::from(response.bt_kills));
        self.tx_rts_failures = self
            .tx_rts_failures
            .saturating_add(u64::from(response.rts_failures));
        self.tx_unacked_attempts = self
            .tx_unacked_attempts
            .saturating_add(u64::from(response.unacked_attempts()));
    }
}

#[derive(Default)]
enum TimeoutDrain {
    #[default]
    Idle,
    Waiting {
        slot: u8,
        end: usize,
    },
    Drained(u8),
}

impl TimeoutDrain {
    fn confirmed(&mut self, slot: u8, cursor: usize, head: usize) -> bool {
        // Freeze the first producer position. Later arrivals must not
        // extend the wait on a continuously busy receive ring.
        match *self {
            Self::Waiting { slot: watched, .. } if watched == slot => false,
            Self::Drained(watched) if watched == slot => true,
            _ if cursor == head => true,
            _ => {
                *self = Self::Waiting { slot, end: head };
                false
            }
        }
    }

    fn consumed(&mut self, cursor: usize, event: Option<&StationEvent>) {
        let slot = match *self {
            Self::Idle => return,
            Self::Waiting { slot, .. } | Self::Drained(slot) => slot,
        };
        if matches!(event, Some(StationEvent::Complete { index, .. }) if *index == slot) {
            *self = Self::Idle;
        } else if matches!(*self, Self::Waiting { end, .. } if cursor == end) {
            *self = Self::Drained(slot);
        }
    }
}

/// A running device. Its firmware and DMA memory must outlive every descriptor.
pub struct Station {
    image: Option<ManuallyDrop<Prepared>>,
    stop_failed: bool,
    fault_reported: bool,
    timeout_drain: TimeoutDrain,
    bar: Arc<Mmio>,
    line: Arc<ScanInterrupt>,
    delay: fn(Duration),
    local: [u8; 6],
    cursor: usize,
    write: usize,
}

impl Prepared {
    /// Authenticate and leave the station running with interrupts masked.
    ///
    /// # Safety
    /// The caller must exclusively own the PCI function, BAR and DMA domain,
    /// keep memory decoding and bus mastering enabled until shutdown and use
    /// trusted firmware. The request must use the same BAR and interrupt line.
    pub unsafe fn connect(
        self,
        bar: Arc<Mmio>,
        delay: fn(Duration),
        pnvm: &[u8],
        request: ScanRequest<'_>,
    ) -> Result<(InitReport, Station), BootError> {
        // SAFETY: The caller owns this device throughout synchronous bootstrap.
        super::synchronous(unsafe { self.connect_async(bar, delay, pnvm, request) })
    }

    /// Run the same connection sequence from an interrupt-driven owner.
    ///
    /// # Safety
    /// The ownership requirements of [Self::connect] apply until the future
    /// is dropped or its returned station has been shut down.
    pub async unsafe fn connect_async(
        self,
        bar: Arc<Mmio>,
        delay: fn(Duration),
        pnvm: &[u8],
        request: ScanRequest<'_>,
    ) -> Result<(InitReport, Station), BootError> {
        if request.irq.failed()
            || !request.mode.persistent()
            || (request.mode == ScanMode::Station) != request.credentials.is_some()
            || bar.size() < super::BOOT_BYTES
            || !Arc::ptr_eq(&bar, &request.irq.bar)
            || crate::identify(&bar).is_err()
        {
            return Err(BootError::ScanConfig);
        }
        let nic = Nic { bar: &bar, delay };
        nic.check_radio()?;
        nic.claim()?;
        let mut station = Station {
            write: self.rings.receive.len(),
            cursor: 0,
            local: [0; 6],
            delay,
            line: request.irq.clone(),
            bar: bar.clone(),
            image: Some(ManuallyDrop::new(self)),
            stop_failed: false,
            fault_reported: false,
            timeout_drain: TimeoutDrain::default(),
        };
        let image = station.image.as_mut().ok_or(BootError::Unavailable)?;
        let report = image.initialize(&nic, pnvm, Some(request)).await?;
        let (local, cursor) = image
            .management
            .as_ref()
            .and_then(|m| m.connected())
            .ok_or(BootError::ScanConfig)?;
        station.local = local;
        // Bootstrap consumed a prefix of the completion ring without refilling.
        for _ in 0..cursor {
            station.refill()?;
        }
        Ok((report, station))
    }
}

impl Station {
    /// Returns the current association while the station is running.
    pub fn status(&self) -> Option<StationInfo> {
        if self.line.station_errors() != 0 {
            return None;
        }
        self.image.as_ref()?.management.as_ref()?.status()
    }

    /// First link-loss trigger for this association, if observed by the queue worker.
    /// Peer reason codes are reported as received and may be unauthenticated.
    pub fn link_loss(&self) -> Option<StationLoss> {
        self.image.as_ref()?.management.as_ref()?.loss
    }

    /// Snapshot the owner's counters without reading device registers.
    pub fn stats(&self) -> Option<StationStats> {
        Some(self.image.as_ref()?.management.as_ref()?.stats())
    }

    /// Address used in the authenticated 802.11 exchange.
    pub fn address(&self) -> [u8; 6] {
        self.local
    }
    /// Keep the PCI mapping alive across station replacement.
    pub fn mapping(&self) -> Arc<Mmio> {
        self.bar.clone()
    }
    /// The IRQ action holds no mutable ring or session state.
    pub fn interrupt(&self) -> Arc<ScanInterrupt> {
        self.line.clone()
    }
    /// Mask before detaching the action or moving ownership.
    pub fn mask(&self) {
        // After shutdown the PCI owner may already have disabled BAR decoding.
        if self.image.is_some() {
            self.line.disarm();
        }
    }
    /// Return true if the queue became nonempty across the unmask window.
    pub fn rearm(&self) -> Result<bool, BootError> {
        let image = self.image.as_ref().ok_or(BootError::Unavailable)?;
        if self.fault_reported {
            return Ok(false);
        }
        if image
            .management
            .as_ref()
            .is_some_and(|management| management.has_subframe())
        {
            self.mask();
            return Ok(true);
        }
        self.line.arm();
        if self.line.station_errors() != 0 || image.rings.head() != self.cursor {
            self.mask();
            Ok(true)
        } else {
            Ok(false)
        }
    }
    /// Check the oldest expired data slot after each queue poll. Keep polling
    /// until all completions visible at the first check have been consumed.
    /// The caller must still own the outstanding slot. A true result only
    /// requests link retirement and never transfers descriptor ownership.
    pub fn tx_timeout_confirmed(&mut self, slot: u8) -> bool {
        let Some(image) = self.image.as_ref() else {
            return false;
        };
        self.timeout_drain
            .confirmed(slot, self.cursor, image.rings.head())
    }

    /// The next DMA slot is no longer owned by firmware.
    pub fn can_send(&self) -> bool {
        self.line.station_errors() == 0
            && self
                .image
                .as_ref()
                .and_then(|image| image.management.as_ref())
                .is_some_and(|m| m.can_send())
    }
    /// Whether a deferred packet may share the next descriptor on this link.
    /// Recheck after processing completions, which may change the selected rate.
    pub fn can_aggregate(&self, frame: &[u8]) -> bool {
        self.can_send()
            && self
                .image
                .as_ref()
                .and_then(|image| image.management.as_ref())
                .is_some_and(|tx| tx.can_aggregate(frame))
    }

    /// Submit a frame after the owner has reserved a free TX descriptor.
    pub fn transmit(&mut self, frame: &[u8]) -> Result<u8, BootError> {
        self.transmit_batch(frame, None)
    }

    /// Send one frame or two eligible frames in one A-MSDU. On success
    /// both buffers share one slot and exactly one completion event.
    pub fn transmit_batch(&mut self, frame: &[u8], second: Option<&[u8]>) -> Result<u8, BootError> {
        if self.line.station_errors() != 0 {
            return Err(BootError::Unavailable);
        }
        let image = self.image.as_mut().ok_or(BootError::Unavailable)?;
        image
            .management
            .as_mut()
            .ok_or(BootError::ScanConfig)?
            .transmit(
                &Nic {
                    bar: &self.bar,
                    delay: self.delay,
                },
                frame,
                second,
            )
    }
    /// Consume one subframe or queue entry. Non-data notifications also count against the poll budget.
    pub fn next_event(&mut self) -> Result<Option<StationEvent>, BootError> {
        self.next_event_reusing(&mut Vec::new())
    }

    /// Consume one subframe or queue entry using the caller's Ethernet storage.
    ///
    /// The previous contents of `spare` are discarded. A receive event takes
    /// ownership of the storage. Return its vector on the next call to reuse
    /// the allocation. Other events leave an empty vector in `spare`.
    pub fn next_event_reusing(
        &mut self,
        spare: &mut Vec<u8>,
    ) -> Result<Option<StationEvent>, BootError> {
        spare.clear();
        if self.fault_reported {
            return Ok(None);
        }
        let errors = self.line.station_errors();
        if errors != 0 {
            self.mask();
            self.fault_reported = true;
            // Only a standalone firmware software fault is recoverable.
            // The queue owner retires the image before another DMA start.
            if errors == 1 << 25 {
                if let Some(management) = self
                    .image
                    .as_mut()
                    .and_then(|image| image.management.as_mut())
                {
                    management.loss.get_or_insert(StationLoss::FirmwareFault);
                }
                return Ok(Some(StationEvent::LinkLost));
            }
            return Err(BootError::Unavailable);
        }
        let image = &mut **self.image.as_mut().ok_or(BootError::Unavailable)?;
        let management = image.management.as_mut().ok_or(BootError::ScanConfig)?;
        #[cfg(any(feature = "sae-auth", test))]
        let nic = Nic {
            bar: &self.bar,
            delay: self.delay,
        };
        #[cfg(any(feature = "sae-auth", test))]
        if let Some(event) = management.live_event(&nic, None, spare) {
            if matches!(event, StationEvent::LinkLost) {
                management.retire_live();
            }
            return Ok(Some(event));
        }
        // Deliver one subframe per poll budget unit, without advancing DMA twice.
        if let Some(event) = management.next_subframe(spare) {
            return Ok(Some(event));
        }
        if image.rings.head() == self.cursor {
            return Ok(None);
        }
        let event = image.rings.packet(self.cursor, |group, cmd, seq, data| {
            if group > 1 {
                return None;
            }
            #[cfg(any(feature = "sae-auth", test))]
            if let Some(event) = management.live_event(&nic, Some((cmd, data)), spare) {
                return Some(Ok(event));
            }
            management.decode(cmd, seq, data, spare).map(Ok)
        })?;
        #[cfg(any(feature = "sae-auth", test))]
        if matches!(event, Some(StationEvent::LinkLost)) {
            management.retire_live();
        }
        self.refill()?;
        self.timeout_drain.consumed(self.cursor, event.as_ref());
        Ok(Some(event.unwrap_or(StationEvent::Notification)))
    }
    /// Next management deadline on the same monotonic clock as the queue worker.
    pub fn management_deadline(&self) -> Option<Duration> {
        #[cfg(any(feature = "sae-auth", test))]
        {
            self.image.as_ref()?.management.as_ref()?.live_deadline()
        }
        #[cfg(not(any(feature = "sae-auth", test)))]
        {
            None
        }
    }
    fn refill(&mut self) -> Result<(), BootError> {
        let rings = &mut self.image.as_mut().ok_or(BootError::Unavailable)?.rings;
        rings.refill(&self.bar, &mut self.cursor, &mut self.write)
    }
    /// Leave the current BSS before a local disconnect. Consumes the station
    /// and stops DMA on drop even when the AP does not acknowledge the request.
    /// Call from the exclusive queue task with IRQ delivery quiesced.
    pub fn leave(mut self) -> Result<(), BootError> {
        self.mask();
        if self.line.station_errors() != 0 {
            // A crashed firmware cannot transmit a leave frame.
            return self.shutdown();
        }
        let nic = Nic {
            bar: &self.bar,
            delay: self.delay,
        };
        let image = self.image.as_mut().ok_or(BootError::Unavailable)?;
        let management = image.management.as_mut().ok_or(BootError::ScanConfig)?;
        if management.connected().is_none() {
            // The peer already ended this association. Drop still stops DMA.
            return Ok(());
        }
        let (queue, slot) = management.leave(&nic)?;
        // Allow up to 50 ms for MAC retries. The retiring queue has 512
        // posted buffers, so this bounded drain never needs to repost one.
        for _ in 0..500 {
            if self.cursor == image.rings.head() {
                nic.delay_us(100);
                continue;
            }
            let status = image.rings.packet(self.cursor, |group, cmd, seq, data| {
                if group > 1 || cmd != 0x1c {
                    return None;
                }
                let reply = TxResponse::single(queue, seq, data)?;
                (reply.index == slot).then_some(Ok(reply.status))
            })?;
            self.cursor = (self.cursor + 1) % RX_COUNT;
            match status {
                Some(1) => return Ok(()),
                Some(tx) => return Err(BootError::LeaveStatus(tx)),
                None => {}
            }
        }
        Err(BootError::Command {
            command: 0x1c,
            index: self.cursor,
        })
    }

    /// Stop DMA before releasing buffers. On failure quarantine the mappings.
    pub fn shutdown(&mut self) -> Result<(), BootError> {
        if self.stop_failed {
            return Err(BootError::Stop);
        }
        self.mask();
        if let Some(image) = self.image.take() {
            self.stop_failed = true;
            (Nic {
                bar: &self.bar,
                delay: self.delay,
            })
            .stop()
            .map_err(|_| {
                self.line.failed.store(true, Ordering::Release);
                BootError::Stop
            })?;
            fence(Ordering::SeqCst);
            drop(ManuallyDrop::into_inner(image));
            self.stop_failed = false;
        }
        Ok(())
    }
}
impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PendingTx, RX_COUNT, StationEvent, StationStats, TimeoutDrain, TxKind, TxRate, TxResponse,
    };

    #[test]
    fn busy_ring_cannot_postpone_timeout_past_visible_completions() {
        let mut drain = TimeoutDrain::default();
        let complete = |index| StationEvent::Complete {
            index,
            new_rate_500kbps: None,
        };
        assert!(!drain.confirmed(7, RX_COUNT - 1, 1));
        drain.consumed(0, Some(&complete(3)));
        assert!(!drain.confirmed(7, 0, 2));
        // The last visible response completes this slot. Reuse must
        // start a fresh observation, even for the same slot number.
        drain.consumed(1, Some(&complete(7)));
        assert!(!drain.confirmed(7, 1, 3));
        drain.consumed(2, None);
        assert!(!drain.confirmed(7, 2, 4));
        drain.consumed(3, Some(&complete(6)));
        drain.consumed(4, None);
        assert!(drain.confirmed(7, 4, 5));
    }

    #[test]
    fn aggregate_retry_limit_requires_fresh_single_frame_acks() {
        let mut pending = PendingTx::default();
        let mut stats = StationStats::default();
        let reply = |index, status, failures| TxResponse {
            index,
            status,
            failures,
            retry_bit: false,
            bt_kills: 0,
            rts_failures: 0,
            rate_flags: 0x4207,
        };
        let mcs6 = TxRate {
            bps: 58_500_000,
            ht20_mcs: Some(6),
        };
        let mcs7 = TxRate {
            bps: 65_000_000,
            ht20_mcs: Some(7),
        };
        pending.submit(127, TxKind::Single, false, &mut stats);
        pending.submit(0, TxKind::Aggregate, false, &mut stats);
        pending.submit(1, TxKind::Aggregate, false, &mut stats);
        assert!(pending.aggregation_ready());
        pending
            .reclaim(reply(1, 0x83, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
            .unwrap();
        assert!(!pending.aggregation_ready());
        pending
            .reclaim(reply(127, 1, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
            .unwrap();
        pending
            .reclaim(reply(0, 1, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
            .unwrap();
        // Three fresh ACKs are followed by another retry limit. The late
        // ACK from slot 3 was submitted before that failure was observed.
        for index in 0..5 {
            pending.submit(index, TxKind::Single, false, &mut stats);
        }
        for index in 0..3 {
            pending
                .reclaim(reply(index, 1, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
                .unwrap();
        }
        pending
            .reclaim(reply(4, 0x82, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
            .unwrap();
        pending
            .reclaim(reply(3, 1, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
            .unwrap();
        // A probe, missing feedback and a lower PHY rate cannot confirm MCS7.
        for (kind, rate) in [
            (TxKind::RateProbe, Some(mcs7)),
            (TxKind::Single, None),
            (TxKind::Single, Some(mcs6)),
        ] {
            pending.submit(127, kind, false, &mut stats);
            pending
                .reclaim(reply(127, 1, 0), &mut stats, rate, Some(mcs7.bps))
                .unwrap();
        }
        pending.submit(1, TxKind::Single, false, &mut stats);
        pending.submit(2, TxKind::Single, false, &mut stats);
        pending
            .reclaim(reply(1, 1, 0), &mut stats, Some(mcs7), Some(mcs7.bps))
            .unwrap();
        assert_eq!(pending.recovery_acks_left, 3);
        // In-flight frames can report the new rate after a fallback.
        pending.rate_changed();
        pending
            .reclaim(reply(2, 1, 0), &mut stats, Some(mcs6), Some(mcs6.bps))
            .unwrap();
        // These singles belong to recovery but finish after the fourth ACK.
        pending.submit(125, TxKind::Single, false, &mut stats);
        pending.submit(126, TxKind::Single, false, &mut stats);
        for (status, retries) in [(2, 0), (1, 1), (1, 0), (1, 0), (1, 0), (1, 0)] {
            assert!(!pending.aggregation_ready());
            pending.submit(127, TxKind::Single, false, &mut stats);
            pending
                .reclaim(
                    reply(127, status, retries),
                    &mut stats,
                    Some(mcs6),
                    Some(mcs6.bps),
                )
                .unwrap();
            assert!(
                pending
                    .reclaim(reply(127, 1, 0), &mut stats, Some(mcs6), Some(mcs6.bps))
                    .is_none()
            );
        }
        assert!(pending.aggregation_ready());
        assert_eq!(stats.tx_ht20_clean, [0, 0, 0, 0, 0, 0, 6, 7]);
        assert_eq!(stats.tx_amsdu_retry_limit, 1);
        assert_eq!(stats.tx_retry_limit, 2);
        pending
            .reclaim(reply(125, 1, 0), &mut stats, Some(mcs6), Some(mcs6.bps))
            .unwrap();
        assert!(pending.aggregation_ready());
        pending
            .reclaim(reply(126, 0x83, 0), &mut stats, Some(mcs6), Some(mcs6.bps))
            .unwrap();
        assert!(!pending.aggregation_ready());
        for _ in 0..4 {
            assert!(!pending.aggregation_ready());
            pending.submit(126, TxKind::Single, false, &mut stats);
            pending
                .reclaim(reply(126, 1, 0), &mut stats, Some(mcs6), Some(mcs6.bps))
                .unwrap();
        }
        assert!(pending.aggregation_ready());
        assert_eq!(pending.slots(), 0);
        pending.submit(127, TxKind::RateProbe, false, &mut stats);
        pending
            .reclaim(reply(127, 0x83, 0), &mut stats, Some(mcs7), Some(mcs6.bps))
            .unwrap();
        assert_eq!(stats.tx_ht20_success, [0, 0, 0, 0, 0, 0, 12, 7]);
        assert_eq!(stats.tx_ht20_retry_limit, [0, 0, 0, 0, 0, 0, 1, 2]);
        assert_eq!(stats.tx_probe_retry_limit, 1);
    }

    #[test]
    fn data_responses_distinguish_success_retry_limits_and_local_completion() {
        let mut stats = StationStats::default();
        let mut pending = PendingTx::default();
        pending.submit(0, TxKind::Aggregate, true, &mut stats);
        let mut data = [0u8; 48];
        data[36..38].copy_from_slice(&257u16.to_le_bytes());
        data[40] = 1;
        for count in [0, 2] {
            data[0] = count;
            assert!(TxResponse::single(257, 127, &data).is_none());
        }
        data[0] = 1;
        assert!(TxResponse::single(1, 127, &data).is_none());
        assert!(TxResponse::single(257, 128, &data).is_none());
        for len in 0..data.len() {
            assert!(
                TxResponse::single(257, 127, &data[..len]).is_none(),
                "len={len}"
            );
        }
        // API 72 can set Retry on a successful QoS MPDU without reporting failure_frame.
        for (fc, reported, expected) in [(0x4188u16, 0, 0), (0x4988, 0, 1), (0x4988, 3, 3)] {
            data[34..36].copy_from_slice(&fc.to_le_bytes());
            data[3] = reported;
            assert_eq!(
                TxResponse::single(257, 127, &data)
                    .unwrap()
                    .unacked_attempts(),
                expected
            );
        }
        data[34..36].fill(0);
        // Reuse slot 127 for both formats while an earlier aggregate is pending.
        for (status, failures, kind) in [
            (1, 0, TxKind::Aggregate),
            (1, 2, TxKind::RateProbe),
            (0x82, 3, TxKind::Aggregate),
            (0x83, 1, TxKind::RateProbe),
            (2, 0, TxKind::Aggregate),
            (0x82, 0, TxKind::Single),
        ] {
            pending.submit(127, kind, failures > 0, &mut stats);
            data[40] = status;
            data[1] = u8::from(status == 1);
            data[2] = if status == 0x83 { 3 } else { 0 };
            data[3] = failures;
            data[4..8].copy_from_slice(&(0x4100u32 + u32::from(failures)).to_le_bytes());
            let response = || TxResponse::single(257, 0x17f, &data).unwrap();
            let bps = match status {
                1 => Some(12_000_000),
                0x82 => Some(6_000_000),
                _ => None,
            };
            let rate = bps.map(|bps| TxRate {
                bps,
                ht20_mcs: None,
            });
            assert!(
                pending
                    .reclaim(response(), &mut stats, rate, None)
                    .is_some()
            );
            assert!(
                pending
                    .reclaim(response(), &mut stats, rate, None)
                    .is_none()
            );
            assert_eq!(pending.slots(), 1);
        }
        let snapshot = pending.snapshot(stats);
        assert_eq!(snapshot.tx_pending, 1);
        assert_eq!(snapshot.tx_amsdu_pending, 1);
        assert_eq!(snapshot.tx_amsdu, 4);
        assert_eq!(snapshot.tx_amsdu_success, 1);
        assert_eq!(snapshot.tx_amsdu_retry_limit, 1);
        assert_eq!(snapshot.tx_high_pri, 4);
        assert_eq!(snapshot.tx_high_pri_retry_limit, 2);
        assert_eq!(snapshot.tx_amsdu_high_pri, 2);
        assert_eq!(snapshot.tx_amsdu_high_pri_retry_limit, 1);
        assert_eq!(stats.tx_last_success_rate_flags, Some(0x4102));
        assert_eq!(stats.tx_last_success_bps, Some(12_000_000));
        assert_eq!(stats.tx_success, 2);
        assert_eq!(stats.tx_retry_limit, 3);
        assert_eq!(stats.tx_short_retry_limit, 2);
        assert_eq!(stats.tx_bt_kills, 2);
        assert_eq!(stats.tx_rts_failures, 3);
        assert_eq!(stats.tx_rate_probes, 2);
        assert_eq!(stats.tx_probe_retry_limit, 1);
        assert_eq!(stats.tx_last_limit_bps, Some(6_000_000));
        assert_eq!(stats.tx_other, 1);
        assert_eq!(stats.tx_unacked_attempts, 6);

        data[40] = 1;
        let last = TxResponse::single(257, 0, &data).unwrap();
        pending.reclaim(last, &mut stats, None, None).unwrap();
        let snapshot = pending.snapshot(stats);
        assert_eq!(snapshot.tx_pending, 0);
        assert_eq!(snapshot.tx_amsdu_pending, 0);
        assert_eq!(snapshot.tx_amsdu_success, 2);
        assert_eq!(snapshot.tx_ht20_clean, [0; 8]);
    }
}
