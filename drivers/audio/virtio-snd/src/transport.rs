//! Device lifecycle and preallocated IRQ-to-owner publication.

use alloc::{boxed::Box, sync::Arc};
use core::{
    mem,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use ax_virtio_transport::{Device, Error as VirtioError, Interrupt, InterruptStatus};
use dma_api::DeviceDma;
use rdif_audio::{
    Error, GroupMask, HardIrq, IrqAck,
    locking::{AudioLocks, TaskMutex},
};

use crate::{CAPTURE_GROUP, PLAYBACK_GROUP, queue::QueueStorage};

const IRQ_ACTIVE: u8 = 1;
const IRQ_CLOSED: u8 = 2;

#[derive(Clone, Copy)]
pub(crate) enum QueueIndex {
    Control,
    Event,
    Tx,
    Rx,
}

pub(crate) struct Shared<L: AudioLocks> {
    pub signals: Signals,
    lifecycle: L::Mutex<Lifecycle>,
}

struct Lifecycle {
    device: Option<Device>,
    mask_irq: Box<dyn FnMut(bool) -> Result<(), Error> + Send>,
    unmasked: bool,
    irq_detached: bool,
    reset: Reset,
    retired: [Option<Box<QueueStorage>>; 4],
}

#[derive(Clone, Copy)]
enum Reset {
    Pending,
    Confirmed,
    Unconfirmed,
}

impl<L: AudioLocks> Shared<L> {
    pub(crate) fn new(
        device: Device,
        mask_irq: impl FnMut(bool) -> Result<(), Error> + Send + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            signals: Signals::new(),
            lifecycle: L::Mutex::new(Lifecycle {
                device: Some(device),
                mask_irq: Box::new(mask_irq),
                unmasked: false,
                irq_detached: false,
                reset: Reset::Pending,
                retired: Default::default(),
            }),
        })
    }

    pub(crate) fn negotiate(&self) -> Result<u32, Error> {
        let mut owner = self.lifecycle.lock();
        // Sound uses modern split rings with coherent untranslated DMA and no
        // optional transport or PCM features.
        if owner.device().legacy() {
            return Err(Error::Unsupported);
        }
        match owner.device_mut().negotiate(0, 0) {
            Ok(_) => {}
            Err(VirtioError::ResetTimeout) => {
                owner.reset = Reset::Unconfirmed;
                return Err(Error::ShutdownUnconfirmed);
            }
            Err(error) => return Err(map_error(error)),
        }
        owner
            .device()
            .read_consistent(|device| device.read_u32(4))
            .map_err(map_error)
    }

    pub(crate) fn setup_queue(
        &self,
        dma: &DeviceDma,
        index: QueueIndex,
        slots: usize,
    ) -> Result<Box<QueueStorage>, Error> {
        QueueStorage::new(self.lifecycle.lock().device_mut(), dma, index, slots).map(Box::new)
    }

    pub(crate) fn finish(&self) -> Result<(), Error> {
        self.lifecycle
            .lock()
            .device_mut()
            .finish()
            .map_err(map_error)
    }

    pub(crate) fn check_status(&self) -> Result<(), Error> {
        self.signals.ensure_live()?;
        if self.lifecycle.lock().device().needs_reset() {
            self.signals.close();
            return Err(Error::Device);
        }
        Ok(())
    }

    pub(crate) fn take_irq(self: &Arc<Self>) -> Result<Irq<L>, Error> {
        let interrupt = self
            .lifecycle
            .lock()
            .device_mut()
            .take_interrupt()
            .map_err(map_error)?;
        Ok(Irq {
            interrupt,
            shared: Arc::clone(self),
        })
    }

    pub(crate) fn enable_irqs(&self) -> Result<(), Error> {
        let mut owner = self.lifecycle.lock();
        self.signals.ensure_live()?;
        if !owner.unmasked {
            // Treat even a failed unmask as potentially having enabled delivery.
            owner.unmasked = true;
            if let Err(error) = (owner.mask_irq)(false) {
                self.signals.close();
                return Err(error);
            }
        }
        Ok(())
    }

    pub(crate) fn quiesce(&self) -> Result<(), Error> {
        self.signals.close();
        self.lifecycle.lock().mask()?;
        self.signals.close_irq();
        Ok(())
    }

    pub(crate) fn fail(&self, cause: Error) -> Error {
        match self.reset() {
            Ok(()) | Err(Error::Busy) => cause,
            Err(error) => error,
        }
    }

    pub(crate) fn reset(&self) -> Result<(), Error> {
        self.signals.close();
        let mut owner = self.lifecycle.lock();
        self.stop(&mut owner)
    }

    pub(crate) fn retire_queue(&self, index: QueueIndex, storage: Box<QueueStorage>) {
        self.signals.close();
        let mut owner = self.lifecycle.lock();
        owner.retired[index as usize] = Some(storage);
        let _ = self.stop(&mut owner);
    }

    fn detach_irq(&self) {
        self.signals.close();
        let mut owner = self.lifecycle.lock();
        let _ = owner.mask();
        self.signals.close_irq();
        // The platform has removed and synchronized this endpoint.
        owner.irq_detached = true;
        if owner.retired.iter().any(Option::is_some) {
            let _ = owner.reset();
        }
    }

    fn stop(&self, owner: &mut Lifecycle) -> Result<(), Error> {
        if owner.mask().is_err() && !owner.irq_detached {
            // Still acknowledge a possibly asserted line, but publish no work.
            return Err(Error::Busy);
        }
        // Once closed, no new callback can access the ISR even if the platform
        // IRQ action is still registered. Defer reset if the last ack is active.
        if !self.signals.close_irq() {
            return Err(Error::Busy);
        }
        owner.reset()
    }
}

