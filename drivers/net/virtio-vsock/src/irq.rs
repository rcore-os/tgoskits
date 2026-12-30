//! VirtIO interrupt acknowledgement and the queue worker's sleep boundary.
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicU8, Ordering};

use ax_virtio_queue::{RegisterLock, confirm_reset};
use rdif_vsock::{
    VsockError, VsockHardIrqResult, VsockIrqEndpoints, VsockPollIrqControl, VsockRearmResult,
};
use virtio_drivers::transport::Transport;

const POLLING: u8 = 1;
const PENDING: u8 = 2;
const STOPPED: u8 = 4;

pub(super) struct Irq<L> {
    pub registers: L,
    // One atomic orders publishing work against leaving the poll loop. An IRQ
    // either sees an idle worker and schedules it, or prevents the idle CAS.
    state: AtomicU8,
}

impl<L: RegisterLock<State: Transport>> Irq<L> {
    pub fn new(transport: L::State) -> Self {
        Self {
            registers: L::new(transport),
            state: AtomicU8::new(0),
        }
    }

    pub fn endpoints(
        self: &Arc<Self>,
        set_irq: impl FnMut(bool) + Send + 'static,
    ) -> VsockIrqEndpoints
    where
        L: Send + Sync + 'static,
    {
        let irq = Arc::clone(self);
        VsockIrqEndpoints {
            hard_irq: Box::new(move || irq.handle_irq()),
            control: Box::new(Control {
                irq: Arc::clone(self),
                set_irq,
                enabled: false,
            }),
        }
    }

    fn handle_irq(&self) -> VsockHardIrqResult {
        let ack = self.registers.try_with(Transport::ack_interrupt);
        if ack.is_some_and(|isr| isr.is_empty()) {
            return VsockHardIrqResult::Spurious;
        }
        let previous = self.state.fetch_or(PENDING, Ordering::AcqRel);
        if previous & STOPPED != 0 {
            VsockHardIrqResult::Handled
        } else if ack.is_none() {
            // Another CPU owns the registers. The next quiesce acknowledges
            // the device before the worker inspects any completion.
            VsockHardIrqResult::ProbeDeferred
        } else if previous & POLLING != 0 {
            VsockHardIrqResult::Handled
        } else {
            VsockHardIrqResult::Schedule
        }
    }

    pub fn shutdown(&self) -> Result<(), VsockError> {
        self.registers.with(|transport| {
            let old = self.state.fetch_or(STOPPED, Ordering::AcqRel);
            if transport.get_status().is_empty() {
                return Ok(());
            }
            if old & STOPPED != 0 {
                return Err(VsockError::NotAvailable);
            }
            let _ = transport.ack_interrupt();
            // PCI queue_unset is a no-op. DMA lives until reset is confirmed.
            confirm_reset(transport).map_err(|_| VsockError::NotAvailable)
        })
    }
}

struct Control<L, F: FnMut(bool)> {
    irq: Arc<Irq<L>>,
    set_irq: F,
    enabled: bool,
}

impl<L, F: FnMut(bool)> Control<L, F> {
    fn mask(&mut self) {
        if self.enabled {
            (self.set_irq)(false);
            self.enabled = false;
        }
    }
}

impl<L, F: FnMut(bool)> Drop for Control<L, F> {
    fn drop(&mut self) {
        self.mask();
    }
}

impl<L: RegisterLock<State: Transport> + Send + Sync, F: FnMut(bool) + Send> VsockPollIrqControl
    for Control<L, F>
{
    fn quiesce(&mut self) -> Result<(), VsockError> {
        // Work published before this point is covered by the upcoming drain.
        self.irq
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                (old & STOPPED == 0).then_some(POLLING)
            })
            .map_err(|_| VsockError::NotAvailable)?;
        let _ = self.irq.registers.with(Transport::ack_interrupt);
        Ok(())
    }

    fn rearm_and_check(&mut self) -> Result<VsockRearmResult, VsockError> {
        if self.irq.state.load(Ordering::Acquire) & STOPPED != 0 {
            return Err(VsockError::NotAvailable);
        }
        // The handler has been installed. Unmask before the final ISR read.
        if !self.enabled {
            (self.set_irq)(true);
            self.enabled = true;
        }
        let seen = self.irq.state.fetch_and(!PENDING, Ordering::AcqRel);
        let interrupt = self.irq.registers.with(Transport::ack_interrupt);
        if seen & PENDING != 0 || !interrupt.is_empty() {
            return Ok(VsockRearmResult::WorkPending);
        }
        match self
            .irq
            .state
            .compare_exchange(POLLING, 0, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(VsockRearmResult::Idle),
            Err(state) if state & STOPPED != 0 => Err(VsockError::NotAvailable),
            Err(_) => Ok(VsockRearmResult::WorkPending),
        }
    }

    fn shutdown(&mut self) -> Result<(), VsockError> {
        self.mask();
        self.irq.shutdown()
    }
}

#[cfg(test)]
mod tests;
