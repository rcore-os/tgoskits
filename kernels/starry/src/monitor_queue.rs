//! Byte-bounded, length-prefixed records for one monitor subscription.

use alloc::{collections::TryReserveError, sync::Arc, vec::Vec};

use ringbuf::{
    HeapCons, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
    wrap::FrozenProd,
};

use crate::sync::RawSpinLock;

// RX never waits for a reader. The consumer lock serializes aliases of the
// same socket, and the link write lock excludes both sides during clear.
pub(crate) struct FrameQueue {
    producer: RawSpinLock<FrozenProd<Arc<HeapRb<u8>>>>,
    consumer: RawSpinLock<HeapCons<u8>>,
}

impl FrameQueue {
    pub(crate) fn try_new(capacity: usize) -> Result<Self, TryReserveError> {
        let (producer, consumer) = HeapRb::try_new(capacity)?.split();
        Ok(Self {
            producer: RawSpinLock::new(producer.freeze()),
            consumer: RawSpinLock::new(consumer),
        })
    }

    pub(crate) fn enqueue(&self, first: &[u8], second: &[u8]) -> bool {
        let Some(mut writer) = self.producer.try_lock() else {
            return false;
        };
        let Ok(len) = u16::try_from(first.len().saturating_add(second.len())) else {
            return false;
        };
        // Only the consumer can free space. Reserve the whole record before
        // writing and publish a single write index after both slices.
        writer.fetch();
        if writer.vacant_len() < usize::from(len) + 2 {
            return false;
        }
        writer.push_slice(&len.to_le_bytes());
        writer.push_slice(first);
        writer.push_slice(second);
        writer.commit();
        true
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.consumer.lock().is_empty()
    }

    pub(crate) fn clear(&self) {
        self.consumer.lock().clear();
    }

    // The caller reserves MAX_FRAME before taking the link lock.
    pub(crate) fn read(&self, data: &mut Vec<u8>, peek: bool) -> bool {
        let mut reader = self.consumer.lock();
        let mut header = [0; 2];
        if reader.peek_slice(&mut header) != header.len() {
            return false;
        }
        let len = usize::from(u16::from_le_bytes(header));
        data.extend(reader.iter().skip(2).take(len).copied());
        if !peek {
            reader.skip(len + 2);
        }
        true
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn delivery_during_read_preserves_whole_records_across_wrap() {
        let queue = FrameQueue::try_new(64).unwrap();
        let mut frame = Vec::with_capacity(64);
        assert!(queue.enqueue(&[1; 29], &[]));
        // Hold the read side as a concurrent poll or peek would.
        let reader = queue.consumer.lock();
        assert!(queue.enqueue(&[2; 13], &[3; 17]));
        drop(reader);
        assert!(!queue.enqueue(&[4; 24], &[]));
        for peek in [true, false] {
            frame.clear();
            assert!(queue.read(&mut frame, peek));
            assert_eq!(frame, [1; 29]);
        }
        // The next two-byte length starts at byte 63.
        assert!(queue.enqueue(&[4; 30], &[]));
        frame.clear();
        assert!(queue.read(&mut frame, false));
        assert_eq!(frame[..13], [2; 13]);
        assert_eq!(frame[13..], [3; 17]);
        frame.clear();
        assert!(queue.read(&mut frame, false));
        assert_eq!(frame, [4; 30]);
        assert!(queue.is_empty());
        assert!(queue.enqueue(&[5; 24], &[]));
        queue.clear();
        assert!(!queue.read(&mut frame, false));
    }
}
