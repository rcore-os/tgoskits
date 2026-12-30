//! API 72 station and TVQM management queue. Frames use separate, bounded DMA slots
//! held until the device has stopped.

use queue::{Queue, Tid};
use wifi_wpa2::{HandshakeAction, Wpa2Handshake};

use super::{
    super::{ERRORS, INT, MPDU, ScanRequest},
    BootError, Candidate, Nic, Plan, Prepared,
    ht::Mode,
};
use crate::gen3::boot::station::{PendingTx, StationLoss, TX_COUNT as COUNT, TxKind, TxResponse};

mod block_ack;
mod ccmp;
mod queue;
#[cfg(any(feature = "sae-auth", test))]
mod sae;

const AUTH: u8 = 0xb0;
const ASSOC: u8 = 0x00;
const DISASSOC: u8 = 0xa0;

pub(in crate::gen3) struct Management {
    block_ack: block_ack::Agreement,
    clock: Option<fn() -> core::time::Duration>,
    control: Queue,
    data: Option<Queue>,
    offer: Mode,
    pending: PendingTx,
    stats: crate::gen3::StationStats,
    pub(in crate::gen3::boot) loss: Option<StationLoss>,
    tx_response_version: Option<u8>,
    rates: super::rate::Control,
    tx_chains: u32,
    rx_chains: u32,
    signal_dbm: Option<i8>,
    observer: Option<(crate::gen3::FrameObserver, crate::gen3::Vec<u8>)>,
    link: Option<(ccmp::Port, Candidate, [u8; 6], usize)>,
    #[cfg(any(feature = "sae-auth", test))]
    live: Option<crate::gen3::alloc::boxed::Box<sae::join::live::Live>>,
}

impl Prepared {
    pub(in crate::gen3::boot::scan) fn allocate_management(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        ap: &Candidate,
        plan: &Plan,
        persistent: bool,
    ) -> Result<u16, BootError> {
        let mut sta = [0u8; 48];
        sta[2..4].fill(0xff); // aggregation disabled
        sta[8..14].copy_from_slice(&ap.bssid);
        sta[24..28].copy_from_slice(&0x3c020000u32.to_le_bytes()); // 20 MHz, SISO
        let offer = if !cfg!(feature = "wmm") || !persistent || ap.dtim.is_none() {
            Mode::Legacy
        } else if cfg!(feature = "ht20")
            && self.tx_response_version == Some(7)
            && plan.allows_ht20(ap.channel)
        {
            Mode::Ht20
        } else {
            Mode::Wmm
        };
        let tx = Management {
            block_ack: Default::default(),
            clock: None,
            control: Queue::new(&self.dma, Tid::Management)?,
            data: None,
            offer: offer.limit(&ap.rates.ht),
            pending: PendingTx::default(),
            stats: Default::default(),
            loss: None,
            tx_response_version: self.tx_response_version,
            rates: super::rate::Control::new(ap.rates),
            tx_chains: plan.tx,
            rx_chains: plan.rx,
            signal_dbm: None,
            observer: None,
            link: None,
            #[cfg(any(feature = "sae-auth", test))]
            live: None,
        };
        let cfg = tx.control.config();
        self.management = Some(tx);
        self.station_command(nic, cursor, (super::ADD_STA, 2944), 0x18, &sta)?;
        self.station_command(nic, cursor, (super::ADD_STA + 1, 3008), 0x1d, &cfg)?;
        Ok(self
            .management
            .as_ref()
            .ok_or(BootError::ScanConfig)?
            .control
            .id)
    }

    fn station_command(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        (index, start): (usize, usize),
        cmd: u8,
        body: &[u8],
    ) -> Result<(), BootError> {
        self.descriptor(index, start, body.len())?;
        let buffer = self.scan_commands.as_mut().ok_or(BootError::ScanConfig)?;
        let header = [cmd, 1, index as u8, 0, body.len() as u8, 0, 0, 0];
        for (offset, byte) in header.into_iter().chain(body.iter().copied()).enumerate() {
            buffer.set_cpu(start + offset, byte);
        }
        buffer.prepare_for_device(start..start + 8 + body.len());
        nic.send(index)?;
        let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
        self.rings.wait_for(
            nic,
            cursor,
            0x100 + u16::from(cmd),
            Some(index as u16),
            |data| {
                if matches!(cmd, 0x77 | 0xa9) {
                    // Both power tables have generic command completions.
                    return Ok(());
                }
                if cmd == 0x18 {
                    let status = data.try_into().map(u32::from_le_bytes).unwrap_or(u32::MAX);
                    if status & 0xff != 1 {
                        return Err(BootError::Queue(status));
                    }
                    Ok(())
                } else if let Some(queue) = tx.data.as_mut() {
                    queue.bind(data, Some(tx.control.id))
                } else {
                    tx.control.bind(data, None)
                }
            },
        )
    }

