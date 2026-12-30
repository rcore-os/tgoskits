//! The network poll group takes ownership of the authenticated association.
use rand_chacha::{
    ChaCha20Rng,
    rand_core::{RngCore, SeedableRng},
};

use super::{
    super::super::{Queue, Tid},
    BootError, Box, Candidate, Duration, Keys, MPDU, Management, Nic, Phase, Port, Report,
    ScanRequest, ScanWait, Zeroizing, eapol_key,
};
use crate::gen3::{StationEvent, Vec};

pub(crate) struct Live {
    keys: Keys,
    pub(crate) peer: Candidate,
    pub(crate) local: [u8; 6],
    pub(crate) cursor: usize,
    clock: fn() -> Duration,
    random: ChaCha20Rng,
    internal: u128,
}

// Internal replies use the same ring as Ethernet TX but have no stack token.
struct Replies<'a, 'bar> {
    queue: &'a mut Queue,
    nic: &'a Nic<'bar>,
    pending: u128,
    internal: &'a mut u128,
    rate: u32,
}

impl Replies<'_, '_> {
    fn send(&mut self, packet: &mut [u8], len: usize) -> Result<u8, BootError> {
        let index = self.queue.index();
        let bit = 1u128 << index;
        if (self.pending | *self.internal) & bit != 0 {
            return Err(BootError::QueueFull(self.queue.id));
        }
        packet[54..56].copy_from_slice(&self.queue.sequence());
        self.queue
            .submit(self.nic, packet, len, false, |_| self.rate)?;
        *self.internal |= bit;
        Ok(index)
    }

    fn management(&mut self, frame: &[u8]) -> Result<u8, BootError> {
        let mut packet = [0; 32 + 44];
        packet[32..]
            .get_mut(..frame.len())
            .ok_or(BootError::Sae)?
            .copy_from_slice(frame);
        self.send(&mut packet, frame.len())
    }

    fn group_reply(&mut self, port: &mut Port, frame: &[u8]) -> Result<(), BootError> {
        let mut packet = [0; 256];
        let len = port
            .protect(frame, None, &mut packet[32..], Tid::Management)
            .ok_or(BootError::Sae)?;
        self.send(&mut packet, len).map(|_| ())
    }

    fn m4(&mut self, peer: [u8; 6], local: [u8; 6], pdu: &[u8]) -> Result<u8, BootError> {
        let mut packet = [0; 64 + 99];
        packet[32..34].copy_from_slice(&[8, 1]);
        packet[36..42].copy_from_slice(&peer);
        packet[42..48].copy_from_slice(&local);
        packet[48..54].copy_from_slice(&peer);
        packet[56..64].copy_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e]);
        if pdu.len() != 99 {
            return Err(BootError::Sae);
        }
        packet[64..].copy_from_slice(pdu);
        self.send(&mut packet, 32 + pdu.len())
    }
}

impl Live {
    pub(super) fn new(
        phase: Phase,
        waiter: &mut dyn ScanWait,
        peer: &Candidate,
        local: [u8; 6],
        cursor: usize,
    ) -> Result<Self, BootError> {
        let Phase::Associated(keys) = phase else {
            return Err(BootError::Sae);
        };
        if !keys.can_start_lan() || peer.dtim.is_none() {
            return Err(BootError::Sae);
        }
        let clock = waiter.station_clock().ok_or(BootError::Sae)?;
        let mut seed = Zeroizing::new([0; 32]);
        if !waiter.fill_sae_random(&mut seed) {
            return Err(BootError::Sae);
        }
        Ok(Self {
            keys,
            peer: peer.clone(),
            local,
            cursor,
            clock,
            random: ChaCha20Rng::from_seed(*seed),
            internal: 0,
        })
    }

    pub(crate) fn port(&mut self) -> Option<&mut Port> {
        if !self.keys.state.ready() {
            return None;
        }
        self.keys.port.as_deref_mut()
    }

    pub(crate) fn can_send(&self, pending: u128, index: u8) -> bool {
        self.keys.state.ready() && (pending | self.internal) & (1u128 << index) == 0
    }

    pub(crate) fn reclaim(&mut self, index: u8) -> bool {
        let bit = 1u128 << index;
        let owned = self.internal & bit != 0;
        self.internal &= !bit;
        owned
    }

