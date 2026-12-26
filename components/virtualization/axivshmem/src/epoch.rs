//! Peer epoch tracking shared by ivshmem client adapters.
//!
//! Device adapters publish a monotonically increasing per-slot epoch in the
//! BAR2 state page and expose it again in the message-channel header. A peer
//! that observes a different epoch knows the slot was rebuilt, even when the
//! rebuilt peer restarts its incarnation counter from the same value.

/// Tracks the published epoch of one peer for a fixed local session.
///
/// Record the epoch observed when a session becomes ready, then call
/// [`Self::observe`] before trusting cached session state. A `false` result
/// means the peer published a different epoch and the session must be
/// discarded and re-established; a later observation cannot recreate the old
/// session, so the tracker reports the loss for the rest of its lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerEpochTracker {
    initial: u64,
    lost: bool,
}

impl PeerEpochTracker {
    /// Starts tracking `initial` as the accepted peer epoch.
    pub const fn new(initial: u64) -> Self {
        Self {
            initial,
            lost: false,
        }
    }

    /// Returns the epoch accepted when this tracker was created.
    pub const fn initial(&self) -> u64 {
        self.initial
    }

    /// Returns whether `current` still matches the accepted epoch.
    ///
    /// This returns `false` for the first mismatching observation and for
    /// every later call, including calls that pass the accepted epoch again.
    pub fn observe(&mut self, current: u64) -> bool {
        if current != self.initial {
            self.lost = true;
        }
        !self.lost
    }

    /// Returns whether a mismatching epoch was already observed.
    pub const fn is_lost(&self) -> bool {
        self.lost
    }
}

#[cfg(test)]
mod tests {
    use super::PeerEpochTracker;

    #[test]
    fn observe_accepts_only_the_recorded_epoch_and_latches_loss() {
        let mut tracker = PeerEpochTracker::new(7);
        assert_eq!(tracker.initial(), 7);
        assert!(!tracker.is_lost());
        assert!(tracker.observe(7));
        assert!(tracker.observe(7));
        assert!(!tracker.is_lost());

        assert!(!tracker.observe(8));
        assert!(tracker.is_lost());
        assert!(!tracker.observe(7));
    }
}
