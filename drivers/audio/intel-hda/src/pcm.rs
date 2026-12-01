//! Per-descriptor DMA and copy accounting for the HDA cyclic buffer.
use core::sync::atomic::{Ordering, fence};

use dma_api::CoherentArray;
use rdif_audio::{Config, Direction, Error, Finish, Format, Progress, Run};

use crate::{
    DeviceDma, HdaIo, RegisterWidth::Dword, bringup::coherent, desc::BufferDescriptor, regs,
};

pub const CONFIG: Config = Config {
    format: Format::S16Le,
    rate_hz: 48_000,
    channels: 2,
    period_frames: 1024,
    periods: 4,
};
const FRAME_BYTES: usize = 4;
const PERIOD_FRAMES: u64 = CONFIG.period_frames as u64;
const PERIODS: usize = CONFIG.periods as usize;
pub const PERIOD_BYTES: usize = PERIOD_FRAMES as usize * FRAME_BYTES;
const BUFFER_FRAMES: u64 = PERIOD_FRAMES * PERIODS as u64;
pub const BUFFER_BYTES: usize = BUFFER_FRAMES as usize * FRAME_BYTES;
// QEMU's timer-driven codec has an additional 8192-byte queue in each direction.
const CODEC_QUEUE_FRAMES: u64 = 8192 / FRAME_BYTES as u64;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Phase {
    Idle,
    Prepared,
    Running,
    Draining,
    Xrun,
    Gone,
}

#[derive(Clone, Copy)]
pub struct Sample {
    pub position_bytes: u32,
    pub earliest_ns: u64,
    pub latest_ns: u64,
}

impl Sample {
    pub fn read(io: &impl HdaIo, sd: usize) -> Self {
        let earliest_ns = io.now_ns();
        let position_bytes = io.read(sd + regs::SD_LPIB, Dword);
        let latest_ns = io.now_ns();
        Self {
            position_bytes,
            earliest_ns,
            latest_ns,
        }
    }

    pub fn origin(earliest_ns: u64) -> Self {
        Self {
            position_bytes: 0,
            earliest_ns,
            latest_ns: earliest_ns,
        }
    }
}

#[derive(Clone, Copy)]
struct Cursor {
    frames: u64,
    sample: Sample,
}

impl Cursor {
    fn observe(self, sample: Sample, fifo_frames: u64) -> Result<Self, Error> {
        if sample.position_bytes as usize > BUFFER_BYTES
            || sample.latest_ns < self.sample.earliest_ns
        {
            return Err(Error::Xrun);
        }
        let old = u64::from(self.sample.position_bytes) / FRAME_BYTES as u64;
        let new = u64::from(sample.position_bytes) / FRAME_BYTES as u64;
        let delta = (new + BUFFER_FRAMES - old) % BUFFER_FRAMES;
        let elapsed = u128::from(sample.latest_ns - self.sample.earliest_ns);
        // Link-rate motion plus a bounded FIFO/codec burst. If a second modulo
        // candidate fits inside this interval, a cyclic position cannot prove progress.
        let maximum = (elapsed * u128::from(CONFIG.rate_hz)).div_ceil(1_000_000_000)
            + u128::from(CODEC_QUEUE_FRAMES + fifo_frames + 1);
        if u128::from(delta) > maximum || u128::from(delta + BUFFER_FRAMES) <= maximum {
            return Err(Error::Xrun);
        }
        let frames = self.frames.checked_add(delta).ok_or(Error::Xrun)?;
        Ok(Self { frames, sample })
    }
}

pub struct Pcm {
    bdl: CoherentArray<BufferDescriptor>,
    audio: CoherentArray<u32>,
    direction: Direction,
    run: Option<Run>,
    pub phase: Phase,
    cursor: Cursor,
    // Playback copies at application_frame and recycles retired periods in order.
    // Capture copies from application_frame up to the last complete period.
    application_frame: u64,
    recycled_frames: u64,
    fifo_frames: u64,
    pub irq_sequence: u64,
}

impl Pcm {
    pub fn new(dma: &DeviceDma, direction: Direction) -> crate::Result<Self> {
        let audio = coherent::<u32>(dma, BUFFER_FRAMES as usize)?;
        let mut bdl = coherent::<BufferDescriptor>(dma, PERIODS)?;
        let base = audio.dma_addr().as_u64();
        for index in 0..PERIODS {
            bdl.set_cpu(
                index,
                BufferDescriptor {
                    address: (base + (index * PERIOD_BYTES) as u64).to_le(),
                    length: (PERIOD_BYTES as u32).to_le(),
                    flags: 1u32.to_le(),
                },
            );
        }
        Ok(Self {
            bdl,
            audio,
            direction,
            run: None,
            phase: Phase::Idle,
            cursor: Cursor {
                frames: 0,
                sample: Sample::origin(0),
            },
            application_frame: 0,
            recycled_frames: 0,
            fifo_frames: 0,
            irq_sequence: 0,
        })
    }

    pub fn bdl_address(&self) -> u64 {
        self.bdl.dma_addr().as_u64()
    }