    fn start_data(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        ap: &Candidate,
        aid: u16,
        scan_mode: super::super::ScanMode,
    ) -> Result<(), BootError> {
        let offer = self.management.as_ref().ok_or(BootError::ScanConfig)?.offer;
        let mode = offer.limit(&ap.rates.ht);
        self.activate_station(nic, cursor, ap, aid, mode)?;
        // WMM admission and EDCA are independent of the optional TID 0 TX path.
        if mode != Mode::Legacy && cfg!(feature = "qos") {
            let queue = Queue::new(&self.dma, Tid::BestEffort)?;
            let cfg = queue.config();
            // Publish ownership before the doorbell. On timeout DMA may still
            // be live, so only station shutdown can release these buffers.
            self.management.as_mut().ok_or(BootError::ScanConfig)?.data = Some(queue);
            self.station_command(nic, cursor, (super::ACTIVATE + 1, 3328), 0x1d, &cfg)?;
            if mode == Mode::Ht20 {
                let mask = ap.rates.ht.eligible_mcs().ok_or(BootError::ScanConfig)?;
                let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
                tx.rates.enable_ht20(mask, tx.tx_chains);
                tx.stats.ht20_mcs = Some(mask);
            }
        }
        let enabled = super::power::configure(
            self.station_power,
            scan_mode,
            ap.interval,
            ap.dtim,
            mode != Mode::Legacy,
            |slot, cmd, body| self.station_command(nic, cursor, slot, cmd, body),
        )?;
        let stats = &mut self.management.as_mut().ok_or(BootError::ScanConfig)?.stats;
        stats.wmm = mode != Mode::Legacy;
        stats.dtim_power_save = enabled;
        Ok(())
    }

    // SESSION_PROTECTION_CMD v1 gives the unassociated MAC time on the
    // chosen channel. Firmware sends a v2 start notification separately from
    // the command reply. Accept either ordering, but require both.
    async fn reserve_channel(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        request: &mut ScanRequest<'_>,
    ) -> Result<(), BootError> {
        const START: usize = 3072;
        const INDEX: usize = super::RESERVE;
        self.descriptor(INDEX, START, 24)?;
        let payload = self.scan_commands.as_mut().ok_or(BootError::ScanConfig)?;
        let mut cmd = [0u8; 32];
        cmd[..8].copy_from_slice(&[5, 3, INDEX as u8, 0, 24, 0, 0, 0]);
        cmd[12] = 1; // FW_CTXT_ACTION_ADD on MAC zero
        cmd[20..24].copy_from_slice(&2929u32.to_le_bytes()); // 3 s in TUs
        for (offset, byte) in cmd.into_iter().enumerate() {
            payload.set_cpu(START + offset, byte);
        }
        payload.prepare_for_device(START..START + cmd.len());
        nic.send(INDEX)?;
        let mut reply = false;
        let mut started = false;
        for _ in 0..self.rings.receive.len() {
            if !core::future::poll_fn(|_| request.waiter.poll_wait(&request.irq)).await {
                break;
            }
            let cause = nic.read(INT)?;
            if cause & ERRORS != 0 {
                return Err(BootError::Fault {
                    command: 0x305,
                    interrupt: cause,
                    index: *cursor,
                });
            }
            let head = self.rings.head();
            if head < *cursor || head > self.rings.receive.len() {
                return Err(BootError::Notification(head));
            }
            while *cursor < head {
                let index = *cursor;
                *cursor += 1;
                self.rings.packet(index, |group, cmd, seq, data| {
                    match (group, cmd) {
                        (3, 5) if seq == INDEX as u16 => reply = true,
                        (3, 0xfb)
                            if data.len() == 16 && data[..4] == [0; 4] && data[12..] == [0; 4] =>
                        {
                            if data[4..12] != [1, 0, 0, 0, 1, 0, 0, 0] {
                                return Some(Err(BootError::Channel { reply, started }));
                            }
                            started = true;
                        }
                        _ => {}
                    }
                    Some(Ok(()))
                })?;
            }
            if reply && started {
                return Ok(());
            }
        }
        Err(BootError::Channel { reply, started })
    }

