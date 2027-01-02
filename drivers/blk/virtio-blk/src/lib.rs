//! VirtIO block frontend with separate control, interrupt and queue owners.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod queue;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use alloc::{boxed::Box, sync::Arc, vec};
use core::{
    sync::atomic::{AtomicU8, Ordering},
    time::Duration,
};

use ax_virtio_transport::{Device, DeviceType, Error, Interrupt, InterruptStatus};
use dma_api::{DeviceDma, DmaCoherency, DmaDomainId};
use rdif_block::{
    BlkError, BlockController, ControlEvent, ControllerEvent, ControllerState, ControllerUpdate,
    DeviceInfo, DriverGeneric, HardIrqHandler, IrqAck, IrqEndpoint, IrqQueueMask,
};

use self::queue::BlockQueue;

const SECTOR_SIZE: usize = 512;
const READ_ONLY: u64 = 1 << 5;
const FLUSH: u64 = 1 << 9;
const RESET_RETRY_DELAY: Duration = Duration::from_millis(1);

/// Control owner for one VirtIO block device.
///
/// Start transfers the bootstrap queue and IRQ source to independent owners.
/// The caller registers the IRQ endpoint before exposing the queue for I/O,
/// and synchronizes its callback before releasing the IRQ registration.
pub struct Block {
    device: Device,
    info: DeviceInfo,
    lifecycle: Arc<Lifecycle>,
    queue: Option<BlockQueue>,
    irq: Option<BlockIrq>,
    started: bool,
}

impl Block {
    /// Negotiates the block protocol and prepares one queue without submitting I/O.
    ///
    /// # Safety
    /// `device` must be the uniquely owned live function for which `dma` was
    /// bound. For modern devices the binding must expose guest-physical RAM
    /// addresses: this driver does not negotiate ACCESS_PLATFORM. For legacy
    /// devices the binding must describe the DMA addresses of that transport.
    /// No external driver may reset or reprogram the function while it is owned
    /// by this controller or its associated endpoints.
    pub unsafe fn new(mut device: Device, dma: DeviceDma) -> Result<Self, Error> {
        if device.device_type() != DeviceType::Block {
            return Err(Error::InvalidDevice);
        }
        if dma.info().coherency() != DmaCoherency::Coherent
            || dma.info().domain() != DmaDomainId::Direct
        {
            return Err(Error::Unsupported);
        }
        let features = device.negotiate(READ_ONLY | FLUSH, 0)?;
        let lifecycle = Arc::new(Lifecycle::default());
        let (info, irq, queue) = match Self::prepare(&mut device, dma, features, &lifecycle) {
            Ok(parts) => parts,
            Err(error) => {
                // Nothing was published if queue preparation failed.
                let _ = device.reset();
                return Err(error);
            }
        };
        if let Err(error) = device.finish() {
            // The ring addresses were already visible. A failed DRIVER_OK
            // transition is not a stop proof; the queue quarantines its DMA
            // backing unless this reset is confirmed.
            device.reset()?;
            lifecycle.confirm_stopped();
            return Err(error);
        }
        Ok(Self {
            device,
            info,
            lifecycle,
            queue: Some(queue),
            irq: Some(irq),
            started: false,
        })
    }

    fn prepare(
        device: &mut Device,
        dma: DeviceDma,
        features: u64,
        lifecycle: &Arc<Lifecycle>,
    ) -> Result<(DeviceInfo, BlockIrq, BlockQueue), Error> {
        let capacity = device.read_consistent(|device| {
            let lo = device.read_u32(0)?;
            let hi = device.read_u32(4)?;
            Ok(u64::from(lo) | (u64::from(hi) << 32))
        })?;
        let mut info = DeviceInfo::new(capacity, SECTOR_SIZE);
        info.read_only = features & READ_ONLY != 0;
        info.name = Some("virtio-blk");
        let irq = BlockIrq(device.take_interrupt()?);
        let queue = BlockQueue::new(device, info, features & FLUSH != 0, dma, lifecycle)?;
        Ok((info, irq, queue))
    }
}

impl DriverGeneric for Block {
    fn name(&self) -> &str {
        "virtio-blk"
    }
}

impl BlockController for Block {
    fn device_info(&self) -> DeviceInfo {
        self.info
    }

    fn max_io_queues(&self) -> usize {
        1
    }

