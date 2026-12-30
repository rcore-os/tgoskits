//! One authenticated A-MSDU retained by the station between poll calls.
use super::{SNAP, Vec};

#[derive(Default)]
pub(super) struct Batch {
    bytes: Vec<u8>,
    offset: usize,
}

impl Batch {
    const MAX_LEN: usize = 3839;

    pub(super) fn pending(&self) -> bool {
        self.offset < self.bytes.len()
    }

    pub(super) fn load(
        &mut self,
        len: usize,
        local: [u8; 6],
        fill: impl FnOnce(&mut [u8]) -> Option<()>,
    ) -> Option<()> {
        if self.pending() || !(1..=Self::MAX_LEN).contains(&len) {
            return None;
        }
        // Allocate once on first use. Keep the batch invisible until both
        // authentication and validation of the final subframe succeed.
        self.bytes.clear();
        self.bytes.try_reserve_exact(Self::MAX_LEN).ok()?;
        self.bytes.resize(len, 0);
        self.offset = len;
        fill(&mut self.bytes)?;
        // Validate every subframe before exposing any. In particular the
        // A-MSDU bit alone does not authenticate the payload format.
        let mut rest = self.bytes.as_slice();
        while !rest.is_empty() {
            let (part, next) = split(rest)?;
            if part[..6] != local
                || part[..6] == SNAP
                || part[6] & 1 != 0
                || part[6..12] == [0; 6]
                || part[14..20] != SNAP
                || !matches!(&part[20..22], [8, 0] | [8, 6])
            {
                return None;
            }
            rest = next;
        }
        self.offset = 0;
        Some(())
    }

    pub(super) fn pop(&mut self, out: &mut Vec<u8>) -> Option<()> {
        let (part, next) = split(self.bytes.get(self.offset..)?)?;
        out.clear();
        if out.try_reserve_exact(part.len() - 8).is_err() {
            // Do not spin in rearm when the caller cannot supply storage.
            self.bytes.clear();
            self.offset = 0;
            return None;
        }
        out.extend_from_slice(&part[..12]);
        out.extend_from_slice(&part[20..]);
        self.offset = self.bytes.len() - next.len();
        Some(())
    }
}

fn split(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let len = usize::from(u16::from_be_bytes(bytes.get(12..14)?.try_into().ok()?));
    if !(8..=1508).contains(&len) {
        return None;
    }
    let (part, tail) = bytes.split_at_checked(14 + len)?;
    if tail.is_empty() {
        return Some((part, tail));
    }
    let next = bytes.get(part.len().next_multiple_of(4)..)?;
    (!next.is_empty()).then_some((part, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_size_and_alignment_are_bounded_before_delivery() {
        fn append(bytes: &mut Vec<u8>, length: usize) {
            bytes.resize(bytes.len().next_multiple_of(4), 0);
            let start = bytes.len();
            bytes.extend_from_slice(&[4; 6]);
            bytes.extend_from_slice(&[6; 6]);
            bytes.extend_from_slice(&((length - 14) as u16).to_be_bytes());
            bytes.extend_from_slice(&SNAP);
            bytes.extend_from_slice(&[8, 0]);
            bytes.resize(start + length, 0x55);
        }
        let mut batch = Batch::default();
        let mut bytes = Vec::new();
        let mut out = Vec::new();
        for size in [1522, 1521, 24, 23, 743] {
            append(&mut bytes, size);
        }
        assert_eq!(bytes.len(), 3839);
        batch
            .load(bytes.len(), [4; 6], |dst| {
                dst.copy_from_slice(&bytes);
                Some(())
            })
            .unwrap();
        for expected in [1514, 1513, 16, 15, 735] {
            batch.pop(&mut out).unwrap();
            assert_eq!(out.len(), expected);
        }
        assert!(!batch.pending());
        let last = bytes.len() - 743;
        bytes[last + 12..last + 14].copy_from_slice(&730u16.to_be_bytes());
        bytes.push(0x55);
        assert!(
            batch
                .load(bytes.len(), [4; 6], |_| panic!("oversized batch"))
                .is_none()
        );
        assert!(!batch.pending());
    }
}
