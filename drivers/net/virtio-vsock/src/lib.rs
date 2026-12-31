//! VirtIO stream sockets using device-scoped DMA and a single queue owner.
//!
//! All data and control headers reside in DMA slots. Calls publish work and
//! return without waiting for the device. The IRQ worker polls completions,
//! advertises peer credit and retries writers when the transmit queue drains.

#![no_std]

extern crate alloc;

use alloc::sync::Arc;

use ax_virtio_queue::{RegisterLock, negotiate_split};
use dma_api::DeviceDma;
use rdif_vsock::{
    DriverGeneric, Interface, VsockConnId as Id, VsockError as Error, VsockEvent as Event,
    VsockIrqEndpoints,
};
use virtio_drivers::{Error as TransportError, transport::Transport};
use virtio_spec::{F, vsock::EventId};

mod irq;
mod queue;
mod stream;

use irq::Irq;
use queue::Queues;
use stream::Streams;

fn read_cid(transport: &impl Transport) -> Result<u64, TransportError> {
    transport.read_consistent(|| {
        let lo = u32::from_le(transport.read_config_space(0)?);
        let hi = u32::from_le(transport.read_config_space(4)?);
        Ok(u64::from(lo) | u64::from(hi) << 32)
    })
}

/// A reset, negotiated socket transport. No addresses are visible to the device yet.
pub struct Negotiated<T> {
    transport: T,
    cid: u64,
    platform: bool,
}

impl<T: Transport> Negotiated<T> {
    /// Negotiate only split-ring stream semantics and query the guest's CID.
    /// Call `wait` only while the device still reports reset in progress.
    pub fn new(
        mut transport: T,
        wait: impl FnMut() -> Result<(), TransportError>,
    ) -> Result<Self, TransportError> {
        let features = negotiate_split(&mut transport, wait, |_, legacy| {
            if legacy {
                0
            } else {
                (F::VERSION_1 | F::ACCESS_PLATFORM).bits().to_ne() as u64
            }
        })?;
        let platform = u128::from(features) & F::ACCESS_PLATFORM.bits().to_ne() != 0;
        let cid = read_cid(&transport)?;
        Ok(Self {
            transport,
            cid,
            platform,
        })
    }

    /// Whether the requester uses platform DMA addressing.
    pub fn access_platform(&self) -> bool {
        self.platform
    }

    /// Program the queues after binding their common DMA domain.
    /// `set_irq` enables the platform interrupt after handler registration
    /// and disables it before shutdown. Return true on success, including MMIO no-ops.
    pub fn start<L: RegisterLock<State = T> + Send + Sync + 'static>(
        mut self,
        dma: &DeviceDma,
        set_irq: impl FnMut(bool) -> bool + Send + 'static,
    ) -> Result<Device<L>, TransportError> {
        let streams = Streams::new(self.cid);
        let queues = Queues::prepare(&mut self.transport, dma)?;
        let irq = Arc::new(Irq::<L>::new(self.transport));
        let mut owner = Device {
            endpoints: Some(irq.endpoints(set_irq)),
            irq,
            queues: Some(queues),
            streams,
        };
        owner
            .queues
            .as_mut()
            .expect("initialized")
            .start(&owner.irq.registers)?;
        Ok(owner)
    }
}

/// A task-owned device. The IRQ endpoints never access packet or connection state.
pub struct Device<L: RegisterLock<State: Transport>> {
    irq: Arc<Irq<L>>,
    queues: Option<Queues>,
    streams: Streams,
    endpoints: Option<VsockIrqEndpoints>,
}

impl<L: RegisterLock<State: Transport>> Drop for Device<L> {
    fn drop(&mut self) {
        // The IRQ shutdown path normally confirms reset before the worker exits.
        // Probe or registration failure may bypass that path.
        if self.irq.shutdown().is_err() {
            log::warn!("retaining vsock DMA after an unconfirmed device reset");
            core::mem::forget(self.queues.take());
        }
    }
}

impl<L: RegisterLock<State: Transport> + Send + Sync + 'static> DriverGeneric for Device<L> {
    fn name(&self) -> &str {
        "virtio-socket"
    }
}

