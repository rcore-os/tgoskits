//! Portable VirtIO-Sound PCM with independent control, data, and IRQ owners.
#![no_std]

extern crate alloc;

mod control;
mod data;
mod pci;
mod protocol;
mod queue;
mod transport;

use alloc::{boxed::Box, sync::Arc, vec::Vec};

pub use mmio_api::{MapError, Mmio, MmioAddr};
use rdif_audio::{
    AudioDevice, DataGroup, Direction, DriverGeneric, GroupId, IrqEndpoint, IrqSourceId, Parts,
    Run, StreamId, StreamInfo,
};
pub use rdif_audio::{
    Error,
    locking::{AudioLocks, TaskMutex},
};
pub use virtio_drivers::{
    Hal,
    transport::pci::bus::{ConfigurationAccess, DeviceFunction},
};

use crate::{
    control::SoundControl,
    data::SoundGroup,
    pci::{Pci, PciIsr},
    protocol::MAX_STREAMS,
    queue::Queue,
    transport::{Irq, QueueIndex, Shared},
};

const PLAYBACK_GROUP: GroupId = GroupId(0);
const CAPTURE_GROUP: GroupId = GroupId(1);

/// A modern PCI VirtIO-Sound device, ready to transfer its endpoints to the runtime.
///
/// Select an [`AudioLocks`] provider for the stream and transport state. Probe,
/// control, data and teardown run in sleepable task context. Operations needing
/// both locks always acquire the stream before the transport. IRQ acknowledgement
/// is independent of both locks.
pub struct VirtioSound<H: Hal, L: AudioLocks> {
    pcm: Pcm<H, L>,
    irq: Irq<PciIsr, L>,
}

struct Pcm<H: Hal, L: AudioLocks> {
    streams: Box<[StreamInfo]>,
    control: SoundControl<H, L>,
    playback: SoundGroup<H, L>,
    capture: SoundGroup<H, L>,
}

impl<H: Hal + 'static, L: AudioLocks> VirtioSound<H, L> {
    /// Resets and probes an assigned modern VirtIO-Sound PCI function.
    /// `bars` gives the assigned memory BAR `(base, size)` pairs indexed by
    /// PCI BAR number. Use `None` for I/O
    /// BARs, unused slots and the upper slots of 64-bit BARs.
    /// `map` returns owning mappings for those memory BARs. `now_ns` provides a
    /// monotonic nanosecond clock for the one-second control command deadline.
    ///
    /// The runtime must install the non-reentrant handler for source 0 before calling
    /// `configure`, which enables INTx just before its first asynchronous request.
    /// Retry the control operation or call `Control::service` when an IRQ wait times
    /// out so the driver can retire a stalled command, even without an interrupt.
    /// Disable and synchronize the IRQ action before dropping the handler in task context.
    ///
    /// # Safety
    /// The caller must own the PCI function exclusively for the lifetime of the returned
    /// device and all its parts, except for read-only or serialized platform config access
    /// that preserves the VirtIO transport and DMA state. `config` must describe that
    /// function, `bars` must describe its currently assigned memory BARs, and `map` must
    /// map those ranges with device memory attributes.
    /// The function must have memory decoding enabled. Bus mastering, MSI-X
    /// and other interrupt delivery must be disabled. The driver enables bus
    /// mastering after reset and unmasks INTx after the handler is installed.
    /// The HAL must supply coherent DMA allocations addressable by this function. Queue
    /// rings and PCM packets use the bus addresses from `Hal::dma_alloc` directly.
    pub unsafe fn new_pci<C: ConfigurationAccess + Send + 'static>(
        config: C,
        bdf: DeviceFunction,
        bars: [Option<(u64, u64)>; 6],
        map: impl FnMut(MmioAddr, usize) -> Result<Mmio, MapError>,
        now_ns: fn() -> u64,
    ) -> Result<Self, Error> {
        // SAFETY: This function requires ownership and valid BAR mappings
        // until the device has stopped and its IRQ action has been removed.
        let (pci, isr) = unsafe { Pci::new(config, bdf, bars, map) }?;
        let shared = Shared::<L>::new(pci);
        let pcm = Pcm::new(&shared, now_ns)?;
        let mut irq = Irq { isr, shared };
        // The synchronous probe owns and clears its ISR before the callback is installed.
        irq.isr.ack();
        Ok(Self { pcm, irq })
    }
}

