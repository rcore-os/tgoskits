//! One bounded SAE exchange on the existing management queue. No open-system
//! authentication or data-port activation occurs in this mode.

pub(super) mod join;

use core::time::Duration;

use wpa_core::{
    AuthFrameRx, AuthFrameTx, EntropyError, Sae, SaeStatus, SaeTimeout, SaeTimeoutKind, SaeUpdates,
};

use super::{
    AUTH, BootError, Candidate, ERRORS, INT, MPDU, Nic, Prepared, ScanRequest, TxResponse,
};
use crate::gen3::{ScanWait, alloc::boxed::Box};

// A local scheduling choice. The firmware reserves 2929 TUs (nearly 3 s).
const RETRY: Duration = Duration::from_millis(500);
const LIMIT: Duration = Duration::from_millis(2800);

struct Exchange {
    timer: Option<(SaeTimeout, Duration)>,
    core: Box<Sae>,
    local: [u8; 6],
    peer: [u8; 6],
    channel: u8,
    confirm: Option<u8>,
    acknowledged: bool,
    accepted: bool,
}

impl Exchange {
    fn new(
        ap: &Candidate,
        local: [u8; 6],
        ssid: &[u8],
        waiter: &mut dyn ScanWait,
    ) -> Result<Self, BootError> {
        let security = ap.security.as_ref().ok_or(BootError::Sae)?;
        let mut password = zeroize::Zeroizing::new([0u8; 63]);
        let len = waiter
            .take_sae_password(ssid, &mut password)
            .ok_or(BootError::Sae)?;
        let secret = password.get(..len).ok_or(BootError::Sae)?;
        let mut rng = |out: &mut [u8; 32]| {
            waiter
                .fill_sae_random(out)
                .then_some(())
                .ok_or(EntropyError)
        };
        let core = Sae::new(
            local,
            ap.bssid,
            ssid,
            secret,
            &security.rsn,
            security.extension.as_deref(),
            &mut rng,
        )
        .map_err(|_| BootError::Sae)?;
        Ok(Self {
            timer: None,
            core: Box::new(core),
            local,
            peer: ap.bssid,
            channel: ap.channel,
            confirm: None,
            acknowledged: false,
            accepted: false,
        })
    }

    fn receive(&mut self, data: &[u8]) -> Option<SaeUpdates> {
        let (desc, frame, pad) = super::super::super::rx_mpdu(data)?;
        if self.accepted
            || frame.len() < 30 + pad
            || desc[12] & 3 != 3
            || desc[42] != self.channel
            || frame[0] != AUTH
            || frame[1] & !0x38 != 0
            || frame[22] & 15 != 0
            || frame[4..10] != self.local
            || frame[10..16] != self.peer
            || frame[16..22] != self.peer
        {
            return None;
        }
        let fields = &frame[24 + pad..];
        if fields[..2] != [3, 0] {
            return None;
        }
        let auth = AuthFrameRx {
            seq: u16::from_le_bytes([fields[2], fields[3]]),
            status_code: u16::from_le_bytes([fields[4], fields[5]]),
            body: &fields[6..],
        };
        Some(self.core.handle_frame(self.peer, auth))
    }

    fn apply(
        &mut self,
        updates: SaeUpdates,
        now: Duration,
        mut send: impl FnMut(&AuthFrameTx) -> Result<u8, BootError>,
    ) -> Result<(), BootError> {
        if matches!(updates.status, SaeStatus::Rejected(_)) {
            return Err(BootError::Sae);
        }
        for frame in updates.frames() {
            let index = send(frame)?;
            if frame.seq == 2 {
                self.confirm = Some(index);
                self.acknowledged = false;
            }
        }
        self.accepted = updates.status == SaeStatus::Accepted;
        // A duplicate update must not postpone an existing retry. No key
        // lifetime timer survives this authentication-only transaction.
        let retry = updates
            .timeout
            .filter(|token| !self.accepted && token.kind() == SaeTimeoutKind::Retransmission);
        if self.timer.map(|(token, _)| token) != retry {
            self.timer = retry.map(|token| (token, now.saturating_add(RETRY)));
        }
        Ok(())
    }

    fn retry_due(&mut self, now: Duration) -> Option<SaeUpdates> {
        let (token, _) = self.timer.filter(|(_, due)| now >= *due)?;
        self.timer = None;
        Some(self.core.handle_timeout(token))
    }

    fn completion(&mut self, index: u8, status: u8) -> Result<(), BootError> {
        if !matches!(status, 1 | 2) {
            return Err(BootError::Sae);
        }
        if self.confirm == Some(index) && status == 1 {
            self.acknowledged = true;
        }
        Ok(())
    }

    fn finish(&mut self) -> Option<wpa_core::Association> {
        if self.accepted && self.acknowledged {
            self.core.take_association()
        } else {
            None
        }
    }
}

