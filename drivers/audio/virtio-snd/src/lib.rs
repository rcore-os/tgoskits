//! Portable VirtIO-Sound PCM with independent control, data, and IRQ owners.
#![no_std]

extern crate alloc;

mod control;
mod data;
mod protocol;
mod queue;
mod transport;

use alloc::{boxed::Box, sync::Arc, vec::Vec};

use ax_virtio_transport::{Device, DeviceType};
use dma_api::{DeviceDma, DmaCoherency, DmaDomainId};
use rdif_audio::{
    AudioDevice, DataGroup, Direction, DriverGeneric, GroupId, IrqEndpoint, IrqSourceId, Parts,
    Run, StreamId, StreamInfo,
};
pub use rdif_audio::{
    Error,
    locking::{AudioLocks, TaskMutex},
};

use crate::{
    control::SoundControl,
    data::SoundGroup,
    protocol::MAX_STREAMS,
    queue::Queue,
    transport::{Irq, QueueIndex, Shared},
};

const PLAYBACK_GROUP: GroupId = GroupId(0);
const CAPTURE_GROUP: GroupId = GroupId(1);

/// A modern VirtIO-Sound device with independently owned control, PCM and IRQ endpoints.
///
/// Probe, control, data and teardown run in sleepable task context. The hard IRQ
/// acknowledges its interrupt source and publishes work without task-side locks.
pub struct VirtioSound<L: AudioLocks> {
    pcm: Pcm<L>,
    irq: Irq<L>,
}

struct Pcm<L: AudioLocks> {
    streams: Box<[StreamInfo]>,
    control: SoundControl<L>,
    playback: SoundGroup<L>,
    capture: SoundGroup<L>,
}

impl<L: AudioLocks> VirtioSound<L> {
    /// Probes a modern sound device with coherent untranslated DMA.
    ///
    /// The platform supplies a task-context IRQ mask operation (`true` masks)
    /// and starts with delivery masked. Install the non-reentrant callback for
    /// source 0 before `configure`, which unmasks before the first runtime
    /// command. On a timed-out IRQ wait, retry the operation or call `service`
    /// so the driver can enforce the command deadline.
    ///
    /// # Safety
    /// `dma` must address guest physical memory visible to this exact device.
    /// `mask_irq` must control delivery for that device and stay valid while any
    /// endpoint survives. Disable and synchronize the platform IRQ action
    /// before dropping its handler in task context.
    pub unsafe fn new(
        device: Device,
        dma: DeviceDma,
        mask_irq: impl FnMut(bool) -> Result<(), Error> + Send + 'static,
        now_ns: fn() -> u64,
    ) -> Result<Self, Error> {
        if device.device_type() != DeviceType::Sound
            || dma.info().domain() != DmaDomainId::Direct
            || dma.info().coherency() != DmaCoherency::Coherent
        {
            return Err(Error::Unsupported);
        }
        let shared = Shared::<L>::new(device, mask_irq);
        let pcm = Pcm::new(&shared, &dma, now_ns)?;
        let irq = shared.take_irq()?;
        Ok(Self { pcm, irq })
    }
}

impl<L: AudioLocks> Pcm<L> {
    fn new(shared: &Arc<Shared<L>>, dma: &DeviceDma, now_ns: fn() -> u64) -> Result<Self, Error> {
        let count = shared.negotiate()? as usize;
        if !(1..=MAX_STREAMS).contains(&count) {
            return Err(Error::Unsupported);
        }
        let mut control = SoundControl::new(shared, dma, now_ns)?;
        let tx = Queue::new(shared, dma, QueueIndex::Tx, queue::MAX_SLOTS)?;
        let rx = Queue::new(shared, dma, QueueIndex::Rx, queue::MAX_SLOTS)?;
        shared.finish()?;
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

impl<L: AudioLocks> DriverGeneric for VirtioSound<L> {
    fn name(&self) -> &str {
        "virtio-snd"
    }
}

impl<L: AudioLocks> AudioDevice for VirtioSound<L> {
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