    pub(in crate::gen3::boot::scan) async fn associate(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        request: &mut ScanRequest<'_>,
        ap: &mut Candidate,
        addr: [u8; 6],
    ) -> Result<(u16, bool, bool), BootError> {
        let seed = request
            .credentials
            .as_ref()
            .map(|keys| u64::from_le_bytes(keys.nonce[..8].try_into().unwrap()));
        let mut port: Option<ccmp::Port> = None;
        let mut started = false;
        let mut handshake = request
            .credentials
            .take()
            .map(|keys| Wpa2Handshake::new(*keys.pmk, ap.bssid, addr, *keys.nonce));
        let mut received = false;
        let mut final_index = None;
        let mut confirmed = false;
        let mut step = 0;
        self.reserve_channel(nic, cursor, request).await?;
        let mut encrypted = 0;
        let mut accepted_frames = 0;
        'exchange: for subtype in [AUTH, ASSOC] {
            nic.check_radio()?;
            self.management
                .as_mut()
                .ok_or(BootError::ScanConfig)?
                .send_control(nic, subtype, ap, addr, request.ssid)?;
            let mut status = 0xff;
            let mut associated = None;
            for _ in 0..self.rings.receive.len() {
                if !core::future::poll_fn(|_| request.waiter.poll_wait(&request.irq)).await {
                    if started {
                        request.waiter.progress(status, encrypted, accepted_frames);
                    }
                    if let Some(aid) = associated {
                        if !confirmed && handshake.is_some() {
                            return Err(BootError::HandshakeTimeout { step, tx: status });
                        }
                        return Ok((aid, received, confirmed));
                    }
                    return Err(BootError::Management {
                        subtype,
                        tx: status,
                        status: 0xffff,
                    });
                }
                let cause = nic.read(INT)?;
                if cause & ERRORS != 0 {
                    return Err(BootError::Fault {
                        command: 0x1c,
                        interrupt: cause,
                        index: *cursor,
                    });
                }
                let head = self.rings.head();
                if head < *cursor || head > self.rings.receive.len() {
                    return Err(BootError::Notification(head));
                }
                let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
                let mut accepted = None;

                while *cursor < head {
                    let index = *cursor;
                    *cursor += 1;
                    let result = self.rings.packet(index, |group, cmd, seq, data| {
                        if group > 1 {
                            return None;
                        }
                        if cmd == 0x1c {
                            let reply = TxResponse::single(tx.control.id, seq, data)?;
                            status = reply.status;
                            if final_index == Some(reply.index) && status == 1 {
                                confirmed = true;
                            }
                        }
                        if cmd != MPDU {
                            return None;
                        }
                        if started {
                            if data.len() >= 86
                                && data[65] & 0x42 == 0x42
                                && data[74..80] == ap.bssid
                                && (data[68..74] == addr || data[68..74] == [0xff; 6])
                            {
                                encrypted += 1;
                            }
                            let frame = port.as_mut()?.receive(data, None)?;
                            accepted_frames += 1;
                            let packet = request.waiter.check_frame(frame)?;
                            return tx
                                .send_data(nic, &packet, None, Some((port.as_mut()?, ap)))
                                .err()
                                .map(Err);
                        }
                        // The AP can send M1 in the same IRQ batch as the association response.
                        if associated.is_some() || (subtype == ASSOC && accepted.is_some()) {
                            let key = eapol_key(data, ap, addr)?;
                            if !received && !is_m1(key) {
                                return None;
                            }
                            received = true;
                            let state = handshake.as_mut()?;
                            if final_index.is_some() {
                                return None;
                            }
                            let action = match state.process(key) {
                                Ok(action) => action,
                                Err(error) => return Some(Err(BootError::Wpa(error))),
                            };
                            let result = match action {
                                HandshakeAction::SendM2(pdu) => {
                                    step = 2;
                                    status = 0xff;
                                    tx.send_control(nic, 8, ap, addr, &pdu)
                                }
                                HandshakeAction::InstallKeys(keys) => {
                                    // Do not open the data port until M4 is acknowledged.
                                    final_index = Some(tx.control.index());
                                    step = 4;
                                    status = 0xff;
                                    let result = tx.send_control(nic, 8, ap, addr, &keys.m4);
                                    port = Some(ccmp::Port::new(keys, addr, ap));
                                    result
                                }
                            };
                            return result.err().map(Err);
                        }
                        let (code, aid) = response(data, subtype, ap, addr)?;
                        Some(if code == 0 {
                            if subtype == ASSOC {
                                tx.rates = super::rate::Control::new(ap.rates);
                            }
                            Ok(aid)
                        } else {
                            Err(BootError::Management {
                                subtype,
                                tx: status,
                                status: code,
                            })
                        })
                    })?;
                    if result.is_some() {
                        accepted = result;
                    }
                }
                if let Some(aid) = accepted {
                    if subtype == AUTH {
                        continue 'exchange;
                    }
                    associated = Some(aid);
                }
                if let Some(aid) = associated {
                    if confirmed && !started {
                        self.start_data(nic, cursor, ap, aid, request.mode)?;
                        status = 0xff;
                        let tx = self.management.as_mut().ok_or(BootError::ScanConfig)?;
                        if request.mode == super::super::ScanMode::Station {
                            tx.observer = request
                                .waiter
                                .frame_observer()
                                .map(|observe| (observe, request.ssid.to_vec()));
                            let mut active = port.take().ok_or(BootError::ScanConfig)?;
                            if cfg!(feature = "amsdu-rx") && tx.stats.ht20_mcs.is_some() {
                                active.enable_amsdu();
                            }
                            if let Some(queue) = &tx.data {
                                tx.clock = request.waiter.station_clock();
                                let request = tx.block_ack.request(
                                    ap.gp2 as u8,
                                    queue.sequence(),
                                    cfg!(feature = "amsdu-tx") && tx.stats.ht20_mcs.is_some(),
                                    tx.clock.map(|now| now()),
                                );
                                tx.send_control(nic, block_ack::ACTION, ap, addr, &request)?;
                            }
                            tx.link = Some((active, ap.clone(), addr, *cursor));
                            return Ok((aid, true, true));
                        }
                        let Some(frame) = request
                            .waiter
                            .begin_check(addr, seed.ok_or(BootError::ScanConfig)?)
                        else {
                            return Ok((aid, received, true));
                        };
                        let port = port.as_mut().ok_or(BootError::ScanConfig)?;
                        tx.send_data(nic, &frame, None, Some((port, ap)))?;
                        started = true;
                    }
                    if request.waiter.verified() || (received && handshake.is_none()) {
                        return Ok((aid, received, confirmed));
                    }
                    continue;
                }
                if !matches!(status, 0xff | 1 | 2) {
                    return Err(BootError::Management {
                        subtype,
                        tx: status,
                        status: 0xffff,
                    });
                }
            }
            return Err(BootError::Notification(*cursor));
        }
        Err(BootError::Notification(*cursor))
    }
}

