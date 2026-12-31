use alloc::boxed::Box;
use core::fmt;

use crate::VsockError;

/// Result of a bounded hard-IRQ callback for one vsock device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VsockHardIrqResult {
    /// The device did not publish an interrupt status.
    Spurious,
    /// The interrupt was acknowledged by an already-running poll cycle.
    Handled,
    /// Task-context event draining must run.
    Schedule,
    /// The transport was owned by task context; the worker must ACK and drain.
    ProbeDeferred,
}

/// Result of the task-context IRQ completion window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VsockRearmResult {
    /// The transport has no event pending after the race-closing recheck.
    Idle,
    /// An interrupt or deferred ACK arrived while the worker was draining.
    WorkPending,
}

/// Task-context IRQ control paired with a bounded hard-IRQ callback.
pub trait VsockPollIrqControl: Send {
    /// Starts a logically quiesced drain cycle and consumes the triggering ACK.
    fn quiesce(&mut self) -> Result<(), VsockError>;

    /// Completes a drain cycle and closes the IRQ-versus-sleep race.
    fn rearm_and_check(&mut self) -> Result<VsockRearmResult, VsockError>;

    /// Mask device delivery before synchronizing the registration.
    /// Transports without a separate mask rely on the registration.
    fn mask(&mut self) -> Result<(), VsockError> {
        Ok(())
    }

    /// Stops IRQ work and confirms the device no longer accesses any queue.
    /// Call after the IRQ registration has been disabled and synchronized.
    /// On Retry, yield and poll again without restarting the reset.
    /// On failure the owner must retain the device and its DMA buffers.
    fn shutdown(&mut self) -> Result<(), VsockError>;
}

/// Driver-owned IRQ capabilities transferred together exactly once.
pub struct VsockIrqEndpoints {
    /// Acknowledge the device and report whether the fixed worker must run.
    /// The callback must not block, allocate, parse packets or wake socket waiters.
    pub hard_irq: Box<dyn FnMut() -> VsockHardIrqResult + Send>,
    /// Worker-only interrupt activation, rearm and shutdown.
    pub control: Box<dyn VsockPollIrqControl>,
}

impl fmt::Debug for VsockIrqEndpoints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VsockIrqEndpoints").finish_non_exhaustive()
    }
}
