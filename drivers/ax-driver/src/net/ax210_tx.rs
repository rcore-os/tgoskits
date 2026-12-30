//! AX210 software tokens are counted per Ethernet frame, even when two
//! consecutive frames are submitted to the same firmware slot.
use alloc::collections::VecDeque;

// Bound the lifetime of a silent firmware slot without periodic polling.
const TX_TIMEOUT_NS: u64 = 10_000_000_000;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Wake {
    Idle,
    At(u64),
    Stalled(u8),
}

pub(super) struct TxTokens<T> {
    pending: VecDeque<(u8, T, u64)>,
    pub(super) deferred: Option<T>,
    pub(super) done: VecDeque<T>,
}

impl<T> TxTokens<T> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            pending: VecDeque::with_capacity(capacity),
            deferred: None,
            done: VecDeque::with_capacity(capacity),
        }
    }

    pub(super) fn used(&self) -> usize {
        self.pending.len() + self.done.len() + usize::from(self.deferred.is_some())
    }

    // A firmware slot is not reused until completion. Append all its
    // tokens together so even a wrapped pair is one logical range.
    pub(super) fn submitted(&mut self, index: u8, first: T, second: Option<T>, now: u64) {
        let deadline = now.saturating_add(TX_TIMEOUT_NS);
        self.pending.push_back((index, first, deadline));
        if let Some(token) = second {
            self.pending.push_back((index, token, deadline));
        }
    }

    // Called only after the owner has checked for completions during rearm.
    pub(super) fn wake(&self, now: u64, management: Option<u64>) -> Wake {
        // Submission order is monotonic. Removing later slots out of order
        // leaves the oldest outstanding deadline at the head.
        let Some(&(slot, _, deadline)) = self.pending.front() else {
            return management.map_or(Wake::Idle, Wake::At);
        };
        if now >= deadline {
            return Wake::Stalled(slot);
        }
        Wake::At(management.map_or(deadline, |due| due.min(deadline)))
    }

    pub(super) fn complete(&mut self, index: u8) {
        let Some(start) = self.pending.iter().position(|(slot, ..)| *slot == index) else {
            return;
        };
        // In-order completion only inspects the head and its neighbor.
        let next = start + 1;
        let paired = self
            .pending
            .get(next)
            .is_some_and(|(slot, ..)| *slot == index);
        let end = next + usize::from(paired);
        self.done
            .extend(self.pending.drain(start..end).map(|(_, token, _)| token));
    }

    pub(super) fn disconnect(&mut self) {
        self.done
            .extend(self.pending.drain(..).map(|(_, token, _)| token));
        self.done.extend(self.deferred.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_completion_wakes_the_owner_without_releasing_tokens() {
        let mut tx = TxTokens::new(4);
        tx.deferred = Some(3);
        assert_eq!(tx.wake(0, None), Wake::Idle);
        tx.submitted(127, 0, Some(1), 20);
        tx.submitted(0, 2, None, 25);
        let timeout = 20 + TX_TIMEOUT_NS;
        assert_eq!(tx.wake(25, Some(100)), Wake::At(100));
        assert_eq!(tx.wake(25, None), Wake::At(timeout));
        tx.complete(0);
        assert_eq!(tx.done.pop_front(), Some(2));
        assert_eq!(tx.wake(timeout - 1, Some(timeout + 1)), Wake::At(timeout));
        assert_eq!(tx.wake(timeout, None), Wake::Stalled(127));
        assert!(tx.done.is_empty());
        tx.disconnect();
        assert_eq!(tx.wake(timeout, None), Wake::Idle);
        assert_eq!(tx.done.drain(..).collect::<alloc::vec::Vec<_>>(), [0, 1, 3]);

        // A wake from the old link cannot expire a reused slot.
        tx.submitted(127, 4, None, timeout);
        assert_eq!(tx.wake(timeout, None), Wake::At(timeout + TX_TIMEOUT_NS));
        tx.complete(127);
        assert_eq!(tx.wake(timeout + TX_TIMEOUT_NS, None), Wake::Idle);
        assert_eq!(tx.done.pop_front(), Some(4));
    }

    #[test]
    fn one_completion_returns_both_tokens_and_disconnect_returns_the_rest() {
        let mut tx = TxTokens::new(32);
        // Retain one single frame while the head moves to the penultimate
        // cell. The next pair straddles the deque boundary.
        for slot in 96..=126 {
            tx.submitted(slot, slot, None, 0);
        }
        for slot in 96..126 {
            tx.complete(slot);
            assert_eq!(tx.done.pop_front(), Some(slot));
        }
        tx.submitted(127, 0, Some(1), 1);
        let (tail, head) = tx.pending.as_slices();
        assert_eq!(tail.last(), Some(&(127, 0, TX_TIMEOUT_NS + 1)));
        assert_eq!(head.first(), Some(&(127, 1, TX_TIMEOUT_NS + 1)));
        for slot in 0..14 {
            let first = slot * 2 + 2;
            tx.submitted(slot, first, Some(first + 1), 2);
        }
        tx.submitted(14, 30, None, 3);
        assert_eq!(tx.used(), 32);
        // Complete out of order across the firmware index wrap.
        tx.complete(127);
        tx.complete(127);
        assert_eq!(tx.used(), 32);
        assert_eq!(tx.done.pop_front(), Some(0));
        assert_eq!(tx.done.pop_front(), Some(1));
        assert!(tx.done.is_empty());
        tx.deferred = Some(31);
        tx.complete(126);
        tx.complete(0);
        assert_eq!(tx.used(), 31);
        tx.disconnect();
        tx.disconnect();
        assert_eq!(tx.done.pop_front(), Some(126));
        for token in 2..=31 {
            assert_eq!(tx.done.pop_front(), Some(token));
        }
        assert_eq!(tx.used(), 0);
    }
}