impl Management {
    fn update_signal(&mut self, data: &[u8]) {
        if let Some(signal) = super::super::signal_dbm(data, self.rx_chains) {
            self.signal_dbm = Some(signal);
        }
    }

    fn data_queue(&self) -> &Queue {
        self.data.as_ref().unwrap_or(&self.control)
    }

    fn active_agreement(&self) -> &block_ack::Agreement {
        self.block_ack.at(self.block_ack.sample(self.clock))
    }

    pub(in crate::gen3::boot) fn stats(&self) -> crate::gen3::StationStats {
        crate::gen3::StationStats {
            tx_ba_window: self.active_agreement().window(),
            qos_queue: self.data.as_ref().map(|queue| queue.id),
            ..self.pending.snapshot(self.stats)
        }
    }

    pub(in crate::gen3::boot) fn status(&self) -> Option<crate::gen3::StationInfo> {
        let peer = self.link.as_ref().map(|(_, peer, ..)| peer);
        #[cfg(any(feature = "sae-auth", test))]
        let peer = self.live.as_ref().map(|live| &live.peer).or(peer);
        let peer = peer?;
        Some(crate::gen3::StationInfo {
            bssid: peer.bssid,
            channel: peer.channel,
            tx_bps: self.rates.tx_bps(),
            signal_dbm: self.signal_dbm,
        })
    }

    // Only the current authenticated station can leave its own BSS. The
    // queue is retired immediately afterwards, so no slot can be reused.
    pub(in crate::gen3::boot) fn leave(&mut self, nic: &Nic<'_>) -> Result<(u16, u8), BootError> {
        if self.data.is_none() && !self.can_send() {
            return Err(BootError::QueueFull(self.control.id));
        }
        #[cfg(any(feature = "sae-auth", test))]
        if let Some(live) = &mut self.live {
            return live.leave(nic, &mut self.control, self.pending.slots());
        }
        let (_, peer, local, _) = self.link.as_ref().ok_or(BootError::ScanConfig)?;
        let index = self.control.index();
        self.send_control(nic, DISASSOC, &peer.clone(), *local, &[])?;
        Ok((self.control.id, index))
    }

    pub(in crate::gen3::boot) fn can_send(&self) -> bool {
        self.slot_available(self.active_agreement())
    }

    fn slot_available(&self, agreement: &block_ack::Agreement) -> bool {
        #[cfg(any(feature = "sae-auth", test))]
        if let Some(live) = &self.live {
            return live.can_send(self.pending.slots(), self.control.index());
        }
        agreement.permits_slot(self.data_queue().index(), self.pending.slots())
    }

    pub(in crate::gen3::boot) fn connected(&self) -> Option<([u8; 6], usize)> {
        #[cfg(any(feature = "sae-auth", test))]
        if let Some(live) = &self.live {
            return Some((live.local, live.cursor));
        }
        self.link
            .as_ref()
            .map(|(_, _, local, cursor)| (*local, *cursor))
    }
    pub(in crate::gen3::boot) fn can_aggregate(&self, frame: &[u8]) -> bool {
        self.active_agreement().allows_amsdu() && self.eligible(frame)
    }

    fn eligible(&self, frame: &[u8]) -> bool {
        cfg!(feature = "amsdu-tx")
            && self.data.is_some()
            && self.pending.aggregation_ready()
            && self.rates.can_aggregate()
            && self
                .link
                .as_ref()
                .is_some_and(|(port, ..)| port.aggregatable(frame))
    }

    pub(in crate::gen3::boot) fn transmit(
        &mut self,
        nic: &Nic<'_>,
        frame: &[u8],
        second: Option<&[u8]>,
    ) -> Result<u8, BootError> {
        #[cfg(any(feature = "sae-auth", test))]
        if self.live.is_some() && !matches!(frame.get(12..14), Some([8, 0] | [8, 6])) {
            return Err(BootError::ScanConfig);
        }
        // Use one instant for the slot window and the aggregation decision.
        let now = self.block_ack.sample(self.clock);
        let agreement = self.block_ack.at(now);
        if second.is_some() && self.block_ack.allows_amsdu() && !agreement.allows_amsdu() {
            return Err(BootError::AggregationExpired);
        }
        if !self.slot_available(agreement)
            || second.is_some_and(|next| {
                !agreement.allows_amsdu() || !self.eligible(frame) || !self.eligible(next)
            })
        {
            return Err(BootError::ScanConfig);
        }
        if let (Some(data), Some((_, peer, local, _))) = (&self.data, &self.link)
            && let Some(request) = self.block_ack.renew(
                now,
                data.sequence(),
                self.pending.slots(),
                self.control.submitted(),
            )
            && let Err(error) =
                self.send_control(nic, block_ack::ACTION, &peer.clone(), *local, &request)
        {
            self.block_ack = Default::default();
            return Err(error);
        }
        let index = self.data_queue().index();
        self.send_data(nic, frame, second, None)?;
        self.block_ack.submitted(now);
        Ok(index)
    }
    pub(in crate::gen3::boot) fn has_subframe(&self) -> bool {
        self.link.as_ref().is_some_and(|(port, ..)| port.pending())
    }

