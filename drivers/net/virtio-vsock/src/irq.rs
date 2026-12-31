//! VirtIO interrupt acknowledgement and the queue worker's sleep boundary.
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicU8, Ordering};

use ax_virtio_queue::{RegisterLock, reset_complete};
use rdif_vsock::{
    VsockError, VsockHardIrqResult, VsockIrqEndpoints, VsockPollIrqControl, VsockRearmResult,
};
use virtio_drivers::transport::{DeviceStatus, Transport};

fn ack_live(
    transport: &mut impl Transport,
) -> Result<virtio_drivers::transport::InterruptStatus, VsockError> {
    let status = transport.get_status();
    if !status.contains(DeviceStatus::DRIVER_OK)
        || status.intersects(DeviceStatus::FAILED | DeviceStatus::DEVICE_NEEDS_RESET)
        || !DeviceStatus::all().contains(status)
    {
        return Err(VsockError::NotAvailable);
    }
    Ok(transport.ack_interrupt())
}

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
        set_irq: impl FnMut(bool) -> bool + Send + 'static,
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
            // A single owner starts reset once. Subsequent calls only poll,
            // so the owner can yield without holding the register lock.
            if old & STOPPED == 0 {
                if reset_complete(transport).map_err(|_| VsockError::NotAvailable)? {
                    return Ok(());
                }
                // A failed device must still be reset before releasing queues.
                let _ = transport.ack_interrupt();
                transport.set_status(DeviceStatus::empty());
            }
            if reset_complete(transport).map_err(|_| VsockError::NotAvailable)? {
                Ok(())
            } else {
                Err(VsockError::Retry)
            }
        })
    }
}

struct Control<L, F: FnMut(bool) -> bool> {
    irq: Arc<Irq<L>>,
    set_irq: F,
    enabled: bool,
}

impl<L, F: FnMut(bool) -> bool> Control<L, F> {
    fn disable(&mut self) -> Result<(), VsockError> {
        if self.enabled {
            if !(self.set_irq)(false) {
                return Err(VsockError::NotAvailable);
            }
            self.enabled = false;
        }
        Ok(())
    }
}

impl<L, F: FnMut(bool) -> bool> Drop for Control<L, F> {
    fn drop(&mut self) {
        let _ = self.disable();
    }
}

impl<L: RegisterLock<State: Transport> + Send + Sync, F: FnMut(bool) -> bool + Send>
    VsockPollIrqControl for Control<L, F>
{
    fn quiesce(&mut self) -> Result<(), VsockError> {
        // Work published before this point is covered by the upcoming drain.
        self.irq
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                (old & STOPPED == 0).then_some(POLLING)
            })
            .map_err(|_| VsockError::NotAvailable)?;
        self.irq.registers.with(ack_live)?;
        Ok(())
    }

    fn rearm_and_check(&mut self) -> Result<VsockRearmResult, VsockError> {
        if self.irq.state.load(Ordering::Acquire) & STOPPED != 0 {
            return Err(VsockError::NotAvailable);
        }
        // The handler has been installed. Unmask before the final ISR read.
        if !self.enabled {
            // An unconfirmed enable may still have changed hardware.
            self.enabled = true;
            if !(self.set_irq)(true) {
                return Err(VsockError::NotAvailable);
            }
        }
        let seen = self.irq.state.fetch_and(!PENDING, Ordering::AcqRel);
        let interrupt = self.irq.registers.with(ack_live)?;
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

    fn mask(&mut self) -> Result<(), VsockError> {
        self.disable()
    }

    fn shutdown(&mut self) -> Result<(), VsockError> {
        self.disable()?;
        self.irq.shutdown()
    }
}

#[cfg(test)]
mod tests;
