//! Exclusive hardware ACK and an atomic, logically masked worker handoff.

use alloc::{boxed::Box, sync::Arc};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicU8, Ordering},
};

use ax_virtio_transport::Interrupt;
use rdif_vsock::{
    VsockError, VsockHardIrqEndpoint, VsockHardIrqHandler, VsockHardIrqResult, VsockIrqEndpoints,
    VsockPollIrqControl, VsockRearmResult,
};

use crate::TaskIrqMask;

const POLLING: u8 = 1 << 0;
const PENDING: u8 = 1 << 1;
const STOPPED: u8 = 1 << 2;
const ACK_ACTIVE: u8 = 1 << 3;

#[derive(Default)]
pub(super) struct IrqState(AtomicU8);

struct HardIrq {
    source: Interrupt,
    state: Arc<IrqState>,
}

struct PollControl {
    state: Arc<IrqState>,
    mask: Option<TaskIrqMask>,
    armed: bool,
}

pub(super) fn endpoints(
    source: Interrupt,
    state: &Arc<IrqState>,
    mask: Option<TaskIrqMask>,
) -> VsockIrqEndpoints {
    VsockIrqEndpoints::new(
        VsockHardIrqEndpoint::new(Box::new(HardIrq {
            source,
            state: Arc::clone(state),
        })),
        Box::new(PollControl {
            state: Arc::clone(state),
            mask,
            armed: false,
        }),
    )
}

impl VsockHardIrqHandler for HardIrq {
    fn handle_irq(&mut self) -> VsockHardIrqResult {
        if !self.state.begin_ack() {
            return VsockHardIrqResult::Spurious;
        }
        let result = if self.source.ack().is_empty() {
            VsockHardIrqResult::Spurious
        } else {
            self.state.publish()
        };
        self.state.end_ack();
        result
    }
}

impl VsockPollIrqControl for PollControl {
    fn quiesce(&mut self) -> Result<(), VsockError> {
        self.state.quiesce();
        if !self.armed
            && let Some(mask) = &self.mask
        {
            // The runtime must have enabled the registered action before the
            // first quiesce. Subsequent cycles only use the atomic work latch.
            mask(false)?;
            self.armed = true;
        }
        Ok(())
    }

    fn rearm_and_check(&mut self) -> Result<VsockRearmResult, VsockError> {
        Ok(self.state.rearm())
    }

    fn shutdown(&mut self) -> Result<(), VsockError> {
        let masked = self.mask.as_ref().map_or(Ok(()), |mask| mask(true));
        let stopped = self.state.stop();
        masked?;
        stopped.then_some(()).ok_or(VsockError::NotAvailable)
    }
}

impl IrqState {
    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire) & STOPPED != 0
    }

    /// Blocks access to the interrupt registers and synchronizes any ACK that
    /// entered before this transition. The runtime owns the physical IRQ route.
    pub fn stop(&self) -> bool {
        self.0.fetch_or(STOPPED, Ordering::AcqRel);
        for _ in 0..10_000 {
            if self.0.load(Ordering::Acquire) & ACK_ACTIVE == 0 {
                return true;
            }
            spin_loop();
        }
        false
    }

    /// The worker spent its local budget but the queue still has completions.
    pub fn more_work(&self) {
        self.0.fetch_or(PENDING, Ordering::AcqRel);
    }

    fn begin_ack(&self) -> bool {
        // The sole endpoint is non-reentrant. A post-stop invocation does not
        // access registers even if it arrives just before device reset.
        if self.0.fetch_or(ACK_ACTIVE, Ordering::AcqRel) & STOPPED != 0 {
            self.end_ack();
            return false;
        }
        true
    }

    fn publish(&self) -> VsockHardIrqResult {
        let state = self.0.fetch_or(PENDING, Ordering::AcqRel);
        if state & (POLLING | STOPPED) == 0 {
            VsockHardIrqResult::Schedule
        } else {
            VsockHardIrqResult::Handled
        }
    }

    fn end_ack(&self) {
        self.0.fetch_and(!ACK_ACTIVE, Ordering::Release);
    }

    fn quiesce(&self) {
        // The triggering work is covered by the upcoming drain. ACKs arriving
        // after this transition set PENDING, without waking an active worker.
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some((state | POLLING) & !PENDING)
            });
    }

    fn rearm(&self) -> VsockRearmResult {
        // Notifications stay enabled in all three rings. Atomically consume
        // the latch or make a subsequent IRQ responsible for waking the task.
        let state = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some(if state & (STOPPED | PENDING) == PENDING {
                    (state | POLLING) & !PENDING
                } else {
                    state & !(POLLING | PENDING)
                })
            });
        if state.is_ok_and(|state| state & (STOPPED | PENDING) == PENDING) {
            VsockRearmResult::WorkPending
        } else {
            VsockRearmResult::Idle
        }
    }
}

#[cfg(test)]
mod tests {
    use core::assert_matches;

    use ax_virtio_transport::{InterruptSource, InterruptStatus};

    use super::*;

    #[test]
    fn only_irq_acks_and_rearm_cannot_lose_a_wakeup() {
        let state = Arc::new(IrqState::default());
        let mut hard = HardIrq {
            source: Box::new(TestInterrupt),
            state: Arc::clone(&state),
        };
        let mut worker = PollControl {
            state,
            mask: None,
            armed: false,
        };

        assert_eq!(hard.handle_irq(), VsockHardIrqResult::Schedule);
        worker.quiesce().unwrap();
        assert_eq!(hard.handle_irq(), VsockHardIrqResult::Handled);
        assert_eq!(
            worker.rearm_and_check().unwrap(),
            VsockRearmResult::WorkPending
        );
        assert_eq!(worker.rearm_and_check().unwrap(), VsockRearmResult::Idle);
        assert_eq!(hard.handle_irq(), VsockHardIrqResult::Schedule);
        worker.shutdown().unwrap();
        assert_eq!(hard.handle_irq(), VsockHardIrqResult::Spurious);
    }

    #[test]
    fn failed_physical_unmask_is_a_startup_error_and_shutdown_still_masks() {
        let transitions = Arc::new(AtomicU8::new(0));
        let mut worker = PollControl {
            state: Arc::new(IrqState::default()),
            mask: Some({
                let transitions = Arc::clone(&transitions);
                Arc::new(move |masked| {
                    if masked {
                        transitions.fetch_or(2, Ordering::Relaxed);
                        Ok(())
                    } else {
                        transitions.fetch_or(1, Ordering::Relaxed);
                        Err(VsockError::NotAvailable)
                    }
                })
            }),
            armed: false,
        };

        assert_matches!(worker.quiesce(), Err(VsockError::NotAvailable));
        assert_eq!(transitions.load(Ordering::Relaxed), 1);
        worker.shutdown().unwrap();
        assert_eq!(transitions.load(Ordering::Relaxed), 3);
        assert!(worker.state.stopped());
    }

    struct TestInterrupt;

    impl InterruptSource for TestInterrupt {
        fn ack(&mut self) -> InterruptStatus {
            InterruptStatus::QUEUE_INTERRUPT
        }
    }
}
