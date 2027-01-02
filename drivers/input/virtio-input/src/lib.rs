#![no_std]

//! VirtIO input configuration and split-ring event reception.

extern crate alloc;

mod config;

use alloc::string::String;
use core::mem;

use ax_virtio_queue::{Buffer, SplitRing};
use ax_virtio_transport::{Device, DeviceType, Error, Interrupt, Result};
use dma_api::{CoherentArray, DeviceDma, DmaCoherency, DmaDomainId};
use mbarrier::mb;
use rdif_input::{AbsInfo, InputDeviceId, InputEvent};

const QUEUE_SIZE: usize = 32;
const EVENT_QUEUE: u16 = 0;
const STATUS_QUEUE: u16 = 1;
const EVENT_SIZE: usize = 8;

type Ring = SplitRing<QUEUE_SIZE>;

/// Owns a VirtIO input device's control registers and DMA queues.
pub struct Input {
    device: Device,
    backing: Option<Backing>,
    faulted: bool,
}

impl Input {
    /// Initializes the event and status queues for a coherent, untranslated device.
    ///
    /// # Safety
    ///
    /// `dma` must provide coherent guest-physical addresses for this `device`.
    /// No other owner may program or restart the device.
    pub unsafe fn new(mut device: Device, dma: &DeviceDma) -> Result<Self> {
        if device.device_type() != DeviceType::Input {
            return Err(Error::InvalidDevice);
        }
        if dma.info().domain() != DmaDomainId::Direct
            || dma.info().coherency() != DmaCoherency::Coherent
        {
            return Err(Error::Unsupported);
        }
        device.negotiate(0, 0)?;
        let mut input = Self {
            device,
            backing: None,
            faulted: false,
        };
        if let Err(error) = input.prepare_queues(dma) {
            if let Err(reset) = input.stop() {
                log::error!("virtio-input initialization cleanup failed to reset: {reset:?}");
            }
            return Err(error);
        }
        Ok(input)
    }

    /// Transfers the destructive interrupt endpoint to its sole callback.
    ///
    /// The callback must be quiesced before dropping or shutting down this
    /// device. Reading events never reads or clears interrupt registers.
    pub fn take_interrupt(&mut self) -> Result<Interrupt> {
        self.device.take_interrupt()
    }

    /// Controls event queue notifications, independently of platform IRQ routing.
    ///
    /// After enabling notifications, the caller must recheck the event queue
    /// even if no IRQ arrives: already-completed buffers may not raise another.
    pub fn set_event_notifications(&self, enabled: bool) {
        if let Some(backing) = &self.backing {
            backing.events.set_driver_notify(enabled && !self.faulted);
            // Publish the suppression flag before the caller rechecks the
            // used index. Otherwise both sides could miss the transition.
            mb();
        }
    }

    /// Reads the configured device name as UTF-8.
    pub fn name(&mut self) -> Result<String> {
        config::name(&mut self.device)
    }

    /// Reads the configured bus, vendor, product and version.
    pub fn ids(&mut self) -> Result<InputDeviceId> {
        config::ids(&mut self.device)
    }

    /// Copies the supported event codes for `event_type` and reports presence.
    pub fn event_bits(&mut self, event_type: u8, out: &mut [u8]) -> Result<bool> {
        config::event_bits(&mut self.device, event_type, out)
    }

    /// Copies the device property bitmap and returns the number of bytes copied.
    pub fn prop_bits(&mut self, out: &mut [u8]) -> Result<usize> {
        config::prop_bits(&mut self.device, out)
    }

    /// Reads the configured limits and metadata for `axis`.
    pub fn abs_info(&mut self, axis: u8) -> Result<AbsInfo> {
        config::abs_info(&mut self.device, axis)
    }

    /// Reads and replenishes one completed event buffer.
    ///
    /// `NotReady` means the queue is currently empty. Any other failure stops
    /// queue progress; the owner must quiesce its callback and shut down.
    pub fn read_event(&mut self) -> Result<InputEvent> {
        if self.faulted {
            return Err(Error::BadQueue);
        }
        let backing = self.backing.as_mut().ok_or(Error::BadQueue)?;
        let event = if self.device.needs_reset() {
            Err(Error::IoError)
        } else {
            backing.read_event()
        };
        if !matches!(event, Ok(_) | Err(Error::NotReady)) {
            self.faulted = true;
            self.set_event_notifications(false);
        }
        event
    }

