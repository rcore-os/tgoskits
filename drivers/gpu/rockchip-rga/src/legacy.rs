//! Lifetime of an MMU-off legacy command, separate from the mapped blit pool.

use alloc::sync::Arc;
use core::{
    mem::{ManuallyDrop, forget},
    sync::atomic::{Ordering, fence},
};

use crate::{
    CoreState, RgaCore,
    backend::{RgaBackend, RgaDiag, RgaStatus},
    error::{Result, RgaError},
    operation::RgaOperation,
};

/// Storage owners in source luma, source chroma, destination luma, destination
/// chroma order. Absent or derived planes do not need a separate owner. These references
/// keep storage alive; they do not grant exclusive access to shared DMA-BUFs.
pub type LegacyImageOwners = [Option<Arc<dyn Send + Sync>>; 4];

pub(super) struct LegacyFlight {
    _owners: LegacyImageOwners,
    failure: Option<LegacyFailure>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LegacyFailure {
    Timeout,
    Hardware,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LegacyPoll {
    Waiting,
    Deadline,
}

impl RgaCore {
    /// Start a legacy operation and retain its storage owners through DMA completion,
    /// even if the waiting task gives up or closes the device file.
    ///
    /// # Safety
    ///
    /// The planes in `op` must be device-accessible ranges in the storage retained
    /// by `owners`. The caller must perform any required cache synchronization and
    /// ensure that software and other devices use the shared storage according to
    /// its aliasing and synchronization contract. This only retains storage.
    pub unsafe fn start_legacy_with_owners(
        &mut self,
        op: &RgaOperation,
        owners: LegacyImageOwners,
    ) -> Result<()> {
        match self.state {
            CoreState::Idle => {}
            CoreState::Offline => return Err(RgaError::Hardware),
            _ => return Err(RgaError::Busy),
        }
        if owners[2].is_none() || (!matches!(op, RgaOperation::Fill { .. }) && owners[0].is_none())
        {
            return Err(RgaError::Invalid);
        }
        op.validate()?;
        self.backend.supports(op)?;
        // SAFETY: Idle rules out outstanding commands. The caller guarantees
        // device-accessible, synchronized planes in `owners`, which are live
        // at publication. Submission cannot fail after publication, and the
        // flight and backend then retain image and command storage until stop.
        unsafe { self.backend.submit(op)? };
        self.legacy = Some(LegacyFlight {
            _owners: owners,
            failure: None,
        });
        self.state = CoreState::Running;
        Ok(())
    }

    /// Poll and settle the active legacy operation, leaving DMA retained on error.
    /// Returns `Busy` without touching hardware if there is no active legacy operation.
    pub fn finish(&mut self) -> RgaStatus {
        self.poll_legacy(LegacyPoll::Waiting)
    }

    /// Take one final sample at the deadline and quarantine a still-busy legacy
    /// command. Does not clear status or touch the reset register on failure.
    pub fn timeout_legacy(&mut self) -> RgaStatus {
        self.poll_legacy(LegacyPoll::Deadline)
    }

    fn poll_legacy(&mut self, phase: LegacyPoll) -> RgaStatus {
        self.service_legacy(phase, |backend| (backend.poll(), ()))
            .map_or(RgaStatus::Busy, |(status, ())| status)
    }

    pub(super) fn poll_legacy_with_diag(
        &mut self,
        phase: LegacyPoll,
    ) -> Option<(RgaStatus, RgaDiag)> {
        self.service_legacy(phase, |backend| backend.poll_with_diag())
    }

    fn service_legacy<T>(
        &mut self,
        phase: LegacyPoll,
        sample: impl FnOnce(&dyn RgaBackend) -> (RgaStatus, T),
    ) -> Option<(RgaStatus, T)> {
        if self.state != CoreState::Running || self.legacy.is_none() {
            return None;
        }
        let (status, snapshot) = sample(self.backend.as_ref());
        match status {
            RgaStatus::Done => self.complete_legacy(),
            RgaStatus::Error => self.quarantine_legacy(LegacyFailure::Hardware),
            RgaStatus::Busy if phase == LegacyPoll::Deadline => {
                self.quarantine_legacy(LegacyFailure::Timeout);
            }
            RgaStatus::Busy => {}
        }
        Some((status, snapshot))
    }

    /// Reap a timed-out operation only on a clean all-command-finished flag
    /// from that same launch. A faulted command requires a platform stop proof.
    /// A late completion reopens the core, but does not change the ioctl result.
    pub fn reap_timed_out_legacy(&mut self) -> bool {
        let Some(flight) = &mut self.legacy else {
            return false;
        };
        if flight.failure != Some(LegacyFailure::Timeout) {
            return false;
        }
        match self.backend.poll() {
            RgaStatus::Done => {
                self.complete_legacy();
                true
            }
            RgaStatus::Error => {
                flight.failure = Some(LegacyFailure::Hardware);
                false
            }
            RgaStatus::Busy => false,
        }
    }

    /// Release a quarantined legacy operation after a platform-proven stop.
    /// Leaves the core offline and does not access registers, which may no longer
    /// be powered. Call before tearing down the driver binding.
    ///
    /// # Safety
    ///
    /// All DMA from this core's quarantined command, including command fetch
    /// and already-issued bus transactions, must have permanently ended. An
    /// error interrupt, elapsed deadline or a reset request is not a stop proof.
    pub unsafe fn retire_legacy_after_stop(&mut self) {
        if self.legacy.as_ref().is_some_and(|f| f.failure.is_some()) {
            self.legacy = None;
        }
    }

    /// Reset an idle core. For a running legacy command, settle or quarantine
    /// it first; a reset request by itself cannot release its storage.
    pub fn recover(&mut self) -> Result<()> {
        if self.state == CoreState::Running {
            self.timeout_legacy();
        }
        if self.state != CoreState::Idle {
            return Err(RgaError::Busy);
        }
        self.state = CoreState::Recovering;
        let result = self.backend.reset();
        self.state = if result.is_ok() {
            CoreState::Idle
        } else {
            CoreState::Offline
        };
        result
    }

    fn quarantine_legacy(&mut self, failure: LegacyFailure) {
        if let Some(flight) = &mut self.legacy {
            flight.failure = Some(failure);
            self.state = CoreState::Offline;
        }
    }

    fn complete_legacy(&mut self) {
        // Only a clean RGA2 all-command-finished flag reaches this path.
        self.backend.ack();
        fence(Ordering::SeqCst);
        self.legacy = None;
        self.state = CoreState::Idle;
    }
}

impl Drop for RgaCore {
    fn drop(&mut self) {
        if let Some(flight) = self.legacy.take() {
            // Losing the binding is not a stop proof. Preserve the backing
            // and the backend's command buffer rather than freeing DMA targets.
            // A platform with a stop protocol must retire before unbinding.
            forget(flight);
        } else {
            // SAFETY: this is the sole destructor of the backend. No legacy
            // command can still fetch its command buffer. Native blits own
            // their command storage separately in their access pool.
            unsafe { ManuallyDrop::drop(&mut self.backend) };
        }
    }
}