    pub fn validate(&self, run: Run) -> Result<(), Error> {
        if self.phase == Phase::Gone {
            return Err(Error::Gone);
        }
        if self.run != Some(run) {
            return Err(Error::BadState);
        }
        Ok(())
    }

    pub fn prepare(&mut self, run: Run, fifo_bytes: u32) -> Result<(), Error> {
        let fifo_frames = u64::from(fifo_bytes).div_ceil(FRAME_BYTES as u64);
        if fifo_frames >= PERIOD_FRAMES {
            return Err(Error::Unsupported);
        }
        self.fifo_frames = fifo_frames;
        self.application_frame = 0;
        self.recycled_frames = 0;
        self.irq_sequence = 0;
        self.cursor = Cursor {
            frames: 0,
            sample: Sample::origin(0),
        };
        // The descriptor is confirmed stopped before prepare. Audio is zeroed
        // anew so an unfilled playback tail cannot replay a former generation.
        self.audio
            .write_with_cpu(BUFFER_FRAMES as usize, |buffer| buffer.fill(0));
        self.run = Some(run);
        self.phase = Phase::Prepared;
        Ok(())
    }

    pub fn start(&mut self, now_ns: u64) -> Result<(), Error> {
        if self.direction == Direction::Playback && self.application_frame == 0 {
            return Err(Error::Again);
        }
        self.cursor.sample = Sample::origin(now_ns);
        self.phase = Phase::Running;
        Ok(())
    }

    pub fn retire(&mut self, how: Finish) {
        self.phase = Phase::Idle;
        if how == Finish::Abort {
            self.run = None;
        }
    }

    pub fn drain(&mut self) -> Result<bool, Error> {
        if self.direction != Direction::Playback {
            return Err(Error::Unsupported);
        }
        match self.phase {
            Phase::Prepared if self.application_frame == 0 => return Ok(true),
            Phase::Running => self.phase = Phase::Draining,
            Phase::Draining => {}
            Phase::Xrun => return Err(Error::Xrun),
            _ => return Err(Error::BadState),
        }
        // Require actual DMA progress through silence beyond the last PCM frame.
        // Cover the controller FIFO and the additional timer-driven QEMU queue.
        let tail = self
            .application_frame
            .saturating_add(CODEC_QUEUE_FRAMES + self.fifo_frames);
        Ok(self.cursor.frames >= tail)
    }

    pub fn progress(&self, run: Run) -> Result<Progress, Error> {
        self.validate(run)?;
        let (hw_frames, available) = match self.direction {
            Direction::Playback => (
                self.cursor.frames.min(self.application_frame),
                self.writable(),
            ),
            Direction::Capture => (
                self.completed_frames(),
                self.completed_frames() - self.application_frame,
            ),
        };
        if self.phase == Phase::Xrun {
            return Err(Error::Xrun);
        }
        Ok(Progress {
            hw_frames,
            available_frames: available as u32,
        })
    }

    fn writable(&self) -> u64 {
        if matches!(self.phase, Phase::Prepared | Phase::Running) {
            self.recycled_frames.saturating_add(BUFFER_FRAMES) - self.application_frame
        } else {
            0
        }
    }

    fn completed_frames(&self) -> u64 {
        self.cursor.frames / PERIOD_FRAMES * PERIOD_FRAMES
    }

    pub fn service(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        status: u32,
        sample: Sample,
    ) -> Result<bool, Error> {
        if !matches!(self.phase, Phase::Running | Phase::Draining) {
            return Ok(false);
        }
        let result = self.consume(io, sd, status, sample);
        self.record_xrun(result)
    }

    fn consume(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        status: u32,
        sample: Sample,
    ) -> Result<bool, Error> {
        if status & regs::STREAM_ERRORS != 0 {
            return Err(Error::Xrun);
        }
        let next = self.cursor.observe(sample, self.fifo_frames)?;
        if next.frames == self.cursor.frames {
            // IOC with an unchanged modulo cursor cannot describe valid new PCM.
            return Err(Error::Xrun);
        }
        self.cursor = next;
        if self.direction == Direction::Capture {
            if next.frames - self.application_frame >= BUFFER_FRAMES {
                return Err(Error::Xrun);
            }
            return Ok(true);
        }
        if self.phase == Phase::Running && next.frames > self.application_frame {
            return Err(Error::Xrun);
        }
        while self.recycled_frames < self.completed_frames() {
            let start = self.recycled_frames;
            let end = start + PERIOD_FRAMES;
            if start < self.application_frame {
                let until = start.checked_add(BUFFER_FRAMES).ok_or(Error::Xrun)?;
                let before = self.check_window(io, sd, self.cursor, end, until)?;
                for frame in start..end {
                    self.store_frame(frame, 0);
                }
                fence(Ordering::SeqCst);
                self.check_window(io, sd, before, end, until)?;
            }
            self.recycled_frames = end;
        }
        Ok(true)
    }

    pub fn write(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        run: Run,
        pcm: &[u8],
    ) -> Result<u32, Error> {
        self.validate(run)?;
        let result = self.write_pcm(io, sd, pcm);
        self.record_xrun(result)
    }

