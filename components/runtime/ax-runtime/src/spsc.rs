use alloc::{boxed::Box, sync::Arc};
use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicUsize, Ordering},
};

// Bulk transfers rely on a run of byte slots having the layout of those bytes.
#[repr(transparent)]
struct Slot<T>(UnsafeCell<MaybeUninit<T>>);

struct Ring<T> {
    slots: Box<[Slot<T>]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

// SAFETY: only the unique producer writes vacant slots, and only the unique
// consumer reads published slots. Each side acquires the other's release
// before accessing those slots and no references to their contents escape.
// Sharing the ring transfers values, not shared references to T.
unsafe impl<T: Send> Sync for Ring<T> {}

impl<T> Ring<T> {
    fn advance(&self, index: usize) -> usize {
        let next = index + 1;
        if next == self.slots.len() { 0 } else { next }
    }

    fn used(&self, head: usize, tail: usize) -> usize {
        if head <= tail {
            tail - head
        } else {
            self.slots.len() - head + tail
        }
    }
}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        if !core::mem::needs_drop::<T>() {
            return;
        }
        let mut head = *self.head.get_mut();
        let tail = *self.tail.get_mut();
        while head != tail {
            // SAFETY: exclusive `Ring` ownership proves no endpoint remains,
            // and every slot in [head, tail) was initialized by the producer.
            unsafe { (*self.slots[head].0.get()).assume_init_drop() };
            head = self.advance(head);
        }
    }
}

/// The unique producer endpoint of a runtime-private SPSC ring.
pub(crate) struct Producer<T> {
    ring: Arc<Ring<T>>,
}

impl<T> Producer<T> {
    #[cfg(any(feature = "drivers", test))]
    pub(crate) fn push(&mut self, item: T) -> Result<(), T> {
        let tail = self.ring.tail.load(Ordering::Relaxed);
        let next = self.ring.advance(tail);
        if next == self.ring.head.load(Ordering::Acquire) {
            return Err(item);
        }
        // SAFETY: this endpoint is the only producer and therefore owns the
        // current tail slot until the Release publication below.
        unsafe { (*self.ring.slots[tail].0.get()).write(item) };
        self.ring.tail.store(next, Ordering::Release);
        Ok(())
    }

    pub(crate) fn capacity(&self) -> usize {
        self.ring.slots.len() - 1
    }

    pub(crate) fn write_room(&self) -> usize {
        self.capacity() - self.available()
    }

    pub(crate) fn available(&self) -> usize {
        let head = self.ring.head.load(Ordering::Acquire);
        self.ring.used(head, self.ring.tail.load(Ordering::Relaxed))
    }
}

/// Dropping an uncommitted prefix leaves the tail unchanged. The exclusive
/// borrow prevents another write from overwriting these bytes before commit.
pub(crate) struct StagedWrite<'a> {
    producer: &'a mut Producer<u8>,
    next: usize,
    count: usize,
}

impl StagedWrite<'_> {
    pub(crate) fn commit(self) -> usize {
        self.producer.ring.tail.store(self.next, Ordering::Release);
        self.count
    }
}

impl Producer<u8> {
    pub(crate) fn stage(&mut self, src: &[u8]) -> Option<StagedWrite<'_>> {
        let ring = &self.ring;
        let tail = ring.tail.load(Ordering::Relaxed);
        let head = ring.head.load(Ordering::Acquire);
        let count = src.len().min(self.capacity() - ring.used(head, tail));
        if count == 0 {
            return None;
        }
        let (first, second, next) = ring.segments(tail, count);
        let (prefix, suffix) = src[..count].split_at(first.len());
        // SAFETY: the acquired head excludes every unread slot. Only this
        // producer can write the two disjoint runs of UnsafeCell bytes,
        // which are not exposed to the caller or published until commit.
        unsafe {
            prefix
                .as_ptr()
                .copy_to_nonoverlapping(first.as_ptr().cast_mut().cast(), prefix.len());
            suffix
                .as_ptr()
                .copy_to_nonoverlapping(second.as_ptr().cast_mut().cast(), suffix.len());
        }
        Some(StagedWrite {
            producer: self,
            next,
            count,
        })
    }
}

impl Ring<u8> {
    fn segments(&self, start: usize, count: usize) -> (&[Slot<u8>], &[Slot<u8>], usize) {
        let end = start + count;
        let len = self.slots.len();
        let first = &self.slots[start..end.min(len)];
        let second = &self.slots[..end.saturating_sub(len)];
        let next = if end < len { end } else { end - len };
        (first, second, next)
    }
}

/// The unique consumer endpoint of a runtime-private SPSC ring.
pub(crate) struct Consumer<T> {
    ring: Arc<Ring<T>>,
}

impl Consumer<u8> {
    pub(crate) fn available(&self) -> usize {
        let head = self.ring.head.load(Ordering::Relaxed);
        self.ring.used(head, self.ring.tail.load(Ordering::Acquire))
    }

    pub(crate) fn read(&mut self, out: &mut [u8]) -> usize {
        let head = self.ring.head.load(Ordering::Relaxed);
        let tail = self.ring.tail.load(Ordering::Acquire);
        let count = out.len().min(self.ring.used(head, tail));
        if count == 0 {
            return 0;
        }
        let (first, second, next) = self.ring.segments(head, count);
        let (prefix, suffix) = out[..count].split_at_mut(first.len());
        // SAFETY: the tail acquire covers initialization of both byte runs.
        // The destination is exclusively borrowed and cannot alias the
        // private ring. The producer cannot recycle either run until release.
        unsafe {
            prefix
                .as_mut_ptr()
                .copy_from_nonoverlapping(first.as_ptr().cast(), first.len());
            suffix
                .as_mut_ptr()
                .copy_from_nonoverlapping(second.as_ptr().cast(), second.len());
        }
        self.ring.head.store(next, Ordering::Release);
        count
    }
}

