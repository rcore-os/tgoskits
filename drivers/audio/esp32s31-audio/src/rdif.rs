//! `rdif-audio` adapter for the ESP32-S31 board backend.

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec};
use core::{marker::PhantomData, time::Duration};

use rdif_audio::{
    AudioDevice, Config, Control, ControlStep, DataGroup, Direction, DriverGeneric,
    Error as AudioError, Finish, Format, GroupId, Parts, Progress, Run, StreamId, StreamInfo,
    locking::{AudioLocks, TaskMutex},
};

const PLAYBACK: StreamId = StreamId(0);
const CAPTURE: StreamId = StreamId(1);
const GROUP: GroupId = GroupId(0);
const SERVICE_INTERVAL: Duration = Duration::from_millis(1);

/// Hardware capability consumed by the `rdif-audio` owners.
///
/// The platform implementation owns MMIO mappings, the I2C line adapter, I2S
/// registers, DMA buffers and any real interrupt binding. This trait keeps the
/// portable stream contract independent of those resources.
pub trait Hardware: Send + 'static {
    /// Configure codec, I2S and DMA for one direction.
    fn configure(&mut self, direction: Direction, config: Config) -> Result<(), AudioError>;
    /// Start one prepared stream.
    fn start(&mut self, direction: Direction, run: Run) -> Result<(), AudioError>;
    /// Finish one stream and quiesce its data queue.
    fn finish(&mut self, direction: Direction, run: Run, how: Finish) -> Result<(), AudioError>;
    /// Copy playback frames into the device queue.
    fn write(&mut self, run: Run, pcm: &[u8]) -> Result<u32, AudioError>;
    /// Copy capture frames out of the device queue.
    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, AudioError>;
    /// Return progress confirmed by the device queue.
    fn progress(&mut self, run: Run) -> Result<Progress, AudioError>;
    /// Service bounded polling or deferred interrupt work.
    fn service(&mut self) -> Result<bool, AudioError>;
    /// Mask platform interrupt sources before shutdown.
    fn quiesce_irqs(&mut self) -> Result<(), AudioError>;
    /// Release or quarantine hardware resources.
    fn shutdown(&mut self) -> Result<(), AudioError>;
}

struct Session {
    run: Run,
    direction: Direction,
    config: Config,
}

struct State<H> {
    hardware: H,
    playback: Option<Session>,
    capture: Option<Session>,
}

/// Board audio device whose parts are consumed by the existing `/dev/snd` runtime.
pub struct S31AudioDevice<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    state: Arc<L::Mutex<State<H>>>,
    _locks: PhantomData<fn() -> L>,
}

impl<L, H> S31AudioDevice<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    /// Creates a device around platform-owned hardware resources.
    pub fn new(hardware: H) -> Self {
        Self {
            state: Arc::new(L::Mutex::new(State {
                hardware,
                playback: None,
                capture: None,
            })),
            _locks: PhantomData,
        }
    }
}

impl<L, H> DriverGeneric for S31AudioDevice<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    fn name(&self) -> &str {
        "ESP32-S31 ES8311 audio"
    }
}

impl<L, H> AudioDevice for S31AudioDevice<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    fn into_parts(self: Box<Self>) -> Result<Parts, AudioError> {
        let streams = vec![
            StreamInfo {
                id: PLAYBACK,
                direction: Direction::Playback,
                group: GROUP,
                configs: vec![fixed_config()].into_boxed_slice(),
            },
            StreamInfo {
                id: CAPTURE,
                direction: Direction::Capture,
                group: GROUP,
                configs: vec![fixed_config()].into_boxed_slice(),
            },
        ]
        .into_boxed_slice();
        let control: S31Control<L, H> = S31Control {
            state: self.state.clone(),
        };
        let group: S31DataGroup<L, H> = S31DataGroup { state: self.state };
        let groups: Box<[Box<dyn DataGroup>]> =
            vec![Box::new(group) as Box<dyn DataGroup>].into_boxed_slice();
        Ok(Parts {
            streams,
            control: Box::new(control),
            groups,
            // The first slice uses bounded task-side service. A platform IRQ
            // endpoint can be added without changing the `/dev/snd` contract.
            irqs: vec![].into_boxed_slice(),
        })
    }
}