    fn write_pcm(&mut self, io: &impl HdaIo, sd: usize, pcm: &[u8]) -> Result<u32, Error> {
        if self.direction != Direction::Playback || !pcm.len().is_multiple_of(FRAME_BYTES) {
            return Err(Error::Invalid);
        }
        match self.phase {
            Phase::Prepared | Phase::Running => {}
            Phase::Xrun => return Err(Error::Xrun),
            _ => return Err(Error::BadState),
        }
        if pcm.is_empty() {
            return Ok(0);
        }
        let mut frames = self.writable().min((pcm.len() / FRAME_BYTES) as u64);
        let start = self.application_frame;
        let running = self.phase == Phase::Running;
        let before = if running {
            frames = frames.min(PERIOD_FRAMES);
            let live = self.live(io, sd, self.cursor)?;
            if live.frames > start {
                return Err(Error::Xrun);
            }
            if live.frames + self.fifo_frames + 1 >= start {
                return Err(Error::Again);
            }
            Some(live)
        } else {
            None
        };
        if frames == 0 {
            return Err(Error::Again);
        }
        let end = start.checked_add(frames).ok_or(Error::Xrun)?;
        let bytes = frames as usize * FRAME_BYTES;
        for (frame, sample) in (start..end).zip(pcm[..bytes].as_chunks::<FRAME_BYTES>().0.iter()) {
            self.store_frame(frame, u32::from_ne_bytes(*sample));
        }
        fence(Ordering::SeqCst);
        if let Some(before) = before {
            self.check_window(io, sd, before, end.saturating_sub(BUFFER_FRAMES), start)?;
        }
        self.application_frame = end;
        Ok(frames as u32)
    }

    pub fn read(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        run: Run,
        pcm: &mut [u8],
        staging: &mut [u8],
    ) -> Result<u32, Error> {
        self.validate(run)?;
        let result = self.read_pcm(io, sd, pcm, staging);
        self.record_xrun(result)
    }

    fn read_pcm(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        pcm: &mut [u8],
        staging: &mut [u8],
    ) -> Result<u32, Error> {
        if self.direction != Direction::Capture || !pcm.len().is_multiple_of(FRAME_BYTES) {
            return Err(Error::Invalid);
        }
        match self.phase {
            Phase::Running => {}
            Phase::Prepared => return Err(Error::Again),
            Phase::Xrun => return Err(Error::Xrun),
            _ => return Err(Error::BadState),
        }
        if pcm.is_empty() {
            return Ok(0);
        }
        let frames = (self.completed_frames() - self.application_frame)
            .min((pcm.len() / FRAME_BYTES) as u64)
            .min(PERIOD_FRAMES);
        if frames == 0 {
            return Err(Error::Again);
        }
        let start = self.application_frame;
        let end = start + frames;
        let until = start.checked_add(BUFFER_FRAMES).ok_or(Error::Xrun)?;
        let before = self.check_window(io, sd, self.cursor, end, until)?;
        let bytes = frames as usize * FRAME_BYTES;
        fence(Ordering::SeqCst);
        for (frame, sample) in
            (start..end).zip(staging[..bytes].as_chunks_mut::<FRAME_BYTES>().0.iter_mut())
        {
            *sample = self.load_frame(frame).to_ne_bytes();
        }
        fence(Ordering::SeqCst);
        self.check_window(io, sd, before, end, until)?;
        pcm[..bytes].copy_from_slice(&staging[..bytes]);
        self.application_frame = end;
        Ok(frames as u32)
    }

    fn live(&self, io: &impl HdaIo, sd: usize, previous: Cursor) -> Result<Cursor, Error> {
        previous.observe(Sample::read(io, sd), self.fifo_frames)
    }

    fn check_window(
        &self,
        io: &impl HdaIo,
        sd: usize,
        previous: Cursor,
        after: u64,
        until: u64,
    ) -> Result<Cursor, Error> {
        let live = self.live(io, sd, previous)?;
        if live.frames < after || live.frames.saturating_add(self.fifo_frames + 1) >= until {
            return Err(Error::Xrun);
        }
        Ok(live)
    }

    fn record_xrun<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if matches!(result, Err(Error::Xrun)) {
            self.phase = Phase::Xrun;
        }
        result
    }

    fn store_frame(&mut self, frame: u64, value: u32) {
        let index = (frame % BUFFER_FRAMES) as usize;
        // SAFETY: The aligned u32 index is inside the live coherent allocation.
        // The task owns CPU access. Volatile raw accesses avoid borrowing the DMA
        // storage, and the position checks bracket accesses while RUN is set.
        unsafe { self.audio.as_ptr().add(index).write_volatile(value) };
    }

    fn load_frame(&self, frame: u64) -> u32 {
        let index = (frame % BUFFER_FRAMES) as usize;
        // SAFETY: The aligned u32 is initialized and inside the live allocation.
        // The capture copy validates the DMA window before exposing these bytes.
        unsafe { self.audio.as_ptr().add(index).read_volatile() }
    }
}