impl Lifecycle {
    fn device(&self) -> &Device {
        self.device.as_ref().unwrap()
    }

    fn device_mut(&mut self) -> &mut Device {
        self.device.as_mut().unwrap()
    }

    fn mask(&mut self) -> Result<(), Error> {
        if self.unmasked {
            (self.mask_irq)(true)?;
            self.unmasked = false;
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), Error> {
        match self.reset {
            Reset::Confirmed => {}
            Reset::Unconfirmed => return Err(Error::ShutdownUnconfirmed),
            Reset::Pending => {
                if self.device_mut().reset().is_err() {
                    self.reset = Reset::Unconfirmed;
                    return Err(Error::ShutdownUnconfirmed);
                }
                self.reset = Reset::Confirmed;
            }
        }
        self.retired = Default::default();
        Ok(())
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        // The last owner cannot disappear while the IRQ or a queue is live.
        let _ = self.mask();
        if self.reset().is_err() {
            mem::forget(self.device.take());
            mem::forget(mem::take(&mut self.retired));
        }
    }
}

pub(crate) struct Irq<L: AudioLocks> {
    interrupt: Interrupt,
    shared: Arc<Shared<L>>,
}

impl<L: AudioLocks> HardIrq for Irq<L> {
    fn ack(&mut self) -> IrqAck {
        let signals = &self.shared.signals;
        if !signals.enter_irq() {
            return IrqAck::NONE;
        }
        let result = signals.publish_interrupt(self.interrupt.ack());
        signals.leave_irq();
        result
    }
}

impl<L: AudioLocks> Drop for Irq<L> {
    fn drop(&mut self) {
        self.shared.detach_irq();
    }
}

pub(crate) struct Signals {
    live: AtomicBool,
    irq: AtomicU8,
    work: [AtomicBool; 4],
    kicks: [AtomicBool; 2],
    config_changed: AtomicBool,
}

impl Signals {
    fn new() -> Self {
        Self {
            live: AtomicBool::new(true),
            irq: AtomicU8::new(0),
            work: Default::default(),
            kicks: Default::default(),
            config_changed: AtomicBool::new(false),
        }
    }

    pub(crate) fn ensure_live(&self) -> Result<(), Error> {
        if !self.live.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        Ok(())
    }

    pub(crate) fn close(&self) {
        self.live.store(false, Ordering::Release);
    }

    fn close_irq(&self) -> bool {
        self.irq.fetch_or(IRQ_CLOSED, Ordering::AcqRel) & IRQ_ACTIVE == 0
    }

    fn enter_irq(&self) -> bool {
        self.irq
            .compare_exchange(0, IRQ_ACTIVE, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    fn publish_interrupt(&self, status: InterruptStatus) -> IrqAck {
        if status.is_empty() {
            return IrqAck::NONE;
        }
        let mut ack = IrqAck {
            handled: true,
            ..IrqAck::NONE
        };
        if self.ensure_live().is_err() {
            return ack;
        }
        if status.contains(InterruptStatus::QUEUE_INTERRUPT) {
            // A shared queue bit does not identify which queue has progressed.
            for work in &self.work {
                work.store(true, Ordering::Release);
            }
            ack.control_work = true;
            ack.groups = GroupMask::for_group(PLAYBACK_GROUP)
                .unwrap_or_default()
                .union(GroupMask::for_group(CAPTURE_GROUP).unwrap_or_default());
        }
        if status.contains(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT) {
            self.config_changed.store(true, Ordering::Release);
            ack.control_work = true;
        }
        ack
    }

    fn leave_irq(&self) {
        self.irq.fetch_and(!IRQ_ACTIVE, Ordering::Release);
    }

    pub(crate) fn take(&self, queue: QueueIndex) -> bool {
        self.work[queue as usize].swap(false, Ordering::AcqRel)
    }

    // A software kick can start data submission but does not authorize reclaim.
    pub(crate) fn kick(&self, queue: QueueIndex) {
        self.kicks[queue as usize - QueueIndex::Tx as usize].store(true, Ordering::Release);
    }

    pub(crate) fn take_kick(&self, queue: QueueIndex) -> bool {
        self.kicks[queue as usize - QueueIndex::Tx as usize].swap(false, Ordering::AcqRel)
    }

    pub(crate) fn take_config_change(&self) -> bool {
        self.config_changed.swap(false, Ordering::AcqRel)
    }
}

pub(crate) fn map_error(error: VirtioError) -> Error {
    match error {
        VirtioError::Unsupported | VirtioError::FeaturesRejected => Error::Unsupported,
        VirtioError::DmaError => Error::NoMemory,
        VirtioError::ResetTimeout => Error::ShutdownUnconfirmed,
        _ => Error::Device,
    }
}
