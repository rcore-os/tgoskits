//! Bounded CCMP-128 data path for a single station session.
//! Use RustCrypto for all encryption and tag verification.
use aes::Aes128;
use ccm::{
    AeadInOut, Ccm, KeyInit,
    aead::inout::InOutBuf,
    consts::{U8, U13},
};
use wifi_wpa2::HandshakeKeys;
use zeroize::Zeroizing;

use super::Tid;
use crate::gen3::alloc::vec::Vec;
mod amsdu;
#[cfg(any(feature = "sae-auth", test))]
mod management;
#[cfg(any(feature = "sae-auth", test))]
pub(super) use management::ManagementKey;

const SNAP: [u8; 6] = [0xaa, 0xaa, 3, 0, 0, 0];
type Cipher = Ccm<Aes128, U8, U13>;

pub(super) struct Port {
    pairwise: Zeroizing<[u8; 16]>,
    group: Option<(u8, Zeroizing<[u8; 16]>)>,
    local: [u8; 6],
    peer: [u8; 6],
    channel: u8,
    sent: u64,
    batch: Option<amsdu::Batch>,
    pub(super) aggregates: u64,
    pub(super) split_drops: u64,
    received: [[u64; 17]; 2],
}

impl Port {
    pub(super) fn new(keys: HandshakeKeys, local: [u8; 6], ap: &super::Candidate) -> Self {
        let mut port = Self::pairwise(&keys.temporal_key, local, ap);
        if let Ok(key) = keys.group_key.as_slice().try_into() {
            port.group = Some((keys.group_key_index, Zeroizing::new(key)));
        }
        port
    }

    pub(super) fn pairwise(key: &[u8; 16], local: [u8; 6], ap: &super::Candidate) -> Self {
        Self {
            pairwise: Zeroizing::new(*key),
            group: None,
            local,
            peer: ap.bssid,
            channel: ap.channel,
            sent: 0,
            batch: None,
            aggregates: 0,
            split_drops: 0,
            received: [[0; 17]; 2],
        }
    }

    #[cfg(any(feature = "sae-auth", test))]
    pub(super) fn install_group(&mut self, key: &wpa_core::InstallKey) -> Option<()> {
        // Only called for a fresh Install action from the association's
        // supplicant. A repeated message does not authorize an RSC reset.
        if key.kind != wpa_core::KeyType::Group
            || key.cipher != wpa_core::Cipher::Ccmp128
            || key.index > 3
            || key.rsc[6..] != [0; 2]
        {
            return None;
        }
        let material = Zeroizing::new(key.bytes().try_into().ok()?);
        self.received[1].fill(u64::from_le_bytes(key.rsc));
        self.group = Some((key.index, material));
        Some(())
    }

    pub(super) fn enable_amsdu(&mut self) {
        self.batch = Some(amsdu::Batch::default());
    }

    pub(super) fn pending(&self) -> bool {
        self.batch.as_ref().is_some_and(amsdu::Batch::pending)
    }

    pub(super) fn next_subframe(&mut self, spare: &mut Vec<u8>) -> Option<Vec<u8>> {
        self.batch.as_mut()?.pop(spare)?;
        Some(core::mem::take(spare))
    }

    pub(super) fn aggregatable(&self, frame: &[u8]) -> bool {
        (14..=1514).contains(&frame.len())
            && frame[6..12] == self.local
            && frame[0] & 1 == 0
            && frame[..6] != [0; 6]
            && frame[12..14] == [8, 0]
    }

