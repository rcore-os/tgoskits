//! Lifetime of an MMU-off legacy command, separate from the mapped blit pool.

use alloc::sync::Arc;
use core::{
    mem::{ManuallyDrop, forget},
    sync::atomic::{Ordering, fence},
};

use crate::{
    CoreState, RgaCore,
    backend::RgaStatus,
    error::{Result, RgaError},
    operation::RgaOperation,
};

/// Storage owners for the legacy command's source/destination luma and chroma
/// planes. Absent or derived planes do not need a separate owner. These references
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

impl RgaCore {
    /// Start a legacy bring-up operation whose buffers are managed by the caller.
    pub fn start(&mut self, op: &RgaOperation) -> Result<()> {
        self.start_legacy(op, [None, None, None, None])
    }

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
        self.start_legacy(op, owners)
    }

    fn start_legacy(&mut self, op: &RgaOperation, owners: LegacyImageOwners) -> Result<()> {
        match self.state {
            CoreState::Idle => {}
            CoreState::Offline => return Err(RgaError::Hardware),
            _ => return Err(RgaError::Busy),
        }
        op.validate()?;
        self.backend.supports(op)?;
        // `owners` is already live at publication. The backend cannot return an
        // error after publication, so a rejected request never occupies the slot.
        self.backend.submit(op)?;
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
        if self.state != CoreState::Running || self.legacy.is_none() {
            return RgaStatus::Busy;
        }
        let status = self.backend.poll();
        match status {
            RgaStatus::Done => self.complete_legacy(),
            RgaStatus::Error => self.quarantine_legacy(LegacyFailure::Hardware),
            RgaStatus::Busy => {}
        }
        status
    }

    /// Take one final sample at the deadline and quarantine a still-busy legacy
    /// command. Does not clear status or touch the reset register on failure.
    pub fn timeout_legacy(&mut self) -> RgaStatus {
        let status = self.finish();
        if status == RgaStatus::Busy && self.state == CoreState::Running {
            self.quarantine_legacy(LegacyFailure::Timeout);
        }
        status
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