    pub(in crate::gen3::boot) fn next_subframe(
        &mut self,
        spare: &mut crate::gen3::Vec<u8>,
    ) -> Option<crate::gen3::StationEvent> {
        let (port, ..) = self.link.as_mut()?;
        let frame = port.next_subframe(spare)?;
        self.stats.rx_frames = self.stats.rx_frames.saturating_add(1);
        Some(crate::gen3::StationEvent::Receive(frame))
    }

    pub(in crate::gen3::boot) fn decode(
        &mut self,
        cmd: u8,
        seq: u16,
        data: &[u8],
        spare: &mut crate::gen3::Vec<u8>,
    ) -> Option<crate::gen3::StationEvent> {
        use crate::gen3::StationEvent;
        match cmd {
            MPDU => {
                let (port, peer, local, _) = self.link.as_mut()?;
                if self.data.is_some() && data.get(64) == Some(&block_ack::ACTION) {
                    self.block_ack
                        .receive(data, peer, *local, self.clock.map(|now| now()));
                    return None;
                }
                if let Some(reason) = peer_departure(data, peer, *local) {
                    self.loss.get_or_insert(reason);
                    // A peer departure ends the association. Missing beacons
                    // alone cannot tell us whether the AP still holds it.
                    self.link = None;
                    return Some(StationEvent::LinkLost);
                }
                if let Some((observe, ssid)) = &self.observer
                    && data.get(64) == Some(&0x80)
                {
                    super::super::target_beacon(
                        data,
                        peer,
                        ssid,
                        Some(*observe),
                        super::super::signal_dbm(data, self.rx_chains),
                    )?;
                    return None;
                }
                let frame = port.receive_reusing(
                    data,
                    self.observer
                        .as_ref()
                        .map(|(observe, _)| (*observe, self.rx_chains)),
                    spare,
                );
                self.stats.rx_amsdu_split_drops = port.split_drops;
                let frame = frame?;
                self.stats.rx_amsdu = port.aggregates;
                self.update_signal(data);
                self.stats.rx_frames = self.stats.rx_frames.saturating_add(1);
                Some(StationEvent::Receive(frame))
            }
            0xa2 if self.connected().is_some() => {
                self.loss.get_or_insert(beacon_loss(data)?);
                Some(StationEvent::LinkLost)
            }
            0x1c => {
                let reply = TxResponse::single(self.data_queue().id, seq, data)?;
                #[cfg(any(feature = "sae-auth", test))]
                if let Some(live) = &mut self.live
                    && live.reclaim(reply.index)
                {
                    return Some(if matches!(reply.status, 1 | 2) {
                        StationEvent::Notification
                    } else {
                        self.loss
                            .get_or_insert(StationLoss::ManagementTx(reply.status));
                        StationEvent::LinkLost
                    });
                }
                let index = reply.index;
                let rate =
                    super::rate::ReportedRate::decode(self.tx_response_version, reply.rate_flags);
                let reply = self.pending.reclaim(
                    reply,
                    &mut self.stats,
                    rate.details(),
                    self.rates.ht_bps(),
                )?;
                let new_rate_500kbps =
                    self.rates
                        .complete(usize::from(index), reply.status, reply.failures, rate);
                if new_rate_500kbps.is_some() {
                    self.pending.rate_changed();
                }
                Some(StationEvent::Complete {
                    index,
                    new_rate_500kbps,
                })
            }
            _ => None,
        }
    }

    // During the boot check the port has not yet moved into a persistent
    // station. Only the persistent station participates in rate control.
    fn send_data(
        &mut self,
        nic: &Nic<'_>,
        frame: &[u8],
        second: Option<&[u8]>,
        diagnostic: Option<(&mut ccmp::Port, &Candidate)>,
    ) -> Result<(), BootError> {
        let bootstrap = diagnostic.is_some();
        let (port, fixed_rate) = match diagnostic {
            Some((port, ap)) => (port, Some(ap.rates.initial_rate())),
            None => {
                let port = self.link.as_mut().map(|(port, ..)| port);
                #[cfg(any(feature = "sae-auth", test))]
                let port = port.or_else(|| self.live.as_mut()?.port());
                (port.ok_or(BootError::ScanConfig)?, None)
            }
        };
        let mut packet = [0u8; queue::DATA_SLOT];
        let queue = self.data.as_mut().unwrap_or(&mut self.control);
        let len = port
            .protect(frame, second, &mut packet[32..], queue.tid)
            .ok_or(BootError::ScanConfig)?;
        packet[54..56].copy_from_slice(&queue.sequence());
        if !bootstrap && self.rates.recovering() {
            packet[6] = queue::HIGH_PRI;
        }
        let index = queue.index();
        queue.submit(nic, &mut packet, len, bootstrap, |index| {
            fixed_rate.unwrap_or_else(|| self.rates.select(index))
        })?;
        if !bootstrap {
            // TID preparation finalized the flags and rate selection already
            // consumed a position in the recovery window.
            let high_pri = packet[6] & queue::HIGH_PRI != 0;
            // A fallback can invalidate the probe before its response arrives.
            let kind = if second.is_some() {
                TxKind::Aggregate
            } else if self.rates.is_probe(index) {
                TxKind::RateProbe
            } else {
                TxKind::Single
            };
            self.pending.submit(index, kind, high_pri, &mut self.stats);
        }
        Ok(())
    }