    // The caller must reserve a new descriptor per packet. Never reuse a PN,
    // even if the subsequent submission fails.
    pub(super) fn protect(
        &mut self,
        frame: &[u8],
        second: Option<&[u8]>,
        output: &mut [u8],
        tid: Tid,
    ) -> Option<usize> {
        if frame.len() < 14
            || frame.len() > 1514
            || frame[6..12] != self.local
            || self.sent >= (1u64 << 48) - 1
        {
            return None;
        }
        // Replace the two Ethernet addresses with the MAC header, IV and
        // SNAP prefix. Leave space for the authentication tag at the end.
        let payload_len = if let Some(next) = second {
            if tid != Tid::BestEffort || !self.aggregatable(frame) || !self.aggregatable(next) {
                return None;
            }
            (frame.len() + 8).next_multiple_of(4) + next.len() + 8
        } else {
            SNAP.len() + (frame.len() - 12)
        };
        let len = tid.header() + 8 + payload_len + 8;
        let output = output.get_mut(..len)?;
        self.sent += 1;
        let (header, body) = output.split_at_mut(tid.header());
        header.fill(0);
        header[..2].copy_from_slice(&[8, 0x41]);
        if let Some(priority) = tid.qos() {
            header[0] |= 0x80;
            header[24] = priority;
        }
        header[4..10].copy_from_slice(&self.peer);
        header[10..16].copy_from_slice(&self.local);
        header[16..22].copy_from_slice(&frame[..6]);
        let pn = self.sent.to_le_bytes();
        body[..8].copy_from_slice(&[pn[0], pn[1], 0, 0x20, pn[2], pn[3], pn[4], pn[5]]);
        let (data, tag) = body.split_at_mut(body.len() - 8);
        let plain = &mut data[8..];
        if let Some(next) = second {
            header[16..22].copy_from_slice(&self.peer);
            header[24] |= 0x80;
            let (first, last) = plain.split_at_mut((frame.len() + 8).next_multiple_of(4));
            write_subframe(first, frame);
            write_subframe(last, next);
        } else {
            plain[..SNAP.len()].copy_from_slice(&SNAP);
            plain[SNAP.len()..].copy_from_slice(&frame[12..]);
        }
        let (aad, nonce) = metadata(header, self.sent, tid.qos());
        let cipher = Cipher::new((&*self.pairwise).into());
        let mic = cipher
            .encrypt_inout_detached(&nonce.into(), &aad[..tid.header() - 2], plain.into())
            .ok()?;
        tag.copy_from_slice(&mic);
        Some(len)
    }

    pub(super) fn receive(
        &mut self,
        data: &[u8],
        observer: Option<(crate::gen3::FrameObserver, u32)>,
    ) -> Option<Vec<u8>> {
        self.receive_reusing(data, observer, &mut Vec::new())
    }

    pub(super) fn receive_reusing(
        &mut self,
        data: &[u8],
        observer: Option<(crate::gen3::FrameObserver, u32)>,
        spare: &mut Vec<u8>,
    ) -> Option<Vec<u8>> {
        spare.clear();
        if self.receive_into(data, observer, spare, false).is_some() {
            Some(core::mem::take(spare))
        } else {
            spare.clear();
            None
        }
    }

    #[cfg(any(feature = "sae-auth", test))]
    pub(super) fn receive_session(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        self.receive_session_reusing(data, &mut Vec::new())
    }
    #[cfg(any(feature = "sae-auth", test))]
    pub(super) fn receive_session_reusing(
        &mut self,
        data: &[u8],
        spare: &mut Vec<u8>,
    ) -> Option<Vec<u8>> {
        spare.clear();
        if self.receive_into(data, None, spare, true).is_some() {
            Some(core::mem::take(spare))
        } else {
            spare.clear();
            None
        }
    }

