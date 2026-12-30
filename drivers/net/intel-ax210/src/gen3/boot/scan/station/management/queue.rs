//! TVQM queue ownership and TX_CMD v10 layout.
use core::sync::atomic::{Ordering, fence};

use dma_api::{ContiguousArray, DmaDirection};

use super::{BootError, COUNT, Nic};
use crate::gen3::{DeviceDma, PAGE, buffer};

pub(super) const HIGH_PRI: u8 = 1 << 2;

pub(super) const DATA_SLOT: usize = if cfg!(feature = "amsdu-tx") {
    PAGE
} else {
    2048
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tid {
    Management,
    BestEffort,
}

impl Tid {
    pub(super) fn qos(self) -> Option<u8> {
        match self {
            Self::Management => None,
            Self::BestEffort => Some(0),
        }
    }

    fn slot_size(self) -> usize {
        match self {
            Self::BestEffort => DATA_SLOT,
            Self::Management => 2048,
        }
    }

    pub(super) fn header(self) -> usize {
        if self == Self::BestEffort { 26 } else { 24 }
    }

    // Return transport block boundaries. The two pad bytes are DMA-only:
    // they must never enter the MPDU length, sequence space or CCMP input.
    fn prepare(self, packet: &mut [u8], length: usize) -> Result<(usize, usize), BootError> {
        let header = self.header();
        let end = 32 + header;
        let aggregate = self == Self::BestEffort && packet.get(56).is_some_and(|v| v & 0x80 != 0);
        let payload = if aggregate {
            end
        } else {
            end.next_multiple_of(4)
        };
        if length <= header
            || length
                > packet
                    .len()
                    .min(self.slot_size())
                    .saturating_sub(32 + payload - end)
        {
            return Err(BootError::ScanConfig);
        }
        let mut assist = (header as u32 / 2) << 8;
        if aggregate {
            assist |= 1 << 14; // TX_CMD_OFFLD_AMSDU excludes TX_CMD_OFFLD_PAD.
        } else if payload != end {
            packet.copy_within(end..32 + length, payload);
            packet[end..payload].fill(0);
            assist |= 1 << 13;
        }
        packet[4..6].copy_from_slice(&(length as u16).to_le_bytes());
        packet[6] = 3 | if self == Self::BestEffort {
            packet[6] & HIGH_PRI
        } else {
            HIGH_PRI
        };
        packet[8..12].copy_from_slice(&assist.to_le_bytes());
        Ok((payload, length - header))
    }
}

pub(super) struct Queue {
    ring: ContiguousArray<u8>,
    lengths: ContiguousArray<u8>,
    frames: ContiguousArray<u8>,
    pub(super) id: u16,
    producer: u16,
    submitted: usize,
    bootstrap_limit: usize,
    pub(super) tid: Tid,
}

impl Queue {
    pub(super) fn new(dma: &DeviceDma, tid: Tid) -> Result<Self, BootError> {
        Ok(Self {
            ring: buffer(dma, COUNT * 256, DmaDirection::ToDevice)?,
            lengths: buffer(dma, PAGE, DmaDirection::ToDevice)?,
            frames: buffer(dma, COUNT * tid.slot_size(), DmaDirection::Bidirectional)?,
            id: 0,
            producer: 0,
            submitted: 0,
            bootstrap_limit: 8,
            tid,
        })
    }

    pub(super) fn config(&self) -> [u8; 24] {
        let mut cfg = [0; 24];
        cfg[1] = self.tid.qos().unwrap_or(15);
        cfg[2] = 1;
        cfg[4] = (COUNT.ilog2() - 3) as u8;
        cfg[8..16].copy_from_slice(&self.lengths.dma_addr().as_u64().to_le_bytes());
        cfg[16..].copy_from_slice(&self.ring.dma_addr().as_u64().to_le_bytes());
        cfg
    }

    pub(super) fn bind(&mut self, data: &[u8], occupied: Option<u16>) -> Result<(), BootError> {
        (self.id, self.producer) = binding(data, occupied)?;
        Ok(())
    }

    pub(super) fn index(&self) -> u8 {
        (usize::from(self.producer) % COUNT) as u8
    }

    pub(super) fn submitted(&self) -> usize {
        self.submitted
    }

    pub(super) fn sequence(&self) -> [u8; 2] {
        ((self.submitted as u16) << 4).to_le_bytes()
    }

    #[cfg(any(feature = "sae-auth", test))]
    pub(super) fn begin_lan(&mut self) {
        // Only after the M4 acknowledgment. Keep every bootstrap descriptor
        // single-use and leave the producer and sequence numbers untouched.
        self.bootstrap_limit = (self.submitted + 8).min(16);
    }

    pub(super) fn submit(
        &mut self,
        nic: &Nic<'_>,
        packet: &mut [u8],
        length: usize,
        bootstrap: bool,
        rate: impl FnOnce(usize) -> u32,
    ) -> Result<(), BootError> {
        let index = usize::from(self.index());
        nic.check_radio()?;
        if bootstrap && self.submitted >= self.bootstrap_limit {
            return Err(BootError::ScanConfig);
        }
        let (payload, body) = self.tid.prepare(packet, length)?;
        let packet = &mut packet[..payload + body];
        let stride = self.tid.slot_size();
        let slot = index * stride;
        if self.submitted >= COUNT {
            self.frames.complete_for_cpu(slot..slot + stride);
            self.ring.complete_for_cpu(index * 256..(index + 1) * 256);
            self.lengths.complete_for_cpu(index * 2..index * 2 + 2);
        }
        self.submitted = self.submitted.wrapping_add(1);
        packet[0] = 0x1c;
        packet[2] = index as u8;
        packet[3] = (self.id & 31) as u8;
        packet[20..24].copy_from_slice(&rate(index).to_le_bytes());
        let length = length as u16;
        for (n, b) in packet.iter().copied().enumerate() {
            self.frames.set_cpu(slot + n, b);
        }
        self.frames.prepare_for_device(slot..slot + packet.len());
        let base = self.frames.dma_addr().as_u64() + slot as u64;
        let mut descriptor = [0u8; 32];
        descriptor[0] = 3;
        for (n, (offset, len)) in [
            (0, 20u16),
            (20, (payload - 20) as u16),
            (payload as u64, body as u16),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 2 + 10 * n;
            descriptor[at..at + 2].copy_from_slice(&len.to_le_bytes());
            descriptor[at + 2..at + 10].copy_from_slice(&(base + offset).to_le_bytes());
        }
        for (n, b) in descriptor.into_iter().enumerate() {
            self.ring.set_cpu(index * 256 + n, b);
        }
        self.ring.prepare_for_device(index * 256..(index + 1) * 256);
        for (n, b) in length.to_le_bytes().into_iter().enumerate() {
            self.lengths.set_cpu(index * 2 + n, b);
        }
        self.lengths.prepare_for_device(index * 2..index * 2 + 2);
        self.producer = self.producer.wrapping_add(1);
        fence(Ordering::SeqCst);
        nic.write(0x460, (u32::from(self.id) << 16) | u32::from(self.producer));
        Ok(())
    }
}

fn binding(data: &[u8], occupied: Option<u16>) -> Result<(u16, u16), BootError> {
    if data.len() != 8 {
        return Err(BootError::Queue(data.len() as u32));
    }
    let id = u16::from_le_bytes([data[0], data[1]]);
    let flags = u16::from_le_bytes([data[2], data[3]]);
    // API 72 returns bit 0 on successfully enabled queues. Keep rejecting
    // unknown bits and validate the assigned queue independently of flags.
    if !matches!(flags, 0 | 1) || !(1..512).contains(&id) || occupied == Some(id) {
        return Err(BootError::Queue((u32::from(flags) << 16) | u32::from(id)));
    }
    Ok((id, u16::from_le_bytes([data[4], data[5]])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tvqm_queues_have_distinct_ids_and_transport_padding_only_for_qos() {
        let reply = [1, 1, 0, 0, 127, 1, 0, 0];
        assert_eq!(binding(&reply, Some(1)).unwrap(), (257, 383));
        assert!(binding(&reply, Some(257)).is_err());
        let control = [1, 0, 1, 0, 0, 0, 0, 0];
        assert_eq!(binding(&control, None).unwrap(), (1, 0));
        assert!(binding(&control, Some(1)).is_err());
        let mut unknown = control;
        unknown[3] = 1;
        assert!(binding(&unknown, None).is_err());
        assert!(binding(&reply[..7], None).is_err());
        assert!(binding(&[0; 8], None).is_err());
        let mut aggregate = [0; 2048];
        aggregate[56] = 0x80;
        aggregate[58..61].copy_from_slice(&[1, 2, 3]);
        assert_eq!(
            Tid::BestEffort.prepare(&mut aggregate, 29).unwrap(),
            (58, 3)
        );
        assert_eq!(aggregate[8..12], 0x4d00u32.to_le_bytes());
        assert_eq!(aggregate[58..61], [1, 2, 3]);
        for (tid, payload, flags, assist) in [
            (Tid::Management, 56, 7, 0xc00u32),
            (Tid::BestEffort, 60, 3, 0x2d00u32),
        ] {
            let mut packet = [0; 2048];
            let start = 32 + tid.header();
            packet[start..start + 3].copy_from_slice(&[1, 2, 3]);
            let len = tid.header() + 3;
            assert_eq!(tid.prepare(&mut packet, len).unwrap(), (payload, 3));
            assert_eq!(&packet[4..6], &(len as u16).to_le_bytes());
            assert_eq!(packet[6], flags);
            assert_eq!(packet[8..12], assist.to_le_bytes());
            assert!(packet[start..payload].iter().all(|&v| v == 0));
            assert_eq!(packet[payload..payload + 3], [1, 2, 3]);
            let mut recovery = [0; 2048];
            recovery[6] = 4;
            tid.prepare(&mut recovery, len).unwrap();
            assert_eq!(recovery[6], 7);
        }
    }
}