    fn send_association(
        &mut self,
        nic: &Nic<'_>,
        ap: &Candidate,
        addr: [u8; 6],
        ssid: &[u8],
        security: &[u8],
    ) -> Result<(), BootError> {
        let mut packet = [0; 2048];
        packet[36..42].copy_from_slice(&ap.bssid);
        packet[42..48].copy_from_slice(&addr);
        packet[48..54].copy_from_slice(&ap.bssid);
        packet[54..56].copy_from_slice(&self.control.sequence());
        let body = association_body(&mut packet[56..], ap.channel, self.offer, ssid, security)?;
        self.control.submit(nic, &mut packet, 24 + body, true, |_| {
            ap.rates.initial_rate()
        })
    }

    fn send_control(
        &mut self,
        nic: &Nic<'_>,
        subtype: u8,
        ap: &Candidate,
        addr: [u8; 6],
        payload: &[u8],
    ) -> Result<(), BootError> {
        if subtype == ASSOC {
            const PSK: &[u8] = &[
                48, 20, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 2, 0, 0,
            ];
            return self.send_association(nic, ap, addr, payload, PSK);
        }
        let limit = if subtype == 8 { 192 } else { 32 };
        if payload.len() > limit {
            return Err(BootError::ScanConfig);
        }
        let mut packet = [0u8; 2048];
        packet[32] = subtype;
        packet[36..42].copy_from_slice(&ap.bssid);
        packet[42..48].copy_from_slice(&addr);
        packet[48..54].copy_from_slice(&ap.bssid);
        let body = if subtype == 8 {
            packet[33] = 1; // To DS, plaintext until key installation
            packet[54..56].copy_from_slice(&self.control.sequence());
            packet[56..64].copy_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e]);
            packet[64..64 + payload.len()].copy_from_slice(payload);
            8 + payload.len()
        } else if subtype == AUTH {
            packet[58] = 1; // Open System authentication transaction 1
            6
        } else if subtype == block_ack::ACTION {
            packet[54..56].copy_from_slice(&self.control.sequence());
            packet[56..56 + payload.len()].copy_from_slice(payload);
            payload.len()
        } else if subtype == DISASSOC {
            packet[54..56].copy_from_slice(&self.control.sequence());
            packet[56..58].copy_from_slice(&8u16.to_le_bytes()); // STA leaving this BSS
            2
        } else {
            return Err(BootError::ScanConfig);
        };
        self.control
            .submit(nic, &mut packet, 24 + body, self.link.is_none(), |_| {
                ap.rates.initial_rate()
            })
    }
}

// The station IEs come from the same transaction that constructs EAPOL M2.
fn association_body(
    out: &mut [u8],
    channel: u8,
    offer: Mode,
    ssid: &[u8],
    security: &[u8],
) -> Result<usize, BootError> {
    if !(1..=32).contains(&ssid.len()) || security.is_empty() {
        return Err(BootError::ScanConfig);
    }
    let fixed = [0x11, 0x04, 10, 0, 0, ssid.len() as u8];
    let mut end = 0;
    for field in [
        &fixed[..],
        ssid,
        super::rate::association_rates(channel),
        security,
    ] {
        let next = end + field.len();
        out.get_mut(end..next)
            .ok_or(BootError::ScanConfig)?
            .copy_from_slice(field);
        end = next;
    }
    // The SAE diagnostic uses the legacy PHY and supplies its complete RSNE/RSNXE.
    let mut extra = [0; 64];
    let n = offer.association_ies(&mut extra);
    out.get_mut(end..end + n)
        .ok_or(BootError::ScanConfig)?
        .copy_from_slice(&extra[..n]);
    Ok(end + n)
}

// MISSED_BEACON_NTFY_API_S_VER_3, MAC_CONTEXT 0. The short threshold
// only indicates a beacon loss; use the driver's long connection-loss limit.
fn beacon_loss(data: &[u8]) -> Option<StationLoss> {
    if data.len() != 20 || data[..4] != [0; 4] {
        return None;
    }
    let missed = u32::from_le_bytes(data[8..12].try_into().ok()?);
    (missed > 16).then_some(StationLoss::MissedBeacons(missed))
}

