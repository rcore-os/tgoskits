//! CCMP state for robust unicast management frames only.

use wpa_core::{InstallKey, KeyType};
use zeroize::{Zeroize, Zeroizing};

use super::{AeadInOut, Cipher, InOutBuf, KeyInit, Vec, metadata};

pub(in super::super) struct ManagementKey {
    key: Zeroizing<[u8; 16]>,
    last: u64,
    sent: u64,
}

impl TryFrom<&InstallKey> for ManagementKey {
    type Error = ();

    fn try_from(key: &InstallKey) -> Result<Self, Self::Error> {
        if key.kind != KeyType::Pairwise
            || key.cipher != wpa_core::Cipher::Ccmp128
            || key.index != 0
            || key.rsc != [0; 8]
        {
            return Err(());
        }
        Ok(Self {
            key: Zeroizing::new(key.bytes().try_into().map_err(|_| ())?),
            last: 0,
            sent: 0,
        })
    }
}

impl ManagementKey {
    // Caller checks protected bit, channel, subtype, fragmentation and addresses.
    pub(in super::super) fn receive<T>(
        &mut self,
        header: &[u8; 24],
        body: &[u8],
        pad: usize,
        accept: impl FnOnce(&[u8]) -> T,
    ) -> Option<T> {
        // The IV can precede or follow Gen3 padding. PN1 can equal 0x20, so
        // checking the ExtIV bit alone cannot disambiguate the two layouts.
        let (encrypted, tag) = body
            .get(8 + pad..)
            .and_then(|data| data.split_last_chunk::<8>())?;
        if !(2..=2304).contains(&encrypted.len()) {
            return None;
        }
        let mut small = [0; 4];
        let mut extra = Vec::new();
        let plain = if encrypted.len() <= small.len() {
            &mut small[..encrypted.len()]
        } else {
            extra.try_reserve_exact(encrypted.len()).ok()?;
            extra.resize(encrypted.len(), 0);
            &mut extra[..]
        };
        let verified = (0..=pad).step_by(2).any(|offset| {
            let iv = &body[offset..offset + 8];
            if iv[2..4] != [0, 0x20] {
                return false;
            }
            let pn = u64::from_le_bytes([iv[0], iv[1], iv[4], iv[5], iv[6], iv[7], 0, 0]);
            if pn <= self.last {
                return false;
            }
            let (aad, nonce) = metadata(header, pn, None);
            let Ok(buffer) = InOutBuf::new(encrypted, &mut *plain) else {
                return false;
            };
            if Cipher::new((&*self.key).into())
                .decrypt_inout_detached(&nonce.into(), &aad[..22], buffer, tag.into())
                .is_err()
            {
                return false;
            }
            self.last = pn;
            true
        });
        let result = verified.then(|| accept(plain));
        plain.zeroize();
        result
    }

    pub(in super::super) fn query_frame(
        &mut self,
        peer: [u8; 6],
        local: [u8; 6],
        response: bool,
        transaction: [u8; 2],
    ) -> Option<[u8; 44]> {
        let mut frame = [0; 44];
        frame[0] = 0xd0;
        frame[32..36].copy_from_slice(&[8, u8::from(response), transaction[0], transaction[1]]);
        self.seal(peer, local, &mut frame)?;
        Some(frame)
    }

    pub(in super::super) fn leave(&mut self, peer: [u8; 6], local: [u8; 6]) -> Option<[u8; 42]> {
        let mut frame = [0; 42];
        frame[0] = 0xa0;
        frame[32..34].copy_from_slice(&8u16.to_le_bytes());
        self.seal(peer, local, &mut frame)?;
        Some(frame)
    }

    fn seal(&mut self, peer: [u8; 6], local: [u8; 6], frame: &mut [u8]) -> Option<()> {
        if self.sent >= (1 << 48) - 1 {
            return None;
        }
        // Consume the PN before encryption, even if queue submission fails.
        self.sent += 1;
        frame[1] = 0x40;
        frame[4..10].copy_from_slice(&peer);
        frame[10..16].copy_from_slice(&local);
        frame[16..22].copy_from_slice(&peer);
        let pn = self.sent.to_le_bytes();
        frame[24..32].copy_from_slice(&[pn[0], pn[1], 0, 0x20, pn[2], pn[3], pn[4], pn[5]]);
        let (aad, nonce) = metadata(frame, self.sent, None);
        let end = frame.len() - 8;
        let tag = Cipher::new((&*self.key).into())
            .encrypt_inout_detached(&nonce.into(), &aad[..22], (&mut frame[32..end]).into())
            .ok()?;
        frame[end..].copy_from_slice(&tag);
        Some(())
    }
}