    fn receive_into(
        &mut self,
        data: &[u8],
        observer: Option<(crate::gen3::FrameObserver, u32)>,
        eth: &mut Vec<u8>,
        allow_eapol: bool,
    ) -> Option<()> {
        let (desc, frame, pad) = super::super::super::rx_mpdu(data)?;
        if frame.len() < 26
            || desc[12] & 3 != 3
            || desc[42] != self.channel
            || frame[1] & 0xc7 != 0x42
            || frame[22] & 15 != 0
            || frame[10..16] != self.peer
        {
            return None;
        }
        // Hardware-split subframes have no independent CCMP tag. Match
        // only the outer QoS header for diagnostics, never for delivery.
        if desc[3] & 0x40 != 0 {
            if frame[0] == 0x88 && frame[4..10] == self.local {
                self.split_drops = self.split_drops.saturating_add(1);
            }
            return None;
        }
        if self.pending() || frame.len() < 48 + pad {
            return None;
        }
        let qos = match frame[0] {
            8 => None,
            0x88 => Some(frame[24] & 15),
            _ => return None,
        };
        let group = frame[4] & 1 != 0;
        let aggregate = qos.is_some() && frame[24] & 0x80 != 0;
        if aggregate && (group || self.batch.is_none() || frame[16..22] != self.peer) {
            return None;
        }
        if (!group && frame[4..10] != self.local) || (group && frame[4..10] != [0xff; 6]) {
            return None;
        }
        let header_len = if qos.is_some() { 26 } else { 24 };
        // On Gen3 the two padding bytes (if present) follow the IV.
        // With firmware decryption disabled padding can precede the IV.
        let offset = if pad > 0 && frame[header_len + 3] & 0x20 == 0 {
            header_len + pad
        } else {
            header_len
        };
        let iv = &frame[offset..offset + 8];
        let (kid, key) = if group {
            let (index, key) = self.group.as_ref()?;
            (*index, key)
        } else {
            (0, &self.pairwise)
        };
        if iv[2] != 0 || iv[3] != 0x20 | (kid << 6) {
            return None;
        }
        let pn = u64::from_le_bytes([iv[0], iv[1], iv[4], iv[5], iv[6], iv[7], 0, 0]);
        let last = &mut self.received[usize::from(group)][usize::from(qos.unwrap_or(16))];
        if pn <= *last {
            return None;
        }
        let cipher = Cipher::new((&**key).into());
        let (aad, nonce) = metadata(frame, pn, qos);
        let (encrypted, tag) = frame[header_len + 8 + pad..].split_last_chunk::<8>()?;
        let mut receive = |out: &mut [u8]| {
            cipher
                .decrypt_inout_detached(
                    &nonce.into(),
                    &aad[..if qos.is_some() { 24 } else { 22 }],
                    InOutBuf::new(encrypted, out).ok()?,
                    tag.into(),
                )
                .ok()?;
            *last = pn;
            Some(())
        };
        if aggregate {
            let batch = self.batch.as_mut()?;
            batch.load(encrypted.len(), self.local, receive)?;
            batch.pop(eth)?;
            self.aggregates = self.aggregates.saturating_add(1);
        } else {
            // Leave six bytes before SNAP so both addresses can replace the
            // prefix after verification, without moving the payload.
            let size = 6 + encrypted.len();
            eth.try_reserve_exact(size).ok()?;
            eth.resize(size, 0);
            receive(&mut eth[6..])?;
            let kind = eth.get(12..14)?;
            let control =
                allow_eapol && !group && frame[16..22] == self.peer && kind == [0x88, 0x8e];
            if eth.get(6..12)? != SNAP || !(control || matches!(kind, [8, 0] | [8, 6])) {
                return None;
            }
            eth[..6].copy_from_slice(&frame[4..10]);
            eth[6..12].copy_from_slice(&frame[16..22]);
        }
        // Only expose the original protected MPDU after all receive checks.
        if !group && let Some((observe, rx_chains)) = observer {
            let split = if offset == header_len {
                offset + 8
            } else {
                header_len
            };
            observe(
                &frame[..split],
                &frame[split + pad..],
                self.channel,
                super::super::super::signal_dbm(desc, rx_chains),
            );
        }
        Some(())
    }
}

// The declared length excludes the subframe header and any alignment bytes.
fn write_subframe(out: &mut [u8], frame: &[u8]) {
    out[..12].copy_from_slice(&frame[..12]);
    out[12..14].copy_from_slice(&((frame.len() - 6) as u16).to_be_bytes());
    out[14..20].copy_from_slice(&SNAP);
    out[20..frame.len() + 8].copy_from_slice(&frame[12..]);
    out[frame.len() + 8..].fill(0);
}