fn peer_departure(data: &[u8], peer: &Candidate, local: [u8; 6]) -> Option<StationLoss> {
    let (header, body, pad) = departure(data, peer)?;
    if header[1] & !0x08 != 0 || (header[4..10] != local && header[4..10] != [0xff; 6]) {
        return None;
    }
    let reason = u16::from_le_bytes(body.get(pad..pad + 2)?.try_into().ok()?);
    Some(if header[0] == DISASSOC {
        StationLoss::Disassociated(reason)
    } else {
        StationLoss::Deauthenticated(reason)
    })
}

fn departure<'a>(data: &'a [u8], peer: &Candidate) -> Option<(&'a [u8; 24], &'a [u8], usize)> {
    management_frame(data, peer).filter(|(header, ..)| matches!(header[0], 0xa0 | 0xc0))
}

fn management_frame<'a>(
    data: &'a [u8],
    peer: &Candidate,
) -> Option<(&'a [u8; 24], &'a [u8], usize)> {
    let (desc, frame, pad) = super::super::rx_mpdu(data)?;
    if frame.len() < 26 + pad
        || desc[3] & 0x40 != 0
        || desc[12] & 3 != 3
        || desc[42] != peer.channel
        || !matches!(frame[0], 0xa0 | 0xc0 | 0xd0)
        || frame[1] & !0x78 != 0
        || frame[22] & 0x0f != 0
        || frame[10..16] != peer.bssid
        || frame[16..22] != peer.bssid
    {
        return None;
    }
    Some((frame[..24].try_into().ok()?, &frame[24..], pad))
}

fn response(data: &[u8], subtype: u8, ap: &mut Candidate, addr: [u8; 6]) -> Option<(u16, u16)> {
    let (desc, frame, pad) = super::super::rx_mpdu(data)?;
    if frame.len() < 30 + pad
        || desc[12] & 3 != 3
        || desc[42] != ap.channel
        || frame[1] & !0x38 != 0
        || frame[22] & 0x0f != 0
        || frame[4..10] != addr
        || frame[10..16] != ap.bssid
        || frame[16..22] != ap.bssid
    {
        return None;
    }
    let fields = &frame[24 + pad..];
    if subtype == AUTH && frame[0] == AUTH && fields[..4] == [0, 0, 2, 0] {
        Some((u16::from_le_bytes([fields[4], fields[5]]), 0))
    } else if subtype == ASSOC && frame[0] == 0x10 {
        let code = u16::from_le_bytes([fields[2], fields[3]]);
        let aid = u16::from_le_bytes([fields[4], fields[5]]) & 0x3fff;
        if code == 0 {
            if !(1..=2007).contains(&aid) {
                return None;
            }
            ap.rates = ap.rates.associated(&fields[6..], ap.channel)?;
        }
        Some((code, aid))
    } else {
        None
    }
}

fn is_m1(key: &[u8]) -> bool {
    key.get(5..7) == Some(&[0, 0x8a])
}