    /// Stops the device and releases DMA storage only after reset is confirmed.
    ///
    /// Interrupt delivery must be quiesced before this is called. On failure,
    /// the backing is permanently isolated and this device cannot be restarted.
    pub fn shutdown(mut self) -> Result<()> {
        self.stop()
    }

    fn prepare_queues(&mut self, dma: &DeviceDma) -> Result<()> {
        if self.backing.is_some() {
            return Err(Error::BadQueue);
        }
        let buffers = dma
            .coherent_array_zero::<[u8; EVENT_SIZE]>(QUEUE_SIZE)
            .map_err(|_| Error::DmaError)?;
        let mut descriptors = [Buffer::new(buffers.dma_addr(), EVENT_SIZE, true)?; QUEUE_SIZE];
        for (index, descriptor) in descriptors.iter_mut().enumerate() {
            let addr = buffers
                .dma_addr()
                .checked_add((index * EVENT_SIZE) as u64)
                .ok_or(Error::DmaError)?;
            *descriptor = Buffer::new(addr, EVENT_SIZE, true)?;
        }
        let events = Ring::allocate(&mut self.device, EVENT_QUEUE, dma)?;
        let status = Ring::allocate(&mut self.device, STATUS_QUEUE, dma)?;
        // SAFETY: both queues use this device's DMA capability. Install both
        // owners before any fallible operation can exit. Only stop may release
        // the backing after the rings are programmed.
        let backing = self.backing.insert(Backing {
            events: unsafe { Ring::program(&mut self.device, events) },
            _status: unsafe { Ring::program(&mut self.device, status) },
            buffers,
            descriptors,
            slots: [None; QUEUE_SIZE],
        });
        backing.events.set_driver_notify(false);
        for index in 0..QUEUE_SIZE {
            backing.post(index)?;
        }
        self.device.finish()?;
        if backing.events.should_notify() {
            backing.events.notify();
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if let Err(error) = self.device.reset() {
            // A failed readback does not revoke the device's published
            // addresses. Retain both rings, their endpoints and all buffers.
            if let Some(backing) = self.backing.take() {
                mem::forget(backing);
            }
            return Err(error);
        }
        self.backing = None;
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.backing.is_some()
            && let Err(error) = self.stop()
        {
            log::error!("virtio-input reset failed; DMA quarantined: {error:?}");
        }
    }
}

struct Backing {
    events: Ring,
    // The protocol defines a status queue even when no consumer sends status events.
    _status: Ring,
    buffers: CoherentArray<[u8; EVENT_SIZE]>,
    descriptors: [Buffer; QUEUE_SIZE],
    slots: [Option<usize>; QUEUE_SIZE],
}

impl Backing {
    fn read_event(&mut self) -> Result<InputEvent> {
        if usize::from(self.events.used_count()) > QUEUE_SIZE {
            return Err(Error::BadQueue);
        }
        let (token, len) = self.events.reclaim_next(Some(EVENT_SIZE as u32), |token| {
            self.slots
                .get(usize::from(token))
                .is_some_and(Option::is_some)
        })?;
        if len != EVENT_SIZE as u32 {
            return Err(Error::BadQueue);
        }
        let index = self.slots[usize::from(token)]
            .take()
            .ok_or(Error::BadQueue)?;
        // The used-ring acquire barrier and exact length check precede the CPU
        // read. This buffer is not reachable via any other posted descriptor.
        let bytes = self.buffers.read_cpu(index).ok_or(Error::BadQueue)?;
        self.post(index)?;
        if self.events.should_notify() {
            self.events.notify();
        }
        Ok(decode_event(bytes))
    }

    fn post(&mut self, index: usize) -> Result<()> {
        // SAFETY: this slot is being posted for the first time or was returned
        // by the validated used ring. Its writable bytes remain owned by
        // Backing until reset proves that device access has stopped.
        let token = unsafe { self.events.add(&[self.descriptors[index]]) }?;
        let slot = self
            .slots
            .get_mut(usize::from(token))
            .ok_or(Error::BadQueue)?;
        if slot.replace(index).is_some() {
            return Err(Error::BadQueue);
        }
        Ok(())
    }
}

fn decode_event([ty0, ty1, code0, code1, v0, v1, v2, v3]: [u8; EVENT_SIZE]) -> InputEvent {
    InputEvent {
        event_type: u16::from_le_bytes([ty0, ty1]),
        code: u16::from_le_bytes([code0, code1]),
        value: i32::from_le_bytes([v0, v1, v2, v3]),
    }
}

#[cfg(test)]
mod tests;