fn fixed_config() -> Config {
    Config {
        format: Format::S16Le,
        rate_hz: 16_000,
        channels: 1,
        period_frames: 400,
        periods: 5,
    }
}

fn direction_for(stream: StreamId) -> Result<Direction, AudioError> {
    match stream {
        PLAYBACK => Ok(Direction::Playback),
        CAPTURE => Ok(Direction::Capture),
        _ => Err(AudioError::Invalid),
    }
}

fn session_mut<H>(state: &mut State<H>, run: Run) -> Result<&mut Session, AudioError> {
    let slot = match direction_for(run.stream())? {
        Direction::Playback => &mut state.playback,
        Direction::Capture => &mut state.capture,
    };
    let session = slot.as_mut().ok_or(AudioError::BadState)?;
    if session.run != run {
        return Err(AudioError::Invalid);
    }
    Ok(session)
}

struct S31Control<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    state: Arc<L::Mutex<State<H>>>,
}

impl<L, H> Control for S31Control<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    fn configure(
        &mut self,
        stream: StreamId,
        config: Config,
    ) -> Result<ControlStep<Run>, AudioError> {
        if config != fixed_config() {
            return Err(AudioError::Unsupported);
        }
        let direction = direction_for(stream)?;
        let mut state = self.state.lock();
        let in_use = state.playback.is_some() || state.capture.is_some();
        if in_use {
            return Err(AudioError::Busy);
        }
        state.hardware.configure(direction, config)?;
        let run = Run::new(stream)?;
        let session = Some(Session {
            run,
            direction,
            config,
        });
        match direction {
            Direction::Playback => state.playback = session,
            Direction::Capture => state.capture = session,
        }
        Ok(ControlStep::Ready(run))
    }

    fn start(&mut self, run: Run) -> Result<ControlStep<()>, AudioError> {
        let mut state = self.state.lock();
        let direction = session_mut(&mut state, run)?.direction;
        state.hardware.start(direction, run)?;
        Ok(ControlStep::Ready(()))
    }

    fn finish(&mut self, run: Run, how: Finish) -> Result<ControlStep<()>, AudioError> {
        let mut state = self.state.lock();
        let direction = session_mut(&mut state, run)?.direction;
        state.hardware.finish(direction, run, how)?;
        match direction {
            Direction::Playback => state.playback = None,
            Direction::Capture => state.capture = None,
        }
        Ok(ControlStep::Ready(()))
    }

    fn service(&mut self) -> Result<bool, AudioError> {
        self.state.lock().hardware.service()
    }

    fn quiesce_irqs(&mut self) -> Result<(), AudioError> {
        self.state.lock().hardware.quiesce_irqs()
    }

    fn shutdown(&mut self) -> Result<ControlStep<()>, AudioError> {
        let mut state = self.state.lock();
        state.hardware.shutdown()?;
        state.playback = None;
        state.capture = None;
        Ok(ControlStep::Ready(()))
    }
}

struct S31DataGroup<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    state: Arc<L::Mutex<State<H>>>,
}