// Only deliver intact From-DS EAPOL-Key frames from the selected authenticator.
fn eapol_key<'a>(data: &'a [u8], ap: &Candidate, addr: [u8; 6]) -> Option<&'a [u8]> {
    let (desc, frame, pad) = super::super::rx_mpdu(data)?;
    if frame.len() < 24 + pad
        || desc[12] & 3 != 3
        || desc[42] != ap.channel
        || frame[1] & 0xc7 != 2
        || frame[22] & 15 != 0
        || frame[4..10] != addr
        || frame[10..16] != ap.bssid
        || frame[16..22] != ap.bssid
    {
        return None;
    }
    let header = match frame[0] {
        8 => 24,
        0x88 if frame.len() >= 26 + pad && frame[24] & 0x80 == 0 => 26,
        _ => return None,
    };
    let key = frame
        .get(header + pad..)?
        .strip_prefix(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e])?;
    if key.len() < 99
        || !matches!(key[0], 1 | 2)
        || key[1] != 3
        || key[4] != 2
        || key[7..9] != [0, 16]
    {
        return None;
    }
    let end = 4 + usize::from(u16::from_be_bytes([key[2], key[3]]));
    let extra = usize::from(u16::from_be_bytes([key[97], key[98]]));
    if end != 99 + extra || end != key.len() {
        return None;
    }
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn first_key<'a>(data: &'a [u8], ap: &Candidate, addr: [u8; 6]) -> Option<&'a [u8]> {
        eapol_key(data, ap, addr).filter(|key| is_m1(key))
    }

    #[test]
    fn first_message_requires_an_intact_from_ds_key_for_this_station() {
        let ap = Candidate {
            channel: 11,
            bssid: [2; 6],
            interval: 100,
            gp2: 0,
            tsf: 0,
            dtim: None,
            psk_ccmp: true,
            sae: Default::default(),
            security: None,
            rates: Default::default(),
            short_slot: false,
        };
        let local = [4; 6];
        for (subtype, header, pad) in [(8, 24, 0), (0x88, 26, 2)] {
            let mut data = [0u8; 64 + 28 + 8 + 99];
            data[0] = (header + pad + 8 + 99) as u8;
            data[3] = if pad == 2 { 0x20 } else { 0 };
            data[12] = 3;
            data[42] = 11;
            data[64..66].copy_from_slice(&[subtype, 2]);
            data[68..74].copy_from_slice(&local);
            data[74..86].fill(2);
            let llc = 64 + header + pad;
            data[llc..llc + 8].copy_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e]);
            let key = llc + 8;
            data[key..key + 9].copy_from_slice(&[2, 3, 0, 95, 2, 0, 0x8a, 0, 16]);
            assert_eq!(first_key(&data, &ap, local), Some(&data[key..key + 99]));
            assert!(first_key(&data, &ap, [6; 6]).is_none());
            assert!(first_key(&data[..key + 98], &ap, local).is_none());
            for (offset, mask) in [(65, 1), (74, 1), (key + 6, 8), (key + 98, 1)] {
                data[offset] ^= mask;
                assert!(first_key(&data, &ap, local).is_none());
                data[offset] ^= mask;
            }
        }
    }

    #[test]
    fn loss_requires_matching_station_or_long_beacon_gap() {
        let mut notification = [0u8; 20];
        notification[4] = 18;
        notification[8] = 16;
        assert_eq!(beacon_loss(&notification), None);
        notification[8] = 17;
        assert_eq!(
            beacon_loss(&notification),
            Some(StationLoss::MissedBeacons(17))
        );
        assert_eq!(beacon_loss(&notification[..19]), None);
        notification[0] = 1;
        assert_eq!(beacon_loss(&notification), None);

        let peer = Candidate {
            bssid: [2; 6],
            interval: 100,
            gp2: 0,
            tsf: 0,
            dtim: None,
            channel: 6,
            psk_ccmp: true,
            sae: Default::default(),
            security: None,
            rates: Default::default(),
            short_slot: false,
        };
        let local = [4; 6];
        let mut data = [0u8; 92];
        data[0] = 26;
        data[12] = 3;
        data[42] = 6;
        data[64] = 0xc0;
        data[68..74].copy_from_slice(&local);
        data[74..86].fill(2);
        data[88..90].copy_from_slice(&0x1234u16.to_le_bytes());
        assert_eq!(
            peer_departure(&data, &peer, local),
            Some(StationLoss::Deauthenticated(0x1234))
        );
        for offset in [12, 42, 64, 65, 68, 74, 80, 86] {
            let mut invalid = data;
            invalid[offset] ^= 1;
            assert_eq!(peer_departure(&invalid, &peer, local), None);
        }
        data[64] = 0xa0;
        data[68..74].fill(0xff);
        data[0] += 2;
        data[3] = 0x20;
        data[90..92].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(
            peer_departure(&data, &peer, local),
            Some(StationLoss::Disassociated(8))
        );
        assert_eq!(peer_departure(&data[..91], &peer, local), None);
    }

    #[test]
    fn association_requires_peer_address_channel_transaction_and_aid() {
        let mut ap = Candidate {
            channel: 11,
            bssid: [2; 6],
            interval: 100,
            gp2: 0,
            tsf: 0,
            dtim: None,
            psk_ccmp: true,
            sae: Default::default(),
            security: None,
            rates: Default::default(),
            short_slot: false,
        };
        let local = [4; 6];
        let mut data = [0u8; 94];
        data[0] = 30;
        data[12] = 3;
        data[42] = 11;
        data[64] = AUTH;
        data[68..74].copy_from_slice(&local);
        data[74..86].fill(2);
        data[90] = 1;
        assert_eq!(response(&data, AUTH, &mut ap, local), None);
        data[90] = 2;
        assert_eq!(response(&data, AUTH, &mut ap, local), Some((0, 0)));
        data[64] = 0x10;
        data[90] = 0;
        assert_eq!(response(&data, ASSOC, &mut ap, local), None);
        data[92..94].copy_from_slice(&[7, 0xc0]);
        assert_eq!(response(&data, ASSOC, &mut ap, local), Some((0, 7)));
        // The descriptor is on the expected channel, but HT Operation
        // identifies another primary. Do not accept this AID.
        let mut conflict = data.to_vec();
        conflict.extend_from_slice(&[61, 22, 6]);
        conflict.extend_from_slice(&[0; 21]);
        conflict[0] += 24;
        assert_eq!(response(&conflict, ASSOC, &mut ap, local), None);
        ap.rates.include(&[2, 12, 48, 108], 11);
        for ies in [&[1, 1, 24][..], &[1, 1, 12, 50, 2, 48], &[1, 2, 12, 0xff]] {
            let mut invalid = data.to_vec();
            invalid.extend_from_slice(ies);
            invalid[0] += ies.len() as u8;
            assert_eq!(response(&invalid, ASSOC, &mut ap, local), None);
            assert_eq!(ap.rates.initial_rate(), 0x4000);
        }
        let mut valid = data.to_vec();
        valid.extend_from_slice(&[1, 2, 12, 24, 50, 1, 48]);
        valid[0] += 7;
        assert_eq!(response(&valid, ASSOC, &mut ap, local), Some((0, 7)));
        assert_eq!(ap.rates.initial_rate(), 0x4100);
        data[42] = 6;
        assert_eq!(response(&data, ASSOC, &mut ap, local), None);
        data[42] = 11;
        data[74] = 0;
        assert_eq!(response(&data, ASSOC, &mut ap, local), None);
    }
}
