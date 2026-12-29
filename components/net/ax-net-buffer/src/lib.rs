//! Immutable packet segments and incremental Internet checksums.
#![no_std]

extern crate alloc;

use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;

/// A packet retains its backing storage across clones, slices and retransmits.
#[derive(Clone, Debug, Default)]
pub struct Packet {
    segments: Vec<Segment>,
    len: usize,
}

#[derive(Clone, Debug)]
struct Segment {
    storage: Arc<[u8]>,
    range: Range<usize>,
}

impl Packet {
    /// Appends a shared range without copying the payload.
    pub fn append(&mut self, storage: Arc<[u8]>, range: Range<usize>) -> Option<()> {
        let len = storage.get(range.clone())?.len();
        if len != 0 {
            self.len = self.len.checked_add(len)?;
            self.segments.push(Segment { storage, range });
        }
        Some(())
    }

    /// Returns a shared sub-packet, rejecting inverted and out-of-bounds ranges.
    pub fn slice(&self, range: Range<usize>) -> Option<Self> {
        if range.start > range.end || range.end > self.len {
            return None;
        }
        let mut packet = Self::default();
        let mut offset = 0;
        for segment in &self.segments {
            let end = offset + segment.range.len();
            if range.start < end && range.end > offset {
                let start = range.start.saturating_sub(offset);
                let stop = range.end.min(end) - offset;
                packet.append(
                    segment.storage.clone(),
                    segment.range.start + start..segment.range.start + stop,
                )?;
            }
            offset = end;
            if offset >= range.end {
                break;
            }
        }
        Some(packet)
    }

    /// Returns the payload in wire order.
    pub fn chunks(&self) -> impl Iterator<Item = &[u8]> {
        self.segments
            .iter()
            .map(|segment| &segment.storage[segment.range.clone()])
    }

    /// Number of payload bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the packet contains any data.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// RFC 1071 checksum. The odd trailing byte belongs to the next word even
/// when that word straddles a DMA descriptor or a scatter/gather boundary.
#[derive(Default, Clone, Copy)]
pub struct Checksum {
    sum: u32,
    high: Option<u8>,
}

impl Checksum {
    /// Accumulates the next chunk without padding the chunk boundary.
    pub fn update(&mut self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(high) = self.high.take() {
            self.add(u16::from_be_bytes([high, data[0]]));
            data = &data[1..];
        }
        let (words, remainder) = data.as_chunks::<2>();
        for bytes in words {
            self.add(u16::from_be_bytes([bytes[0], bytes[1]]));
        }
        self.high = remainder.first().copied();
    }

    fn add(&mut self, word: u16) {
        self.sum += u32::from(word);
        self.sum = (self.sum & 0xffff) + (self.sum >> 16);
    }

    /// Returns the one's complement in host byte order.
    pub fn finish(mut self) -> u16 {
        if let Some(high) = self.high {
            self.add(u16::from(high) << 8);
        }
        !(self.sum as u16)
    }
}

/// TCP receive aggregation and transmit segmentation.
pub mod tcp;