impl<L, H> DataGroup for S31DataGroup<L, H>
where
    L: AudioLocks,
    H: Hardware,
{
    fn id(&self) -> GroupId {
        GROUP
    }

    fn service_interval(&self) -> Option<Duration> {
        Some(SERVICE_INTERVAL)
    }

    fn write(&mut self, run: Run, pcm: &[u8]) -> Result<u32, AudioError> {
        let mut state = self.state.lock();
        let session = session_mut(&mut state, run)?;
        if session.direction != Direction::Playback {
            return Err(AudioError::Invalid);
        }
        let frame_bytes = session.config.frame_bytes().ok_or(AudioError::Invalid)?;
        if pcm.is_empty() || !pcm.len().is_multiple_of(frame_bytes) {
            return Err(AudioError::Invalid);
        }
        state.hardware.write(run, pcm)
    }

    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, AudioError> {
        let mut state = self.state.lock();
        let session = session_mut(&mut state, run)?;
        if session.direction != Direction::Capture {
            return Err(AudioError::Invalid);
        }
        let frame_bytes = session.config.frame_bytes().ok_or(AudioError::Invalid)?;
        if pcm.is_empty() || !pcm.len().is_multiple_of(frame_bytes) {
            return Err(AudioError::Invalid);
        }
        state.hardware.read(run, pcm)
    }

    fn progress(&self, run: Run) -> Result<Progress, AudioError> {
        let mut state = self.state.lock();
        session_mut(&mut state, run)?;
        state.hardware.progress(run)
    }

    fn service(&mut self) -> Result<bool, AudioError> {
        self.state.lock().hardware.service()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use rdif_audio::locking::HostAudioLocks;

    use super::*;

    #[derive(Default)]
    struct FakeHardware {
        configured: Vec<Direction>,
        started: Vec<Run>,
        written: usize,
    }

    impl Hardware for FakeHardware {
        fn configure(&mut self, direction: Direction, _config: Config) -> Result<(), AudioError> {
            self.configured.push(direction);
            Ok(())
        }
        fn start(&mut self, _direction: Direction, run: Run) -> Result<(), AudioError> {
            self.started.push(run);
            Ok(())
        }
        fn finish(
            &mut self,
            _direction: Direction,
            _run: Run,
            _how: Finish,
        ) -> Result<(), AudioError> {
            Ok(())
        }
        fn write(&mut self, _run: Run, pcm: &[u8]) -> Result<u32, AudioError> {
            self.written += pcm.len();
            Ok((pcm.len() / 2) as u32)
        }
        fn read(&mut self, _run: Run, pcm: &mut [u8]) -> Result<u32, AudioError> {
            pcm.fill(0xa5);
            Ok((pcm.len() / 2) as u32)
        }
        fn progress(&mut self, _run: Run) -> Result<Progress, AudioError> {
            Ok(Progress {
                hw_frames: 2,
                available_frames: 3,
            })
        }
        fn service(&mut self) -> Result<bool, AudioError> {
            Ok(true)
        }
        fn quiesce_irqs(&mut self) -> Result<(), AudioError> {
            Ok(())
        }
        fn shutdown(&mut self) -> Result<(), AudioError> {
            Ok(())
        }
    }

    #[test]
    fn exposes_both_fixed_streams_and_routes_playback() {
        let device = S31AudioDevice::<HostAudioLocks, _>::new(FakeHardware::default());
        let mut parts = Box::new(device).into_parts().unwrap();
        assert_eq!(parts.streams.len(), 2);
        let config = fixed_config();
        let run = match parts.control.configure(PLAYBACK, config).unwrap() {
            ControlStep::Ready(run) => run,
            _ => panic!("unexpected wait"),
        };
        parts.control.start(run).unwrap();
        let pcm = [0u8; 800];
        assert_eq!(parts.groups[0].write(run, &pcm).unwrap(), 400);
        assert_eq!(parts.groups[0].progress(run).unwrap().available_frames, 3);
        parts.control.finish(run, Finish::Abort).unwrap();
    }

    #[test]
    fn rejects_opposite_direction_while_half_duplex_device_is_busy() {
        let device = S31AudioDevice::<HostAudioLocks, _>::new(FakeHardware::default());
        let mut parts = Box::new(device).into_parts().unwrap();
        let config = fixed_config();
        let playback = match parts.control.configure(PLAYBACK, config).unwrap() {
            ControlStep::Ready(run) => run,
            _ => panic!("unexpected wait"),
        };
        assert_eq!(
            parts.control.configure(CAPTURE, config),
            Err(AudioError::Busy)
        );
        parts.control.finish(playback, Finish::Abort).unwrap();
    }

    #[test]
    fn rejects_wrong_geometry_before_touching_hardware() {
        let device = S31AudioDevice::<HostAudioLocks, _>::new(FakeHardware::default());
        let mut parts = Box::new(device).into_parts().unwrap();
        let mut config = fixed_config();
        config.rate_hz = 48_000;
        assert_eq!(
            parts.control.configure(PLAYBACK, config),
            Err(AudioError::Unsupported)
        );
    }
}