    pub(crate) fn leave(
        &mut self,
        nic: &Nic<'_>,
        queue: &mut Queue,
        pending: u128,
    ) -> Result<(u16, u8), BootError> {
        let frame = self
            .keys
            .pairwise
            .as_mut()
            .and_then(|k| k.leave(self.peer.bssid, self.local))
            .ok_or(BootError::Sae)?;
        let index = Replies {
            queue,
            nic,
            pending,
            internal: &mut self.internal,
            rate: self.peer.rates.initial_rate(),
        }
        .management(&frame)?;
        Ok((queue.id, index))
    }
}

impl Management {
    pub(super) fn handoff(
        &mut self,
        phase: Phase,
        request: &mut ScanRequest<'_>,
        ap: &Candidate,
        local: [u8; 6],
        cursor: usize,
    ) -> Result<Report, BootError> {
        if self.live.is_some() || self.link.is_some() || self.data.is_some() {
            return Err(BootError::ScanConfig);
        }
        let live = Box::new(Live::new(
            phase,
            request.waiter.as_mut(),
            ap,
            local,
            cursor,
        )?);
        let report = live.keys.report;
        self.rates = super::super::super::super::rate::Control::new(ap.rates);
        self.live = Some(live);
        Ok(report)
    }

    pub(in crate::gen3::boot) fn live_deadline(&self) -> Option<Duration> {
        self.live.as_ref()?.keys.query.deadline()
    }

    pub(in crate::gen3::boot) fn live_event(
        &mut self,
        nic: &Nic<'_>,
        input: Option<(u8, &[u8])>,
        spare: &mut Vec<u8>,
    ) -> Option<StationEvent> {
        let live = self.live.as_mut()?;
        let clock = live.clock;
        let data = match input {
            Some((MPDU, data)) => Some(data),
            None if live.keys.query.deadline().is_some_and(|d| d <= clock()) => None,
            _ => return None,
        };
        let mut tx = Replies {
            queue: &mut self.control,
            nic,
            pending: self.pending.slots(),
            internal: &mut live.internal,
            rate: live.peer.rates.initial_rate(),
        };
        let keys = &mut live.keys;
        let ap = &live.peer;
        let local = live.local;
        let result = if let Some(data) = data {
            keys.receive_live(data, ap, local, clock, &mut tx, spare)
        } else {
            keys.query
                .poll(clock(), |out| {
                    live.random.fill_bytes(out);
                    true
                })
                .and_then(|id| {
                    if let Some(id) = id {
                        let frame = keys
                            .pairwise
                            .as_mut()
                            .and_then(|key| key.query_frame(ap.bssid, local, false, id))
                            .ok_or(BootError::Sae)?;
                        tx.management(&frame)?;
                    }
                    Ok(None)
                })
        };
        Some(match result {
            Err(_) => {
                self.loss
                    .get_or_insert(crate::gen3::StationLoss::ManagementFailure);
                StationEvent::LinkLost
            }
            Ok(None) => StationEvent::Notification,
            Ok(Some(frame)) => {
                if let Some(data) = data {
                    self.update_signal(data);
                }
                self.stats.rx_frames = self.stats.rx_frames.saturating_add(1);
                StationEvent::Receive(frame)
            }
        })
    }

    pub(in crate::gen3::boot) fn retire_live(&mut self) {
        self.live = None;
    }
}

impl Keys {
    fn receive_live(
        &mut self,
        data: &[u8],
        ap: &Candidate,
        local: [u8; 6],
        clock: fn() -> Duration,
        tx: &mut Replies<'_, '_>,
        spare: &mut Vec<u8>,
    ) -> Result<Option<Vec<u8>>, BootError> {
        if self.disconnected(data, ap, local) {
            return Err(BootError::Sae);
        }
        if let Some(result) = self.handle_query(clock(), data, ap, local, |frame| {
            tx.management(frame).map(|_| ())
        }) {
            return result.map(|_| None);
        }
        let ms = || Ok(clock().as_millis() as u64);
        if let Some(key) = eapol_key(data, ap, local) {
            self.advance(Some(key), ms()?, |_| Err(BootError::Sae))?;
            if self.state.pending().is_some() {
                self.complete(ap, local, ms, |pdu| tx.m4(ap.bssid, local, pdu))?;
            }
            return Ok(None);
        }
        if !self.state.ready() {
            return Err(BootError::Sae);
        }
        let Some(frame) = self
            .port
            .as_mut()
            .ok_or(BootError::Sae)?
            .receive_session_reusing(data, spare)
        else {
            return Ok(None);
        };
        if frame.get(12..14) == Some(&[0x88, 0x8e]) {
            self.rekey(&frame, ms, |port, reply| tx.group_reply(port, reply))?;
            *spare = frame;
            spare.clear();
            return Ok(None);
        }
        Ok(Some(frame))
    }
}
