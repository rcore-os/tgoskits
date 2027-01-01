//! Portable VirtIO entropy source with one owned DMA request at a time.
//!
//! The adapter owns interrupt registration and waiting. Move the interrupt
//! endpoint returned by [`Rng::take_interrupt`] into the registered callback;
//! completion is determined only from this device's used ring.

#![no_std]

use core::mem;

use ax_virtio_queue::{Buffer, SplitRing};
use ax_virtio_transport::{ACCESS_PLATFORM, Device, DeviceType, Error, Interrupt, Result};
use dma_api::{ContiguousArray, DeviceDma, DmaCoherency, DmaDirection, DmaDomainId};

/// Maximum bytes in one entropy request; storage is allocated once at startup.
pub const CAPACITY: usize = 256;

/// A single VirtIO entropy queue and its lifecycle owner.
///
/// No OS lock, scheduler, or polling policy is part of this driver. The adapter
/// must route interrupts before submitting requests and synchronize/detach its
/// callback before destroying this owner. A failed reset quarantines the DMA
/// resources rather than releasing memory a device may still access.
pub struct Rng {
    device: Device,
    resources: Option<Resources>,
    pending: Option<(u16, usize)>,
    failed: bool,
}

struct Resources {
    ring: SplitRing<2>,
    entropy: ContiguousArray<u8>,
}

impl Rng {
    /// Negotiates the entropy device and enables a two-descriptor split queue.
    ///
    /// # Safety
    /// `dma` must be bound to this device. Coherent memory is required by the
    /// shared queue implementation. Translated DMA requires ACCESS_PLATFORM;
    /// direct DMA declines that feature and must describe the guest address
    /// domain the transport uses without it.
    pub unsafe fn new(mut device: Device, dma: DeviceDma) -> Result<Self> {
        if device.device_type() != DeviceType::EntropySource {
            return Err(Error::InvalidDevice);
        }
        if dma.info().coherency() != DmaCoherency::Coherent {
            return Err(Error::Unsupported);
        }
        let platform = if dma.info().domain() == DmaDomainId::Direct {
            0
        } else {
            ACCESS_PLATFORM
        };
        device.negotiate(platform, platform)?;
        let entropy = dma
            .contiguous_array_zero(CAPACITY, DmaDirection::FromDevice)
            .map_err(|_| Error::DmaError)?;
        let regions = SplitRing::allocate(&mut device, 0, &dma)?;
        // SAFETY: these regions and the buffer use this negotiated device's DMA
        // binding. The owner is constructed before the next fallible step, and
        // its Drop resets the device or quarantines both allocations.
        let ring = unsafe { SplitRing::program(&mut device, regions) };
        let mut owner = Self {
            device,
            resources: Some(Resources { ring, entropy }),
            pending: None,
            failed: false,
        };
        owner.device.finish()?;
        Ok(owner)
    }

    /// Transfers the unique hardware interrupt endpoint to the adapter.
    ///
    /// Acknowledging an interrupt does not reclaim an entropy request.
    pub fn take_interrupt(&mut self) -> Result<Interrupt> {
        self.device.take_interrupt()
    }

    /// Publishes a nonempty request of at most [`CAPACITY`] bytes.
    ///
    /// Only one request may be outstanding. The owned buffer stays with this
    /// driver until validated completion or confirmed reset. No caller memory
    /// is exposed to DMA, and submitting never waits for device progress.
    pub fn submit(&mut self, len: usize) -> Result<()> {
        if self.failed || self.device.needs_reset() {
            return Err(Error::IoError);
        }
        if self.pending.is_some() {
            return Err(Error::QueueFull);
        }
        if len == 0 || len > CAPACITY {
            return Err(Error::InvalidParam);
        }
        let resources = self.resources.as_mut().ok_or(Error::NotReady)?;
        let buffer = Buffer::new(resources.entropy.dma_addr(), len, true)?;
        resources.entropy.prepare_for_device(0..len);
        // SAFETY: this owner's private DMA buffer remains inaccessible to the
        // CPU until reclaim. Failure and Drop retain it until confirmed reset.
        let token = unsafe { resources.ring.add(&[buffer]) }?;
        self.pending = Some((token, len));
        if resources.ring.should_notify() {
            resources.ring.notify();
        }
        Ok(())
    }

    /// Reclaims a completed request and copies its bytes into `output`.
    ///
    /// Call after the adapter observes a matching interrupt. A short device
    /// write is legal, but zero and oversized writes are protocol errors.
    /// `output` must fit the entire requested length, even on a short write.
    /// NotReady leaves the request outstanding; other completion errors stop
    /// further submissions and retain all DMA resources for reset.
    pub fn reclaim(&mut self, output: &mut [u8]) -> Result<usize> {
        if self.failed || self.device.needs_reset() {
            return Err(Error::IoError);
        }
        let (token, requested) = self.pending.ok_or(Error::NotReady)?;
        if output.len() < requested {
            return Err(Error::InvalidParam);
        }
        let resources = self.resources.as_mut().ok_or(Error::NotReady)?;
        let len = match resources.ring.reclaim(token, Some(requested as u32)) {
            Ok(len) => len as usize,
            Err(Error::NotReady) => return Err(Error::NotReady),
            Err(error) => {
                self.failed = true;
                return Err(error);
            }
        };
        resources.entropy.complete_for_cpu(0..requested);
        output[..len].copy_from_slice(&resources.entropy.as_slice_cpu()[..len]);
        self.pending = None;
        Ok(len)
    }

    /// Stops DMA before releasing storage. A reset error quarantines storage.
    ///
    /// The adapter must first mask the IRQ source and synchronize active
    /// callbacks. This method cannot unregister an adapter-owned interrupt.
    pub fn shutdown(&mut self) -> Result<()> {
        if self.resources.is_none() {
            return if self.failed {
                Err(Error::IoError)
            } else {
                Ok(())
            };
        }
        let reset = self.device.reset();
        self.pending = None;
        if let Some(resources) = self.resources.take() {
            if reset.is_err() {
                // Reset failure is not evidence that the device stopped DMA.
                // Retain buffer, ring, DMA binding and notification mapping.
                mem::forget(resources);
                self.failed = true;
            } else {
                drop(resources);
                self.failed = false;
            }
        }
        reset
    }
}

impl Drop for Rng {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