fn encode(
    frame: &AuthFrameTx,
    local: [u8; 6],
    peer: [u8; 6],
    sequence: [u8; 2],
    packet: &mut [u8; 2048],
) -> Result<usize, BootError> {
    let len = 30 + frame.body().len();
    let out = packet.get_mut(32..32 + len).ok_or(BootError::Sae)?;
    out[0] = AUTH;
    out[4..10].copy_from_slice(&peer);
    out[10..16].copy_from_slice(&local);
    out[16..22].copy_from_slice(&peer);
    out[22..24].copy_from_slice(&sequence);
    out[24..26].copy_from_slice(&3u16.to_le_bytes());
    out[26..28].copy_from_slice(&frame.seq.to_le_bytes());
    out[28..30].copy_from_slice(&frame.status_code.to_le_bytes());
    out[30..].copy_from_slice(frame.body());
    Ok(len)
}

impl Prepared {
    pub(in crate::gen3::boot::scan) async fn authenticate_sae(
        &mut self,
        nic: &Nic<'_>,
        cursor: &mut usize,
        request: &mut ScanRequest<'_>,
        ap: &mut Candidate,
        local: [u8; 6],
    ) -> Result<Option<join::Report>, BootError> {
        // Do password processing before the short firmware channel reservation.
        let mut exchange = Exchange::new(ap, local, request.ssid, request.waiter.as_mut())?;
        let now = |waiter: &dyn ScanWait| waiter.sae_now().ok_or(BootError::Sae);
        let end = now(request.waiter.as_ref())?.saturating_add(LIMIT);
        self.reserve_channel(nic, cursor, request).await?;
        let start = now(request.waiter.as_ref())?;
        if start >= end {
            return Err(BootError::Sae);
        }
        let tx = &mut self
            .management
            .as_mut()
            .ok_or(BootError::ScanConfig)?
            .control;
        let queue = tx.id;
        let mut send = |frame: &AuthFrameTx| {
            let mut packet = [0u8; 2048];
            let index = tx.index();
            let len = encode(frame, local, ap.bssid, tx.sequence(), &mut packet)?;
            tx.submit(nic, &mut packet, len, true, |_| ap.rates.initial_rate())?;
            Ok(index)
        };
        let first = exchange.core.initiate_sae();
        exchange.apply(first, start, &mut send)?;
        for _ in 0..self.rings.receive.len() {
            let deadline = exchange.timer.map_or(end, |(_, due)| due.min(end));
            if !core::future::poll_fn(|_| request.waiter.poll_sae_until(&request.irq, deadline))
                .await
            {
                return Err(BootError::Sae);
            }
            let wake = now(request.waiter.as_ref())?;
            if wake >= end {
                return Err(BootError::Sae);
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
            while *cursor < head {
                let index = *cursor;
                *cursor += 1;
                self.rings.packet(index, |group, cmd, seq, data| {
                    if group > 1 {
                        return None;
                    }
                    match cmd {
                        0x1c => {
                            let reply = TxResponse::single(queue, seq, data)?;
                            Some(exchange.completion(reply.index, reply.status))
                        }
                        MPDU => {
                            let updates = exchange.receive(data)?;
                            Some(exchange.apply(updates, wake, &mut send))
                        }
                        _ => None,
                    }
                })?;
                if let Some(association) = exchange.finish() {
                    if request.mode == crate::gen3::ScanMode::Sae {
                        return Ok(None);
                    }
                    drop(exchange);
                    return self
                        .sae_associate(
                            nic,
                            cursor,
                            request,
                            ap,
                            join::Target {
                                association,
                                local,
                                end,
                            },
                        )
                        .await
                        .map(Some);
                }
            }
            // Drain RX first so that a response arriving at the deadline
            // can replace the timer before a retransmission is considered.
            let current = now(request.waiter.as_ref())?;
            if current >= end {
                return Err(BootError::Sae);
            }
            if let Some(updates) = exchange.retry_due(current) {
                exchange.apply(updates, current, &mut send)?;
            }
        }
        Err(BootError::Sae)
    }
}

#[cfg(test)]
mod tests {
    use core::task::Poll;

    use wpa_core::{Mode, PweMethod};

    use super::*;
    use crate::gen3::{ScanInterrupt, ScanMode, Vec, alloc::vec};

    const LOCAL: [u8; 6] = [2; 6];
    const AP: [u8; 6] = [4; 6];
    const SSID: &[u8] = b"lab";
    const PASSWORD: &[u8] = b"local-test-only";

    struct Inputs(Option<u8>);

    impl ScanWait for Inputs {
        fn poll_wait(&mut self, _: &ScanInterrupt) -> Poll<bool> {
            unreachable!()
        }
        fn take_sae_password(&mut self, ssid: &[u8], output: &mut [u8; 63]) -> Option<usize> {
            assert_eq!(ssid, SSID);
            output[..PASSWORD.len()].copy_from_slice(PASSWORD);
            Some(PASSWORD.len())
        }
        fn fill_sae_random(&mut self, bytes: &mut [u8; 32]) -> bool {
            let Some(next) = self.0.as_mut() else {
                return false;
            };
            *next += 1;
            bytes.fill(*next);
            true
        }
    }

