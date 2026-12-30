//! One controlled receive on an otherwise idle poll group. Compiled only for
//! the system test. The IRQ never waits for a task or touches packet memory.

use alloc::sync::Arc;

#[cfg(not(target_has_atomic = "64"))]
use ax_atomic::AtomicExt;
use ax_atomic::{AtomicU64, AtomicUsize, Ordering};
use rd_net::RxCompletion;

use super::{NetQueueSnapshot, NetQueueStats, PollGroupState, STATE_IDLE};

// Keep the request number in every transition, including the publication
// after ownership of the frame has moved to the protocol executor.
const PHASE: u64 = 0xf;
const REQUESTED: u64 = 1;
const PREPARING: u64 = 2;
const READY: u64 = 3;
const ARMED: u64 = 4;
const IRQ: u64 = 5;
const POLLING: u64 = 6;
const PUBLISHED: u64 = 7;
const INTERRUPTED: u64 = 8;

#[derive(Default)]
pub(super) struct Observation {
    word: AtomicU64,
    // Only the pinned executor changes this counter. A submitted TX buffer
    // and a published RX buffer both imply future work on this same queue.
    outstanding: AtomicUsize,
}

impl Observation {
    fn advance(&self, word: u64, phase: u64) -> bool {
        self.word
            .compare_exchange(
                word,
                (word & !PHASE) | phase,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn issued(&self) {
        self.outstanding.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn retired(&self, count: usize) {
        self.outstanding.fetch_sub(count, Ordering::Relaxed);
    }

    pub(super) fn rearmed(&self) {
        let word = self.word.load(Ordering::Acquire);
        if word & PHASE == PREPARING && self.outstanding.load(Ordering::Relaxed) == 0 {
            self.advance(word, READY);
        }
    }

    // Called only for a fresh idle-to-scheduled transition on the IRQ owner.
    pub(super) fn scheduled_rx(&self) {
        let word = self.word.load(Ordering::Acquire);
        if word & PHASE == ARMED {
            self.advance(word, IRQ);
        }
    }

    pub(super) fn claimed(&self) {
        // Only the pinned owner can claim the next poll. A task, deferred
        // probe or TX-only wake must never lend its poll to the test.
        let _ = self
            .word
            .try_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                let next = match word & PHASE {
                    REQUESTED | READY => PREPARING,
                    IRQ => POLLING,
                    ARMED | POLLING => INTERRUPTED,
                    _ => return None,
                };
                Some((word & !PHASE) | next)
            });
    }

    pub(super) fn match_frame(&self, frame: &RxCompletion) -> Option<u64> {
        let word = self.word.load(Ordering::Acquire);
        if word & PHASE != POLLING || frame.packet_len > frame.buffer.capacity() {
            return None;
        }
        // The probe payload is long enough to avoid Ethernet padding. The
        // receiving socket independently checks the peer and entire datagram.
        let matches = frame.buffer.read_with_cpu(frame.packet_len, |bytes| {
            bytes.ends_with(&(word >> 4).to_be_bytes())
        });
        if !matches {
            self.advance(word, INTERRUPTED);
        }
        matches.then_some(word)
    }

    pub(super) fn published(&self, word: u64) {
        self.advance(word, PUBLISHED);
    }
}

/// Exclusive, run-local observation. Dropping it cancels an unfinished probe.
#[doc(hidden)]
pub struct QueueIrqProbe {
    group: Arc<PollGroupState>,
    request: u64,
}

impl QueueIrqProbe {
    /// Requests a fresh preparation poll on the uniquely identified queue.
    pub fn request(queue: NetQueueSnapshot, nonce: u64) -> Option<Self> {
        let request = nonce.checked_mul(16)?;
        let runtime = crate::QUEUE_RUNTIME.get()?;
        let group = {
            let runtime = runtime.lock();
            let runtime = runtime.as_ref()?;
            let mut matches = runtime.group_states.iter().filter(|state| {
                state.identity == queue.identity
                    && runtime.interface_of(state.identity.discovery_order) == queue.interface
            });
            let group = matches.next()?.clone();
            if queue.interface.is_none() || matches.next().is_some() {
                return None;
            }
            group
        };
        group
            .probe
            .word
            .compare_exchange(0, request | REQUESTED, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        group.schedule_task();
        Some(Self { group, request })
    }

    /// Opens the observation only after the owner rearmed an idle device.
    pub fn arm(&self) -> Option<NetQueueStats> {
        if self.group.probe.word.load(Ordering::Acquire) != self.request | READY
            || self.group.state.load(Ordering::Acquire) != STATE_IDLE
        {
            return None;
        }
        let before = self.group.stats.snapshot();
        self.group
            .probe
            .advance(self.request | READY, ARMED)
            .then_some(before)
    }

    /// Samples the observation and the counters from the same queue.
    pub fn status(&self) -> (&'static str, NetQueueStats) {
        let word = self.group.probe.word.load(Ordering::Acquire);
        let stage = match word & PHASE {
            REQUESTED => "requested",
            PREPARING => "preparing",
            READY => "rearmed",
            ARMED => "awaiting-rx-irq",
            IRQ => "irq-scheduled",
            POLLING => "polling",
            PUBLISHED => "published",
            _ => "interrupted",
        };
        (stage, self.group.stats.snapshot())
    }

    /// A completed observation accepts only the tagged frame. None means
    /// the producer has not yet recorded the successful ring push.
    pub fn result(&self) -> Option<bool> {
        match self.group.probe.word.load(Ordering::Acquire) & PHASE {
            PUBLISHED => Some(true),
            INTERRUPTED => Some(false),
            _ => None,
        }
    }
}

impl Drop for QueueIrqProbe {
    fn drop(&mut self) {
        self.group.probe.word.store(0, Ordering::Release);
    }
}
