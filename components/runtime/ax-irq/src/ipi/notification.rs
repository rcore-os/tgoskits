use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(test)]
use crate::CpuId;
use crate::IrqError;

const STATE_MASK: usize = 0b11;
const STATE_IDLE: usize = 0;
const STATE_SENDING: usize = 1;
const STATE_ARMED: usize = 2;
// A synchronous publisher coalesced behind a failed send must be able to
// distinguish that failure from a claim by the target.
const STATE_FAILED: usize = 3;
const EPOCH_STEP: usize = STATE_MASK + 1;

/// Result of publishing one physical IPI notification edge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpiNotification {
    /// This publication sent a physical IPI.
    Sent,
    /// An already armed physical IPI or in-flight controller send covers this
    /// publication.
    ///
    /// This does not mean that the publisher's logical work has completed.
    Coalesced,
}

/// Per-destination physical IPI edge state.
///
/// The epoch prevents a sender whose controller operation completes after the
/// target has already claimed the interrupt from re-arming that old edge over
/// a newer publication.
pub(crate) struct DeliveryEdge {
    state: AtomicUsize,
}

impl DeliveryEdge {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicUsize::new(STATE_IDLE),
        }
    }

    pub(crate) fn notify(
        &self,
        send: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<IpiNotification, IrqError> {
        let state = &self.state;
        let mut observed = state.load(Ordering::Acquire);

        loop {
            match observed & STATE_MASK {
                STATE_IDLE | STATE_FAILED => {
                    let epoch = observed & !STATE_MASK;
                    let sending = epoch | STATE_SENDING;
                    match state.compare_exchange_weak(
                        observed,
                        sending,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return self.finish_send(epoch, send()),
                        Err(actual) => observed = actual,
                    }
                }
                // Publish before claim even when coalescing. If claim won the
                // race, retry against the new epoch instead of losing the work.
                STATE_SENDING | STATE_ARMED => match state.compare_exchange_weak(
                    observed,
                    observed,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return Ok(IpiNotification::Coalesced),
                    Err(actual) => observed = actual,
                },
                _ => unreachable!("invalid IPI delivery edge state"),
            }
        }
    }

    pub(super) fn delivery_failed(&self) -> bool {
        self.state.load(Ordering::Acquire) & STATE_MASK == STATE_FAILED
    }

    /// Only coalesce with a controller-accepted edge. Never wait for an
    /// unfinished sender, which may still report a controller error.
    pub(crate) fn notify_armed(
        &self,
        send: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<IpiNotification, IrqError> {
        // Pair publication with the target's acquiring claim even if we
        // coalesce. A plain load could see an edge that was already drained.
        let observed = self.state.fetch_or(0, Ordering::AcqRel);
        if observed & STATE_MASK == STATE_ARMED {
            return Ok(IpiNotification::Coalesced);
        }
        let epoch = observed & !STATE_MASK;
        if matches!(observed & STATE_MASK, STATE_IDLE | STATE_FAILED)
            && self
                .state
                .compare_exchange(
                    observed,
                    epoch | STATE_SENDING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            return self.finish_send(epoch, send());
        }
        // Another sender owns this edge or the target has already claimed
        // it. Send independently without modifying the new owner's state.
        send().map(|()| IpiNotification::Sent)
    }

    fn finish_send(
        &self,
        epoch: usize,
        result: Result<(), IrqError>,
    ) -> Result<IpiNotification, IrqError> {
        let next = if result.is_ok() {
            epoch | STATE_ARMED
        } else {
            next_idle_epoch(epoch) | STATE_FAILED
        };
        // The target may have claimed the edge during the controller call.
        let _ = self.state.compare_exchange(
            epoch | STATE_SENDING,
            next,
            Ordering::Release,
            Ordering::Relaxed,
        );
        result.map(|()| IpiNotification::Sent)
    }

    pub(crate) fn claim(&self) {
        let state = &self.state;
        let mut observed = state.load(Ordering::Acquire);

        loop {
            if observed & STATE_MASK == STATE_IDLE {
                return;
            }
            match state.compare_exchange_weak(
                observed,
                next_idle_epoch(observed),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => observed = actual,
            }
        }
    }
}

const fn next_idle_epoch(state: usize) -> usize {
    (state & !STATE_MASK).wrapping_add(EPOCH_STEP)
}

impl Default for DeliveryEdge {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(crate) struct DeliveryEdges<const CPU_COUNT: usize> {
    edges: [DeliveryEdge; CPU_COUNT],
}

#[cfg(test)]
impl<const CPU_COUNT: usize> DeliveryEdges<CPU_COUNT> {
    pub(crate) const fn new() -> Self {
        Self {
            edges: [const { DeliveryEdge::new() }; CPU_COUNT],
        }
    }

    pub(crate) fn notify(
        &self,
        cpu: CpuId,
        send: impl FnOnce() -> Result<(), IrqError>,
    ) -> Result<IpiNotification, IrqError> {
        self.edges
            .get(cpu.0)
            .ok_or(IrqError::InvalidCpu)?
            .notify(send)
    }

    pub(crate) fn claim(&self, cpu: CpuId) {
        if let Some(edge) = self.edges.get(cpu.0) {
            edge.claim();
        }
    }
}