// IEEE 802.11 CCMP AAD excludes Duration and mutable sequence bits.
fn metadata(header: &[u8], pn: u64, qos: Option<u8>) -> ([u8; 24], [u8; 13]) {
    let mut aad = [0; 24];
    let management = header[0] & 0x0c == 0;
    aad[0] = if management {
        header[0]
    } else {
        header[0] & 0x8f
    };
    aad[1] = header[1] & 0xc7;
    aad[2..20].copy_from_slice(&header[4..22]);
    aad[20] = header[22] & 15;
    aad[22] = qos.unwrap_or(0);
    let mut nonce = [0; 13];
    nonce[0] = if management { 0x10 } else { aad[22] };
    nonce[1..7].copy_from_slice(&header[10..16]);
    nonce[7..].copy_from_slice(&pn.to_be_bytes()[2..]);
    (aad, nonce)
}

#[cfg(test)]
mod tests {
    use ccm::aead::{Aead, Payload};

    use super::*;
    use crate::gen3::alloc::vec;

    fn test_port() -> Port {
        let ap = super::super::Candidate {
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
        let keys = || HandshakeKeys {
            m4: vec![],
            temporal_key: [9; 16],
            group_key: vec![5; 16],
            group_key_index: 1,
        };
        Port::new(keys(), [4; 6], &ap)
    }

    #[test]
    fn accept_only_fresh_authenticated_frames_and_keep_tx_numbers_unique() {
        let mut port = test_port();
        let mut input = vec![0; 64 + 24 + 8];
        input[0] = 24 + 8 + 9 + 8;
        input[12] = 3;
        input[42] = 11;
        input[64..66].copy_from_slice(&[8, 0x42]);
        input[68..74].fill(4);
        input[74..80].fill(2);
        input[80..86].fill(6);
        input[88] = 1;
        input[91] = 0x20;
        let mut aad = [0; 22];
        aad[..2].copy_from_slice(&[8, 0x42]);
        aad[2..8].fill(4);
        aad[8..14].fill(2);
        aad[14..20].fill(6);
        let nonce = [0, 2, 2, 2, 2, 2, 2, 0, 0, 0, 0, 0, 1];
        let cipher = Cipher::new((&[9; 16]).into());
        let bytes = cipher
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: &[0xaa, 0xaa, 3, 0, 0, 0, 8, 6, 7],
                    aad: &aad,
                },
            )
            .unwrap();
        input.extend_from_slice(&bytes);
        fn reject_observation(_: &[u8], _: &[u8], _: u8, _: Option<i8>) {
            panic!("invalid or replayed packet reached observer");
        }
        // Rejected frames must not consume the queue's spare buffer or
        // expose the previous frame through its logical length.
        let mut spare = vec![0xa5; 2048];
        let storage = spare.as_ptr();
        input[96] ^= 1;
        assert!(
            port.receive_reusing(&input, Some((reject_observation, 3)), &mut spare)
                .is_none()
        );
        assert!(spare.is_empty());
        assert_eq!(spare.as_ptr(), storage);
        input[96] ^= 1;
        // Firmware may pad on either side of the IV. The observer must
        // receive exactly the same protected MPDU in both layouts.
        use core::sync::atomic::{AtomicUsize, Ordering};
        static OBSERVED: AtomicUsize = AtomicUsize::new(0);
        fn observe(first: &[u8], second: &[u8], channel: u8, dbm: Option<i8>) {
            assert_eq!((channel, dbm), (11, Some(-59)));
            let packet = [first, second].concat();
            assert_eq!(packet.len(), 49);
            assert_eq!(&packet[24..32], &[1, 0, 0, 0x20, 0, 0, 0, 0]);
            OBSERVED.fetch_add(1, Ordering::Relaxed);
        }
        input[40..42].copy_from_slice(&[59, 47]);
        input[0] += 2;
        input[3] = 0x20;
        input.splice(88..88, [0, 0]);
        let mut frame = port
            .receive_reusing(&input, Some((observe, 1)), &mut spare)
            .unwrap();
        assert_eq!(frame.as_ptr(), storage);
        assert_eq!(spare.capacity(), 0);
        assert_eq!(&frame[..6], &[4; 6]);
        assert_eq!(&frame[6..12], &[6; 6]);
        assert_eq!(&frame[12..], &[8, 6, 7]);
        assert!(
            port.receive(&input, Some((reject_observation, 3)))
                .is_none()
        );
        input[88..98].rotate_left(2);
        let mut other = test_port();
        assert_eq!(
            other.receive(&input, Some((observe, 1))),
            Some(frame.clone())
        );
        assert_eq!(OBSERVED.load(Ordering::Relaxed), 2);
        frame[..6].fill(6);
        frame[6..12].fill(4);
        // Compare the staged frame with the allocating RustCrypto API.
        for (n, size, tid) in [
            (1u8, 15, Tid::Management),
            (2, 1514, Tid::Management),
            (3, 1514, Tid::BestEffort),
        ] {
            let mut out = [0x55; 1551];
            let header_len = tid.header();
            frame.resize(size, 0xa5);
            let len = size + 10 + header_len;
            assert_eq!(port.protect(&frame, None, &mut out[..len - 1], tid), None);
            assert_eq!(port.protect(&frame, None, &mut out, tid), Some(len));
            assert_eq!(out[len], 0x55);
            assert_eq!(
                &out[header_len..header_len + 8],
                &[n, 0, 0, 0x20, 0, 0, 0, 0]
            );
            let mut expected_header = [0; 26];
            expected_header[..2].copy_from_slice(&[8, 0x41]);
            expected_header[4..10].fill(2);
            expected_header[10..16].fill(4);
            expected_header[16..22].fill(6);
            if tid == Tid::BestEffort {
                expected_header[0] = 0x88;
                assert_eq!(header_len, 26);
            }
            assert_eq!(out[..header_len], expected_header[..header_len]);
            let (aad, nonce) = metadata(&expected_header, n.into(), tid.qos());
            let plain = [&[0xaa, 0xaa, 3, 0, 0, 0][..], &frame[12..]].concat();
            let expected = cipher
                .encrypt(
                    &nonce.into(),
                    Payload {
                        msg: &plain,
                        aad: &aad[..header_len - 2],
                    },
                )
                .unwrap();
            assert_eq!(&out[header_len + 8..len], expected);
        }
    }

    #[test]
    fn paired_tx_protects_both_subframes_with_one_packet_number() {
        let mut port = test_port();
        let mut first = vec![0x11; 1514];
        first[..6].fill(6);
        first[6..12].fill(4);
        first[12..14].copy_from_slice(&[8, 0]);
        let mut second = first.clone();
        second[14..].fill(0x22);
        let mut packet = [0x55; 4096];
        assert!(
            port.protect(&first, Some(&second), &mut packet, Tid::Management)
                .is_none()
        );
        second[0] |= 1;
        assert!(
            port.protect(&first, Some(&second), &mut packet, Tid::BestEffort)
                .is_none()
        );
        second[0] &= !1;
        assert!(
            port.protect(&first, Some(&second), &mut packet[..3087], Tid::BestEffort)
                .is_none()
        );
        let len = port
            .protect(&first, Some(&second), &mut packet, Tid::BestEffort)
            .unwrap();
        assert_eq!(len, 3088);
        assert_eq!(packet[16..22], [2; 6]);
        assert_eq!(packet[24..26], [0x80, 0]);
        assert_eq!(packet[26..34], [1, 0, 0, 0x20, 0, 0, 0, 0]);
        let subframe = |frame: &[u8]| [&frame[..12], &[5, 228], &SNAP, &frame[12..]].concat();
        let plain = [subframe(&first), vec![0, 0], subframe(&second)].concat();
        let mut aad = [0; 24];
        aad[..2].copy_from_slice(&[0x88, 0x41]);
        aad[2..8].fill(2);
        aad[8..14].fill(4);
        aad[14..20].fill(2);
        let nonce = [0, 4, 4, 4, 4, 4, 4, 0, 0, 0, 0, 0, 1];
        let expected = Cipher::new((&[9; 16]).into())
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: &plain,
                    aad: &aad,
                },
            )
            .unwrap();
        assert_eq!(&packet[34..len], expected);
        assert_eq!(packet[len], 0x55);
        port.protect(&first, None, &mut packet, Tid::BestEffort)
            .unwrap();
        assert_eq!(packet[26], 2);
    }

    #[test]
    fn authenticated_aggregate_is_atomic_ordered_and_not_replayed() {
        fn packet(plain: &[u8], pn: u8) -> Vec<u8> {
            let mut input = vec![0; 64 + 26 + 8];
            input[..2].copy_from_slice(&((26 + 8 + plain.len() + 8) as u16).to_le_bytes());
            input[12] = 3;
            input[42] = 11;
            input[64..66].copy_from_slice(&[0x88, 0x42]);
            input[68..74].fill(4);
            input[74..86].fill(2);
            input[88] = 0x80;
            input[90] = pn;
            input[93] = 0x20;
            let mut aad = [0; 24];
            aad[..2].copy_from_slice(&[0x88, 0x42]);
            aad[2..8].fill(4);
            aad[8..20].fill(2);
            let nonce = [0, 2, 2, 2, 2, 2, 2, 0, 0, 0, 0, 0, pn];
            let cipher = Cipher::new((&[9; 16]).into());
            input.extend(
                cipher
                    .encrypt(
                        &nonce.into(),
                        Payload {
                            msg: plain,
                            aad: &aad,
                        },
                    )
                    .unwrap(),
            );
            input
        }
        let first = [&[4; 6][..], &[6; 6], &[0, 9], &SNAP, &[8, 0, 7]].concat();
        let second = [&[4; 6][..], &[8; 6], &[0, 10], &SNAP, &[8, 6, 3, 5]].concat();
        let plain = [first.as_slice(), &[0], &second].concat();
        let mut port = test_port();
        let input = packet(&plain, 1);
        assert!(port.receive(&input, None).is_none());
        port.enable_amsdu();
        let mut split = input.clone();
        split[3] = 0x40;
        for offset in [12, 42, 64, 68, 74] {
            split[offset] ^= 1;
            assert!(port.receive(&split, None).is_none());
            split[offset] ^= 1;
        }
        let mut short = split.clone();
        short[..2].copy_from_slice(&25u16.to_le_bytes());
        assert!(port.receive(&short, None).is_none());
        assert_eq!(port.split_drops, 0);
        for expected in 1..=2 {
            assert!(port.receive(&split, None).is_none());
            assert_eq!(port.split_drops, expected);
        }
        assert_eq!(port.aggregates, 0);
        let mut bad_tag = input.clone();
        *bad_tag.last_mut().unwrap() ^= 1;
        assert!(port.receive(&bad_tag, None).is_none());
        assert!(!port.pending());
        // One Ethernet buffer can hold either subframe, not the whole batch.
        let mut output = Vec::with_capacity(16);
        let capacity = output.capacity();
        let mut spare = port.receive_reusing(&input, None, &mut output).unwrap();
        assert_eq!(spare, [&first[..12], &first[20..]].concat());
        assert_eq!(spare.capacity(), capacity);
        assert!(port.pending());
        assert_eq!(port.aggregates, 1);
        assert!(port.receive(&packet(&plain, 2), None).is_none());
        let second_frame = port.next_subframe(&mut spare).unwrap();
        assert_eq!(second_frame, [&second[..12], &second[20..]].concat());
        assert_eq!(second_frame.capacity(), capacity);
        assert!(!port.pending());
        assert!(port.receive(&input, None).is_none());
        let mut foreign = plain.clone();
        foreign[24] ^= 2;
        for (index, invalid) in [&plain[..plain.len() - 1], &foreign, &plain[..24]]
            .into_iter()
            .enumerate()
        {
            assert!(
                port.receive(&packet(invalid, index as u8 + 2), None)
                    .is_none()
            );
            assert!(!port.pending());
        }
    }
}
