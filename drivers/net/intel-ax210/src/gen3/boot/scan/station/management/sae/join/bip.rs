//! Receive-only BIP-CMAC-128 for the selected AP's broadcast departures.

use aes::Aes128;
use cmac::{Cmac, KeyInit, Mac};
use zeroize::Zeroizing;

pub(super) struct GroupKey {
    key: Zeroizing<[u8; 16]>,
    slot: u16,
    last: u64,
}

fn ipn(bytes: [u8; 6]) -> u64 {
    let mut n = [0; 8];
    n[..6].copy_from_slice(&bytes);
    u64::from_le_bytes(n)
}

impl From<&wpa_core::Igtk> for GroupKey {
    fn from(key: &wpa_core::Igtk) -> Self {
        Self {
            key: Zeroizing::new(*key.bytes()),
            slot: key.key_id,
            last: ipn(key.ipn),
        }
    }
}

impl GroupKey {
    // The caller validates the BSSID, transmitter, subtype and channel and
    // removes firmware padding. BIP authenticates everything after the header.
    pub(super) fn verify_departure(&mut self, header: &[u8; 24], body: &[u8]) -> bool {
        const MMIE_LEN: usize = 18;
        if header[4..10] != [0xff; 6] || body.len() < 2 + MMIE_LEN {
            return false;
        }
        let mmie = &body[body.len() - MMIE_LEN..];
        if mmie[..2] != [76, 16] || mmie[2..4] != self.slot.to_le_bytes() {
            return false;
        }
        let mut number = [0; 6];
        number.copy_from_slice(&mmie[4..10]);
        let next = ipn(number);
        if next <= self.last {
            return false;
        }
        let (message, tag) = body.split_at(body.len() - 8);
        let mut mac = Cmac::<Aes128>::new((&*self.key).into());
        // Mask Retry, Power Management and More Data in the frame control.
        mac.update(&[header[0], header[1] & !0x38]);
        mac.update(&header[4..22]);
        mac.update(message);
        mac.update(&[0; 8]);
        if mac.verify_truncated_left(tag).is_err() {
            return false;
        }
        self.last = next;
        true
    }
}