    fn advance(&mut self, event: ControllerEvent) -> Result<ControllerUpdate, BlkError> {
        match event {
            ControllerEvent::Start { target_queues } if target_queues > 0 && !self.started => {
                self.start()
            }
            ControllerEvent::OnlineSmp { .. } | ControllerEvent::Rearm { source_id: 0 }
                if self.started =>
            {
                self.ready()
            }
            ControllerEvent::Irq(event) if self.started => {
                if event.bits() & u64::from(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT.bits())
                    != 0
                {
                    // The runtime freezes geometry once the queue goes online.
                    // An unsupported live change must not use stale capacity.
                    return self.stop();
                }
                self.ready()
            }
            ControllerEvent::QuiesceIrqs
            | ControllerEvent::Watchdog { .. }
            | ControllerEvent::Shutdown => self.stop(),
            ControllerEvent::RegisterRetry if self.lifecycle.stopping() => self.stop(),
            _ => Err(BlkError::InvalidRequest),
        }
    }
}

impl Block {
    fn start(&mut self) -> Result<ControllerUpdate, BlkError> {
        self.lifecycle.ensure_running()?;
        if self.device.needs_reset() {
            return Err(BlkError::Io);
        }
        let queue = self.queue.take().ok_or(BlkError::InvalidRequest)?;
        let irq = self.irq.take().ok_or(BlkError::InvalidRequest)?;
        self.started = true;
        let endpoint = IrqEndpoint::new(0, IrqQueueMask::from_queue(0), Box::new(irq));
        Ok(ControllerUpdate::with_resources(
            ControllerState::Ready,
            vec![Box::new(queue)],
            vec![endpoint],
        )
        .with_device_info(self.info))
    }

    fn ready(&mut self) -> Result<ControllerUpdate, BlkError> {
        if self.device.needs_reset() {
            return self.stop();
        }
        self.lifecycle.ensure_running()?;
        Ok(ControllerUpdate::state(ControllerState::Ready))
    }

    fn stop(&mut self) -> Result<ControllerUpdate, BlkError> {
        self.started = false;
        let state = if self.lifecycle.stopped() {
            ControllerState::Shutdown
        } else if self.lifecycle.begin_stop() {
            self.device.request_reset();
            if self.device.reset_complete() {
                self.lifecycle.confirm_stopped();
                ControllerState::Shutdown
            } else {
                reset_pending()
            }
        } else {
            reset_pending()
        };
        Ok(ControllerUpdate::state(state))
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // One bounded attempt. The queue independently checks the stop proof
        // when it returns or quarantines backing.
        let _ = self.stop();
    }
}

fn reset_pending() -> ControllerState {
    ControllerState::RegisterPending {
        retry_after: RESET_RETRY_DELAY,
    }
}

struct BlockIrq(Interrupt);

impl HardIrqHandler for BlockIrq {
    fn ack(&mut self) -> IrqAck {
        let status = self.0.ack();
        if status.is_empty() {
            return IrqAck::spurious(0);
        }
        IrqAck::cleared(
            if status.contains(InterruptStatus::QUEUE_INTERRUPT) {
                IrqQueueMask::from_queue(0)
            } else {
                IrqQueueMask::none()
            },
            ControlEvent::new(
                0,
                u64::from((status & InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT).bits()),
            ),
        )
    }
}

// The queue can finish an operation already in progress, but the control
// owner must not reset until that operation leaves. Neither owner waits for
// the other or borrows its endpoint, and the IRQ path does not touch this gate.
const ACTIVE: u8 = 1;
const STOPPING: u8 = 2;
const STOPPED: u8 = 4;

#[derive(Default)]
struct Lifecycle(AtomicU8);

impl Lifecycle {
    fn ensure_running(&self) -> Result<(), BlkError> {
        if self.0.load(Ordering::Acquire) & STOPPING == 0 {
            Ok(())
        } else {
            Err(BlkError::Io)
        }
    }

    fn enter(&self) -> Result<QueueOperation<'_>, BlkError> {
        self.0
            .compare_exchange(0, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| QueueOperation { lifecycle: self })
            .map_err(|_| BlkError::Io)
    }

    fn begin_stop(&self) -> bool {
        self.0.fetch_or(STOPPING, Ordering::AcqRel) & ACTIVE == 0
    }

    fn stopping(&self) -> bool {
        self.0.load(Ordering::Acquire) & (STOPPING | STOPPED) == STOPPING
    }

    fn confirm_stopped(&self) {
        self.0.store(STOPPING | STOPPED, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire) & STOPPED != 0
    }
}

struct QueueOperation<'a> {
    lifecycle: &'a Lifecycle,
}

impl Drop for QueueOperation<'_> {
    fn drop(&mut self) {
        self.lifecycle.0.fetch_and(!ACTIVE, Ordering::Release);
    }
}