impl<H: Hal, L: AudioLocks> Pcm<H, L> {
    fn new(shared: &Arc<Shared<L>>, now_ns: fn() -> u64) -> Result<Self, Error> {
        let count = shared.negotiate()? as usize;
        if !(1..=MAX_STREAMS).contains(&count) {
            return Err(Error::Unsupported);
        }
        let mut control = SoundControl::new(shared, now_ns)?;
        let tx = Queue::new(shared, QueueIndex::Tx, queue::MAX_SLOTS)?;
        let rx = Queue::new(shared, QueueIndex::Rx, queue::MAX_SLOTS)?;
        shared.driver_ok();
        shared.check_status()?;
        let streams = control.discover(count)?;
        let mut playback = Vec::new();
        let mut capture = Vec::new();
        for info in &streams {
            let stream = Arc::new(Stream::<L> {
                id: info.id,
                state: L::Mutex::new(Session::default()),
            });
            match info.direction {
                Direction::Playback => playback.push(Arc::clone(&stream)),
                Direction::Capture => capture.push(Arc::clone(&stream)),
            }
            control.register(stream, info.direction);
        }
        Ok(Self {
            streams,
            control,
            playback: SoundGroup::new(shared, tx, Direction::Playback, playback)?,
            capture: SoundGroup::new(shared, rx, Direction::Capture, capture)?,
        })
    }
}

impl<H: Hal + 'static, L: AudioLocks> DriverGeneric for VirtioSound<H, L> {
    fn name(&self) -> &str {
        "virtio-snd"
    }
}

impl<H: Hal + 'static, L: AudioLocks> AudioDevice for VirtioSound<H, L> {
    fn into_parts(self: Box<Self>) -> Result<Parts, Error> {
        let Self { pcm, irq } = *self;
        let Pcm {
            streams,
            control,
            playback,
            capture,
        } = pcm;
        let groups: [Box<dyn DataGroup>; 2] = [Box::new(playback), Box::new(capture)];
        Ok(Parts {
            streams,
            control: Box::new(control),
            groups: Box::new(groups),
            irqs: Box::new([IrqEndpoint {
                source_id: IrqSourceId(0),
                handler: Box::new(irq),
            }]),
        })
    }
}

struct Stream<L: AudioLocks> {
    id: StreamId,
    // One stream's task endpoints serialize state and slot handoff. The IRQ uses atomics only.
    state: L::Mutex<Session>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Setting,
    Preparing,
    Prepared,
    Starting,
    Running,
    Draining,
    Stopping,
    Releasing,
    Released,
}

#[derive(Default)]
struct Session {
    run: Option<Run>,
    phase: Phase,
    outstanding: usize,
    staged_bytes: usize,
    hw_frames: u64,
    capture_submit: u64,
    capture_read: u64,
    xrun: bool,
    aborting: bool,
}

impl Session {
    fn validate(&self, run: Run) -> Result<(), Error> {
        if self.run != Some(run) {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    fn reclaim(&mut self, run: Run) -> Result<bool, Error> {
        if self.run != Some(run) {
            // A delayed completion for an old generation cannot move the current run.
            return Ok(false);
        }
        self.outstanding = self.outstanding.checked_sub(1).ok_or(Error::Device)?;
        Ok(true)
    }

    fn has_data(&self) -> Result<(), Error> {
        if self.aborting {
            return Err(Error::BadState);
        }
        if self.xrun {
            return Err(Error::Xrun);
        }
        if !matches!(
            self.phase,
            Phase::Prepared | Phase::Starting | Phase::Running | Phase::Draining
        ) {
            return Err(Error::BadState);
        }
        Ok(())
    }
}

fn group_for(direction: Direction) -> GroupId {
    match direction {
        Direction::Playback => PLAYBACK_GROUP,
        Direction::Capture => CAPTURE_GROUP,
    }
}

#[cfg(test)]
mod tests;