#[cfg(any(feature = "drivers", test))]
impl<T> Consumer<T> {
    #[cfg(feature = "drivers")]
    pub(crate) fn observer(&self) -> Observer<T> {
        Observer {
            ring: self.ring.clone(),
        }
    }

    pub(crate) fn pop(&mut self) -> Option<T> {
        let head = self.ring.head.load(Ordering::Relaxed);
        if head == self.ring.tail.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: this endpoint is the only consumer and owns the current head
        // slot after observing the producer's Release publication.
        let item = unsafe { (*self.ring.slots[head].0.get()).assume_init_read() };
        self.ring
            .head
            .store(self.ring.advance(head), Ordering::Release);
        Some(item)
    }

    pub(crate) fn drain(&mut self, out: &mut [T]) -> usize {
        let mut count = 0;
        for slot in out {
            let Some(item) = self.pop() else {
                break;
            };
            *slot = item;
            count += 1;
        }
        count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ring.head.load(Ordering::Relaxed) == self.ring.tail.load(Ordering::Acquire)
    }

    #[cfg(feature = "drivers")]
    pub(crate) fn clear(&mut self) {
        while self.pop().is_some() {}
    }
}

/// Read-only occupancy snapshot, never a reservation or access to a slot.
#[cfg(feature = "drivers")]
pub(crate) struct Observer<T> {
    ring: Arc<Ring<T>>,
}

#[cfg(feature = "drivers")]
impl<T> Observer<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.ring.head.load(Ordering::Acquire) == self.ring.tail.load(Ordering::Acquire)
    }
}

#[cfg(any(feature = "drivers", test))]
pub(crate) fn channel<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    assert!(capacity > 0, "SPSC capacity must be non-zero");
    try_channel(capacity).expect("SPSC storage allocation failed")
}

pub(crate) fn try_channel<T>(capacity: usize) -> Option<(Producer<T>, Consumer<T>)> {
    let slots = Box::<[Slot<T>]>::try_new_uninit_slice(capacity.checked_add(1)?).ok()?;
    let ring = Arc::try_new(Ring {
        // SAFETY: Slot is transparent over UnsafeCell<MaybeUninit<T>>.
        // Uninitialized storage is valid and the published range starts empty.
        slots: unsafe { slots.assume_init() },
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    })
    .ok()?;
    Some((Producer { ring: ring.clone() }, Consumer { ring }))
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::thread;

    use super::*;

    #[test]
    fn preserves_order_across_wraparound() {
        let (mut producer, mut consumer) = channel(4);
        for value in 0..4 {
            producer.push(value).unwrap();
        }
        assert_eq!(producer.push(4), Err(4));
        assert_eq!(consumer.pop(), Some(0));
        assert_eq!(consumer.pop(), Some(1));
        producer.push(4).unwrap();
        producer.push(5).unwrap();

        let mut out = [0; 4];
        assert_eq!(consumer.drain(&mut out), 4);
        assert_eq!(out, [2, 3, 4, 5]);
        assert!(consumer.is_empty());
    }

    #[test]
    fn only_a_committed_prefix_is_visible_across_wraparound() {
        let (mut producer, mut consumer) = channel(5);
        assert_eq!(producer.stage(b"abcd").unwrap().commit(), 4);
        let mut out = [0; 5];
        assert_eq!(consumer.read(&mut out[..3]), 3);
        assert_eq!(&out[..3], b"abc");
        {
            let _discarded = producer.stage(b"WXYZ").unwrap();
            assert_eq!(consumer.available(), 1);
        }
        assert_eq!(producer.write_room(), 4);
        // The rejected suffix extends past the spare slot to the unread
        // 'd'. Copying it even without publishing it would corrupt the FIFO.
        assert_eq!(producer.stage(b"efghij").unwrap().commit(), 4);
        assert!(producer.stage(b"j").is_none());
        assert_eq!(consumer.read(&mut out), 5);
        assert_eq!(&out, b"defgh");
        assert_eq!(producer.write_room(), 5);
    }

    #[test]
    fn producer_and_consumer_publish_concurrently() {
        const COUNT: usize = 16_384;
        let (mut producer, mut consumer) = channel(257);
        let producer = thread::spawn(move || {
            for value in 0..COUNT {
                let mut pending = value;
                loop {
                    match producer.push(pending) {
                        Ok(()) => break,
                        Err(value) => {
                            pending = value;
                            thread::yield_now();
                        }
                    }
                }
            }
        });

        for expected in 0..COUNT {
            loop {
                if let Some(value) = consumer.pop() {
                    assert_eq!(value, expected);
                    break;
                }
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        assert!(consumer.is_empty());
    }

    #[test]
    fn exposes_exact_usable_capacity() {
        let (mut producer, _consumer) = channel(16_384);
        for value in 0..16_384 {
            producer.push(value).unwrap();
        }
        assert_eq!(producer.write_room(), 0);
        assert_eq!(producer.push(16_384), Err(16_384));
    }
}