impl<L: RegisterLock<State: Transport>> Device<L> {
    fn flush(&mut self) -> Result<usize, Error> {
        let tx = &mut self.queues.as_mut().expect("live device").tx;
        tx.reap().map_err(driver_error)?;
        while tx.available() != 0 {
            let Some(header) = self.streams.next_control() else {
                break;
            };
            tx.transmit(&self.irq.registers, header, &[])
                .map_err(driver_error)?;
        }
        Ok(tx.available())
    }
}

impl<L: RegisterLock<State: Transport> + Send + Sync + 'static> Interface for Device<L> {
    fn guest_cid(&self) -> u64 {
        self.streams.cid
    }

    fn listen(&mut self, port: u32) -> Result<(), Error> {
        self.streams.listen(port)
    }

    fn unlisten(&mut self, port: u32) {
        self.streams.unlisten(port);
    }

    fn connect(&mut self, id: Id) -> Result<(), Error> {
        self.streams.connect(id)?;
        self.flush()?;
        Ok(())
    }

    fn send_capacity(&mut self, id: Id) -> Result<usize, Error> {
        let slots = self.flush()?;
        let available = self.streams.capacity(id, slots)?;
        if available == 0 {
            self.flush()?;
        }
        Ok(available)
    }

    fn send(&mut self, id: Id, buf: &[u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(self.send_capacity(id)?);
        if len == 0 {
            return Err(Error::Retry);
        }
        let header = self.streams.data_header(id, len);
        self.queues
            .as_mut()
            .expect("live device")
            .tx
            .transmit(&self.irq.registers, header, &buf[..len])
            .map_err(driver_error)?;
        self.streams.sent(id, len);
        Ok(len)
    }

    fn recv(&mut self, id: Id, buf: &mut [u8]) -> Result<usize, Error> {
        let received = self.streams.recv(id, buf)?;
        self.flush()?;
        Ok(received)
    }

    fn recv_avail(&mut self, id: Id) -> Result<usize, Error> {
        self.streams.available(id)
    }

    fn shutdown(&mut self, id: Id, receive: bool, send: bool) -> Result<(), Error> {
        self.streams.shutdown(id, receive, send)?;
        self.flush()?;
        Ok(())
    }

    fn disconnect(&mut self, id: Id) -> Result<(), Error> {
        self.streams.close(id, false)?;
        self.flush()?;
        Ok(())
    }

    fn abort(&mut self, id: Id) -> Result<(), Error> {
        self.streams.close(id, true)?;
        self.flush()?;
        Ok(())
    }

    fn poll_event(&mut self) -> Result<Option<Event>, Error> {
        let queues = self.queues.as_mut().expect("live device");
        if let Some(id) = queues
            .events
            .receive(&self.irq.registers, |bytes| {
                bytes.try_into().ok().map(u32::from_le_bytes)
            })
            .map_err(driver_error)?
        {
            if id == Some(EventId::TransportReset.into()) {
                self.streams.reset(
                    self.irq
                        .registers
                        .with(|t| read_cid(t))
                        .map_err(driver_error)?,
                );
                return Ok(Some(Event::Consumed));
            }
            return Ok(Some(Event::Unknown));
        }
        let slots = self.flush()?;
        if let Some(event) = self.streams.pending(slots) {
            return Ok(Some(event));
        }
        if !self.streams.may_poll_rx() {
            return Ok(None);
        }
        let queues = self.queues.as_mut().expect("live device");
        let event = queues
            .rx
            .receive(&self.irq.registers, |data| self.streams.receive(data))
            .map_err(driver_error)?;
        if event.is_some() {
            self.flush()?;
        }
        Ok(event)
    }

    fn take_irq_endpoints(&mut self) -> Result<VsockIrqEndpoints, Error> {
        self.endpoints.take().ok_or(Error::NotAvailable)
    }
}

fn driver_error(error: TransportError) -> Error {
    match error {
        TransportError::QueueFull | TransportError::NotReady => Error::Retry,
        other => Error::Other(alloc::boxed::Box::new(other)),
    }
}
