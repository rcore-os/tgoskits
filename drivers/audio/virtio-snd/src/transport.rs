//! Task-side transport serialization and IRQ-to-owner publication.

use alloc::{boxed::Box, sync::Arc};
use core::{
    hint::spin_loop,
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, Ordering},
};

use rdif_audio::{
    Error, GroupMask, HardIrq, IrqAck,
    locking::{AudioLocks, TaskMutex},
};
use virtio_drivers::{
    device::common::Feature,
    transport::{DeviceStatus, InterruptStatus, Transport},
};

use crate::{
    CAPTURE_GROUP, ConfigurationAccess, PLAYBACK_GROUP,
    pci::Pci,
    queue::{Addresses, SIZE},
};

const RESET_POLLS: usize = 100_000;

#[derive(Clone, Copy)]
pub(crate) enum QueueIndex {
    Control,
    Event,
    Tx,
    Rx,
}

impl QueueIndex {
    const fn number(self) -> u16 {
        self as u16
    }
}

pub(crate) struct Signals {
    live: AtomicBool,
    work: [AtomicBool; 4],
    kicks: [AtomicBool; 2],
    config_changed: AtomicBool,
}

impl Signals {
    fn new() -> Self {
        Self {
            live: AtomicBool::new(true),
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

    pub(crate) fn publish(&self, queue: QueueIndex) {
        self.work[queue as usize].store(true, Ordering::Release);
    }

    pub(crate) fn take(&self, queue: QueueIndex) -> bool {
        self.work[queue as usize].swap(false, Ordering::AcqRel)
    }

    // Control can ask a data owner to submit work before any device IRQ is possible.
    // This publication must not authorize reclaiming the used ring.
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

pub(crate) trait InterruptSource: Send {
    fn ack(&mut self) -> InterruptStatus;
}

pub(crate) struct Irq<I: InterruptSource, L: AudioLocks> {
    pub isr: I,
    pub shared: Arc<Shared<L>>,
}

impl<L: AudioLocks, I: InterruptSource + 'static> HardIrq for Irq<I, L> {
    fn ack(&mut self) -> IrqAck {
        let interrupt = self.isr.ack();
        if interrupt.is_empty() {
            return IrqAck::NONE;
        }
        let mut ack = IrqAck {
            handled: true,
            ..IrqAck::NONE
        };
        let signals = &self.shared.signals;
        if signals.ensure_live().is_err() {
            return ack;
        }
        if interrupt.contains(InterruptStatus::QUEUE_INTERRUPT) {
            // A shared PCI ISR queue bit does not identify a queue. Publish all four
            // local indicators without accessing either DMA memory or task-side locks.
            for queue in [
                QueueIndex::Control,
                QueueIndex::Event,
                QueueIndex::Tx,
                QueueIndex::Rx,
            ] {
                signals.publish(queue);
            }
            ack.control_work = true;
            ack.groups = GroupMask::for_group(PLAYBACK_GROUP)
                .unwrap_or_default()
                .union(GroupMask::for_group(CAPTURE_GROUP).unwrap_or_default());
        }
        if interrupt.contains(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT) {
            signals.config_changed.store(true, Ordering::Release);
            ack.control_work = true;
        }
        ack
    }
}

impl<L: AudioLocks, I: InterruptSource> Drop for Irq<I, L> {
    fn drop(&mut self) {
        // The platform has disabled and synchronized the callback. Serialize INTx
        // masking against task-side unmask and notification before the ISR is lost.
        if self.shared.quiesce().is_err() {
            let _ = self.shared.reset();
        }
    }
}

pub(crate) struct Shared<L: AudioLocks> {
    pub signals: Signals,
    // Task owners serialize short transport operations. IRQ never takes this lock.
    device: L::Mutex<Device>,
}

struct Device {
    transport: ManuallyDrop<Box<dyn TaskTransport>>,
    reset: Reset,
    unmasked: bool,
}

#[derive(Clone, Copy)]
enum Reset {
    Pending,
    Confirmed,
    Unconfirmed,
}

pub(crate) trait TaskTransport: Send {
    fn negotiate(&mut self) -> Result<u32, Error>;
    fn setup_queue(&mut self, index: QueueIndex, addresses: Addresses) -> Result<(), Error>;
    fn driver_ok(&mut self);
    fn status(&self) -> DeviceStatus;
    fn notify(&mut self, index: QueueIndex);
    fn set_irq_mask(&mut self, masked: bool) -> Result<(), Error>;
    fn reset(&mut self) -> bool;
}

impl<L: AudioLocks> Shared<L> {
    pub(crate) fn new(transport: impl TaskTransport + 'static) -> Arc<Self> {
        Arc::new(Self {
            signals: Signals::new(),
            device: L::Mutex::new(Device {
                transport: ManuallyDrop::new(Box::new(transport)),
                reset: Reset::Pending,
                unmasked: false,
            }),
        })
    }

    pub(crate) fn negotiate(&self) -> Result<u32, Error> {
        self.device.lock().transport.negotiate()
    }

    pub(crate) fn setup_queue(&self, index: QueueIndex, addresses: Addresses) -> Result<(), Error> {
        self.device.lock().transport.setup_queue(index, addresses)
    }

    pub(crate) fn driver_ok(&self) {
        self.device.lock().transport.driver_ok();
    }

    pub(crate) fn check_status(&self) -> Result<(), Error> {
        self.signals.ensure_live()?;
        let status = self.device.lock().transport.status();
        if !status.contains(DeviceStatus::DRIVER_OK)
            || status.intersects(DeviceStatus::DEVICE_NEEDS_RESET | DeviceStatus::FAILED)
        {
            self.signals.close();
            return Err(Error::Device);
        }
        Ok(())
    }

    pub(crate) fn notify(&self, index: QueueIndex) -> Result<(), Error> {
        let mut device = self.device.lock();
        self.signals.ensure_live()?;
        device.transport.notify(index);
        Ok(())
    }

    pub(crate) fn enable_irqs(&self) -> Result<(), Error> {
        let mut device = self.device.lock();
        self.signals.ensure_live()?;
        if !device.unmasked {
            device.transport.set_irq_mask(false)?;
            device.unmasked = true;
        }
        Ok(())
    }

    pub(crate) fn quiesce(&self) -> Result<(), Error> {
        self.signals.close();
        let mut device = self.device.lock();
        device.transport.set_irq_mask(true)?;
        device.unmasked = false;
        Ok(())
    }

    pub(crate) fn reset(&self) -> Result<(), Error> {
        self.signals.close();
        self.device.lock().reset()
    }
}

impl Device {
    fn reset(&mut self) -> Result<(), Error> {
        match self.reset {
            Reset::Confirmed => return Ok(()),
            Reset::Unconfirmed => return Err(Error::ShutdownUnconfirmed),
            Reset::Pending => {}
        }
        let _ = self.transport.set_irq_mask(true);
        if self.transport.reset() {
            self.reset = Reset::Confirmed;
            Ok(())
        } else {
            self.reset = Reset::Unconfirmed;
            Err(Error::ShutdownUnconfirmed)
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.reset().is_ok() {
            // SAFETY: The transport is uniquely owned here and has been reset. On
            // unconfirmed reset its mappings and endpoint capability stay quarantined.
            unsafe { ManuallyDrop::drop(&mut self.transport) };
        }
    }
}

impl<C: ConfigurationAccess + Send> TaskTransport for Pci<C> {
    fn negotiate(&mut self) -> Result<u32, Error> {
        if !self.reset() {
            return Err(Error::ShutdownUnconfirmed);
        }
        self.enable_bus_master()?;
        let status = DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER;
        self.set_status(status);
        let accepted = match select_pci_features(self.read_device_features()) {
            Ok(features) => features,
            Err(error) => {
                self.set_status(status | DeviceStatus::FAILED);
                return Err(error);
            }
        };
        self.write_driver_features(accepted.bits());
        self.set_status(status | DeviceStatus::FEATURES_OK);
        if !self.get_status().contains(DeviceStatus::FEATURES_OK) {
            return Err(Error::Unsupported);
        }
        for _ in 0..16 {
            let generation = self.read_config_generation();
            let count = self
                .read_config_space::<[u8; 4]>(4)
                .map_err(|_| Error::Device)?;
            if generation == self.read_config_generation() {
                return Ok(u32::from_le_bytes(count));
            }
        }
        Err(Error::Device)
    }

    fn setup_queue(&mut self, index: QueueIndex, addresses: Addresses) -> Result<(), Error> {
        let index = index.number();
        if self.max_queue_size(index) < SIZE as u32 || self.queue_used(index) {
            return Err(Error::Unsupported);
        }
        self.queue_set(
            index,
            SIZE as u32,
            addresses.desc,
            addresses.avail,
            addresses.used,
        );
        Ok(())
    }

    fn driver_ok(&mut self) {
        self.finish_init();
    }
    fn status(&self) -> DeviceStatus {
        self.get_status()
    }
    fn notify(&mut self, index: QueueIndex) {
        Transport::notify(self, index.number());
    }
    fn set_irq_mask(&mut self, masked: bool) -> Result<(), Error> {
        self.set_intx_mask(masked)
    }

    fn reset(&mut self) -> bool {
        self.set_status(DeviceStatus::empty());
        for _ in 0..RESET_POLLS {
            if self.get_status().is_empty() {
                return true;
            }
            spin_loop();
        }
        false
    }
}

/// Selects the modern VirtIO-Sound feature set or refuses unsupported modes.
///
/// The driver submits raw bus addresses from `Hal::dma_alloc` directly, so
/// `VIRTIO_F_ACCESS_PLATFORM` must be rejected before any queue is created.
pub(crate) fn select_pci_features(raw_features: u64) -> Result<Feature, Error> {
    if raw_features & Feature::ACCESS_PLATFORM.bits() != 0 {
        return Err(Error::Unsupported);
    }
    let offered = Feature::from_bits_truncate(raw_features);
    if !offered.contains(Feature::VERSION_1) {
        return Err(Error::Unsupported);
    }
    // The split rings always use device barriers, even if ORDER_PLATFORM is absent.
    Ok(offered & (Feature::VERSION_1 | Feature::ORDER_PLATFORM))
}
