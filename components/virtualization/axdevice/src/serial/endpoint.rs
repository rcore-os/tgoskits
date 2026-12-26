//! Shared host-stream and IRQ endpoint for virtual UART register models.

use alloc::sync::Arc;

use ax_sync::Mutex;
use axdevice_base::{DeviceError, DeviceId, DeviceResult, IrqLine};

use super::SerialBackend;

pub(super) const RX_POLL_BUFFER_SIZE: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollState {
    Running,
    Suspended,
    Stopped,
}

/// The worker may coalesce register writes, but must preserve a low level
/// between two assertions. Otherwise a controller that already latched the
/// first assertion cannot observe the next one.
pub(super) enum IrqUpdate {
    Low,
    High,
    Reassert,
}

impl IrqUpdate {
    pub(super) fn sample(asserted: bool, lowered: &mut bool) -> Self {
        match (asserted, core::mem::take(lowered)) {
            (false, _) => Self::Low,
            (true, false) => Self::High,
            (true, true) => Self::Reassert,
        }
    }
}

pub(super) struct SerialEndpoint {
    backend: Arc<dyn SerialBackend>,
    irq: IrqLine,
    poll_state: Mutex<PollState>,
    irq_operation: &'static str,
    work: Option<(DeviceId, Arc<dyn crate::WorkAccessPort>)>,
}

impl SerialEndpoint {
    pub(super) fn new(
        backend: Arc<dyn SerialBackend>,
        irq: IrqLine,
        irq_operation: &'static str,
    ) -> Self {
        Self {
            backend,
            irq,
            poll_state: Mutex::new_initialized(PollState::Running),
            irq_operation,
            work: None,
        }
    }

    pub(super) fn while_running(&self, poll: impl FnOnce() -> DeviceResult) -> DeviceResult {
        let control = self.poll_state.lock();
        if *control == PollState::Running {
            poll()
        } else {
            Ok(())
        }
    }

    pub(super) fn reset(&self, reset: impl FnOnce()) -> DeviceResult {
        let _control = self.poll_state.lock();
        reset();
        self.refresh_irq(|| IrqUpdate::Low)
    }

    pub(super) fn suspend(&self, stopping: bool) {
        let mut control = self.poll_state.lock();
        if stopping {
            *control = PollState::Stopped;
        } else if *control != PollState::Stopped {
            *control = PollState::Suspended;
        }
    }

    pub(super) fn resume(&self) -> DeviceResult {
        let mut control = self.poll_state.lock();
        if *control == PollState::Stopped {
            return Ok(());
        }
        *control = PollState::Running;
        drop(control);
        self.notify()
    }

    pub(super) fn attach_work(&mut self, work: Option<(DeviceId, Arc<dyn crate::WorkAccessPort>)>) {
        self.work = work;
    }

    /// Publishes work after dropping the register-state guard.
    pub(super) fn notify(&self) -> DeviceResult {
        if !self.backend.notify_poller()
            && let Some((id, work)) = &self.work
        {
            work.notify_work(*id).map_err(DeviceError::from)?;
        }
        Ok(())
    }

    /// Reads only the capacity reserved by the UART, then publishes its IRQ.
    pub(super) fn poll_rx(
        &self,
        capacity: usize,
        receive: impl FnOnce(&[u8]),
        irq_level: impl FnOnce() -> IrqUpdate,
    ) -> DeviceResult {
        let mut completion = RxCompletion(Some(receive));
        let mut bytes = [0; RX_POLL_BUFFER_SIZE];
        let capacity = capacity.min(bytes.len());
        let count = self.backend.try_read(&mut bytes[..capacity]).min(capacity);
        completion.finish(&bytes[..count]);
        self.refresh_irq(irq_level)
    }

    pub(super) fn try_write(&self, bytes: &[u8]) -> usize {
        self.backend.try_write(bytes).min(bytes.len())
    }

    pub(super) fn refresh_irq(&self, irq_level: impl FnOnce() -> IrqUpdate) -> DeviceResult {
        // The task-side poll gate serializes controller publication. MMIO
        // never enters this gate or reaches a controller sink.
        let result = match irq_level() {
            IrqUpdate::Low => self.irq.deassert(),
            IrqUpdate::High => self.irq.assert(),
            IrqUpdate::Reassert => self.irq.deassert().and_then(|()| self.irq.assert()),
        };
        result.map_err(|error| DeviceError::Backend {
            operation: self.irq_operation,
            detail: alloc::format!("{error}"),
        })
    }
}

/// Releases the RX reservation if a host backend unwinds before completion.
struct RxCompletion<F: FnOnce(&[u8])>(Option<F>);

impl<F: FnOnce(&[u8])> RxCompletion<F> {
    fn finish(&mut self, bytes: &[u8]) {
        self.0.take().expect("RX completion is consumed once")(bytes)
    }
}

impl<F: FnOnce(&[u8])> Drop for RxCompletion<F> {
    fn drop(&mut self) {
        if let Some(receive) = self.0.take() {
            receive(&[]);
        }
    }
}