    fn peer_packet(frame: &AuthFrameTx, padding: usize) -> Vec<u8> {
        let len = 30 + frame.body().len();
        let mut data = vec![0u8; 64 + len + padding];
        data[..2].copy_from_slice(&((len + padding) as u16).to_le_bytes());
        data[3] = if padding == 2 { 0x20 } else { 0 };
        data[12] = 3;
        data[42] = 11;
        data[64] = 0xb0;
        data[68..74].copy_from_slice(&LOCAL);
        data[74..80].copy_from_slice(&AP);
        data[80..86].copy_from_slice(&AP);
        let body = &mut data[88 + padding..];
        body[..2].copy_from_slice(&[3, 0]);
        body[2..4].copy_from_slice(&frame.seq.to_le_bytes());
        body[4..6].copy_from_slice(&frame.status_code.to_le_bytes());
        body[6..].copy_from_slice(frame.body());
        data
    }

    fn deliver(peer: &mut Sae, frame: &AuthFrameTx) -> SaeUpdates {
        let mut packet = [0; 2048];
        let len = encode(frame, LOCAL, AP, [16, 0], &mut packet).unwrap();
        let mac = &packet[32..32 + len];
        assert_eq!(mac[0], 0xb0);
        assert_eq!(&mac[4..10], &AP);
        assert_eq!(&mac[10..16], &LOCAL);
        assert_eq!(&mac[16..22], &AP);
        assert_eq!(&mac[22..26], &[16, 0, 3, 0]);
        peer.handle_frame(
            LOCAL,
            AuthFrameRx {
                seq: u16::from_le_bytes([mac[26], mac[27]]),
                status_code: u16::from_le_bytes([mac[28], mac[29]]),
                body: &mac[30..],
            },
        )
    }

    #[test]
    fn peer_confirmation_and_matching_tx_completion_are_both_required() {
        for (method, ack_first) in [(PweMethod::Loop, false), (PweMethod::Direct, true)] {
            let mode = Mode::Wpa3(method);
            let mut beacon = vec![0; 36];
            beacon[10..16].copy_from_slice(&AP);
            beacon[16..22].copy_from_slice(&AP);
            beacon[32] = 100;
            beacon[34] = 0x11;
            beacon.extend_from_slice(&[0, 3, b'l', b'a', b'b']);
            beacon.extend_from_slice(mode.station_ies());
            let ap = Candidate::parse(&beacon, 0, SSID, 11).unwrap();
            assert!(ap.joinable_for(ScanMode::Sae));
            assert!(!ap.joinable_for(ScanMode::Station));
            assert!(Exchange::new(&ap, LOCAL, SSID, &mut Inputs(None)).is_err());
            let mut exchange = Exchange::new(&ap, LOCAL, SSID, &mut Inputs(Some(1))).unwrap();
            let mut entropy = Inputs(Some(10));
            let mut peer = Sae::new(
                AP,
                LOCAL,
                SSID,
                PASSWORD,
                mode.station_ie(),
                mode.station_ies()
                    .get(22..)
                    .filter(|bytes| !bytes.is_empty()),
                &mut |out: &mut [u8; 32]| {
                    entropy
                        .fill_sae_random(out)
                        .then_some(())
                        .ok_or(EntropyError)
                },
            )
            .unwrap();
            let peer_commit = peer.initiate_sae();
            let commit = exchange.core.initiate_sae();
            // Lose the first commit. Unrelated wakes cannot renew the timer.
            exchange.apply(commit, Duration::ZERO, |_| Ok(0)).unwrap();
            let same_timer = exchange.core.initiate_sae();
            exchange
                .apply(same_timer, RETRY / 2, |_| panic!("duplicate commit"))
                .unwrap();
            assert!(exchange.retry_due(RETRY / 2).is_none());
            let retransmit = exchange.retry_due(RETRY).unwrap();
            assert!(exchange.retry_due(RETRY).is_none());
            let mut reply = None;
            exchange
                .apply(retransmit, RETRY, |frame| {
                    reply = Some(deliver(&mut peer, frame));
                    Ok(1)
                })
                .unwrap();
            let reply = reply.unwrap();
            let mut input = peer_packet(&peer_commit.frames()[0], 2);
            for at in [12, 42, 68, 74, 80, 90] {
                input[at] ^= 1;
                assert!(exchange.receive(&input).is_none());
                input[at] ^= 1;
            }
            let confirm = exchange.receive(&input).unwrap();
            exchange
                .apply(confirm, RETRY, |frame| {
                    assert_eq!(deliver(&mut peer, frame).status, SaeStatus::Accepted);
                    Ok(2)
                })
                .unwrap();
            exchange.completion(1, 1).unwrap();
            if ack_first {
                exchange.completion(2, 1).unwrap();
            }
            assert!(exchange.finish().is_none());
            let accepted = exchange
                .receive(&peer_packet(&reply.frames()[0], 0))
                .unwrap();
            exchange
                .apply(accepted, RETRY, |_| panic!("unexpected transmission"))
                .unwrap();
            if !ack_first {
                assert!(exchange.finish().is_none());
                exchange.completion(2, 1).unwrap();
            }
            assert!(exchange.retry_due(LIMIT).is_none());
            let association = exchange.finish().unwrap();
            assert_eq!(association.station_ies(), mode.station_ies());
            assert!(exchange.finish().is_none());
        }
    }
}
