//! Shared monotonic DMA shutdown proof for queue teardown.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

const DMA_STATE_RUNNING: u8 = 0;
const DMA_STATE_SHUTTING_DOWN: u8 = 1;
const DMA_STATE_STOPPED: u8 = 2;

/// Shared monotonic DMA stop state linking [`crate::NetPollIrqControl::shutdown`]
/// to queue drop and submission rejection paths.
///
/// The state only advances forward: `RUNNING -> SHUTTING_DOWN -> STOPPED`.
/// Call [`Self::begin_shutdown`] when teardown starts so subsequent queue
/// submissions are rejected even if shutdown fails. Call
/// [`Self::confirm_stopped`] only after proving that hardware can no longer
/// access descriptor rings or submitted packet buffers, matching the
/// [`crate::NetPollIrqControl::shutdown`] contract.
///
/// [`Self::confirm_stopped`] publishes completion with `Release` ordering, and
/// [`Self::is_stopped`] observes it with `Acquire` ordering so queue teardown
/// may retire in-flight tokens and free exposed descriptors only after a
/// confirmed stop.
#[derive(Clone, Debug)]
pub struct QueueStopState(Arc<AtomicU8>);

impl QueueStopState {
    /// Creates a new shared stop state in the running state.
    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(DMA_STATE_RUNNING)))
    }

    /// Marks that shutdown has started without implying DMA has stopped.
    ///
    /// Calling this after [`Self::confirm_stopped`] never regresses the state.
    pub fn begin_shutdown(&self) {
        self.0.fetch_max(DMA_STATE_SHUTTING_DOWN, Ordering::AcqRel);
    }

    /// Records that hardware DMA stop has been confirmed.
    ///
    /// Callers must uphold the [`crate::NetPollIrqControl::shutdown`] proof
    /// contract before invoking this method: no descriptor ring or submitted
    /// buffer belonging to the poll group may remain reachable by hardware.
    pub fn confirm_stopped(&self) {
        self.0.store(DMA_STATE_STOPPED, Ordering::Release);
    }

    /// Returns `true` while neither shutdown nor confirmed stop has occurred.
    pub fn is_running(&self) -> bool {
        self.0.load(Ordering::Acquire) == DMA_STATE_RUNNING
    }

    /// Returns `true` only after [`Self::confirm_stopped`] has been called.
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Acquire) == DMA_STATE_STOPPED
    }
}

impl Default for QueueStopState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::QueueStopState;

    #[test]
    fn queue_stop_state_transitions_are_monotonic() {
        let stop = QueueStopState::default();
        assert!(stop.is_running());
        assert!(!stop.is_stopped());

        let peer = stop.clone();
        stop.begin_shutdown();
        assert!(!peer.is_running());
        assert!(!peer.is_stopped());

        stop.confirm_stopped();
        assert!(!peer.is_running());
        assert!(peer.is_stopped());

        // Calling begin_shutdown again must not regress STOPPED.
        stop.begin_shutdown();
        assert!(!peer.is_running());
        assert!(peer.is_stopped());
    }
}
