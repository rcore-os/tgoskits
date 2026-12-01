//! Per-descriptor DMA and copy accounting for the HDA cyclic buffer.
use alloc::{boxed::Box, vec};
use core::{
    ops::Range,
    sync::atomic::{Ordering, fence},
};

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
    periods: 8,
};
const FRAME_BYTES: usize = 4;
const PERIOD_FRAMES: u64 = CONFIG.period_frames as u64;
const PERIODS: usize = CONFIG.periods as usize;
pub const PERIOD_BYTES: usize = PERIOD_FRAMES as usize * FRAME_BYTES;
const BUFFER_FRAMES: u64 = PERIOD_FRAMES * PERIODS as u64;
pub const BUFFER_BYTES: usize = BUFFER_FRAMES as usize * FRAME_BYTES;
// QEMU's timer-driven codec has an additional 8192-byte queue in each direction.
pub const CODEC_QUEUE_FRAMES: u64 = 8192 / FRAME_BYTES as u64;
const UNWRITTEN_CAPTURE_FRAME: u32 = 0xa5a5_a5a5;
pub const NO_DMA_POSITION: u32 = u32::MAX;
const COMMIT_FRAMES: u64 = 256;

struct PlaybackWindow {
    retired_through: u64,
    next_access: u64,
}

enum PlaybackContents {
    Silence,
    Staging,
}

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
    pub dma_position_bytes: u32,
    pub earliest_ns: u64,
    pub latest_ns: u64,
}

impl Sample {
    pub fn read(io: &impl HdaIo, sd: usize) -> Self {
        Self::with_dma_position(io, sd, || None)
    }

    pub fn with_dma_position(
        io: &impl HdaIo,
        sd: usize,
        read_position: impl FnOnce() -> Option<u32>,
    ) -> Self {
        let earliest_ns = io.now_ns();
        // Read the DMA witness first so the later link position bounds it.
        let dma_position_bytes = read_position().unwrap_or(NO_DMA_POSITION);
        let position_bytes = io.read(sd + regs::SD_LPIB, Dword);
        let latest_ns = io.now_ns();
        Self {
            position_bytes,
            dma_position_bytes,
            earliest_ns,
            latest_ns,
        }
    }

    pub fn origin(earliest_ns: u64) -> Self {
        Self {
            position_bytes: 0,
            dma_position_bytes: 0,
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
    fn origin(now_ns: u64) -> Self {
        Self {
            frames: 0,
            sample: Sample::origin(now_ns),
        }
    }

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
    playback_staging: Option<Box<[u32]>>,
    direction: Direction,
    run: Option<Run>,
    pub phase: Phase,
    cursor: Cursor,
    capture_dma: Cursor,
    // Playback copies at application_frame and recycles retired periods in order.
    // Capture copies from application_frame up to the observed DMA position.
    application_frame: u64,
    published_frames: u64,
    recycled_frames: u64,
    fifo_frames: u64,
    playback_burst_frames: u64,
    pub irq_sequence: u64,
}

impl Pcm {
    pub fn new(
        dma: &DeviceDma,
        direction: Direction,
        playback_burst_frames: u64,
    ) -> crate::Result<Self> {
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
            playback_staging: (direction == Direction::Playback)
                .then(|| vec![0; BUFFER_FRAMES as usize].into_boxed_slice()),
            direction,
            run: None,
            phase: Phase::Idle,
            cursor: Cursor::origin(0),
            capture_dma: Cursor::origin(0),
            application_frame: 0,
            published_frames: 0,
            recycled_frames: 0,
            fifo_frames: 0,
            playback_burst_frames,
            irq_sequence: 0,
        })
    }

    pub fn bdl_address(&self) -> u64 {
        self.bdl.dma_addr().as_u64()
    }

    pub fn quarantine_dma(self) {
        // The descriptor may still access these two allocations. The staging
        // buffer is CPU-only and is released normally.
        core::mem::forget((self.bdl, self.audio));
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
        if fifo_frames >= PERIOD_FRAMES
            || (self.direction == Direction::Capture && fifo_bytes < FRAME_BYTES as u32)
        {
            return Err(Error::Unsupported);
        }
        self.fifo_frames = fifo_frames;
        self.application_frame = 0;
        self.published_frames = 0;
        self.recycled_frames = 0;
        self.irq_sequence = 0;
        self.cursor = Cursor::origin(0);
        self.capture_dma = Cursor::origin(0);
        // The descriptor is confirmed stopped before prepare. Unfilled
        // playback is silence, and capture starts with a nonzero pattern so
        // a false hardware completion cannot pass a silence check.
        let initial = match self.direction {
            Direction::Playback => 0,
            Direction::Capture => UNWRITTEN_CAPTURE_FRAME,
        };
        self.audio
            .write_with_cpu(BUFFER_FRAMES as usize, |buffer| buffer.fill(initial));
        self.run = Some(run);
        self.phase = Phase::Prepared;
        Ok(())
    }

    pub fn start(&mut self, now_ns: u64) -> Result<(), Error> {
        if self.direction == Direction::Playback && self.application_frame == 0 {
            return Err(Error::Again);
        }
        self.cursor = Cursor::origin(now_ns);
        self.capture_dma = Cursor::origin(now_ns);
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
        Ok(self.published_frames == self.application_frame && self.cursor.frames >= tail)
    }

    pub fn progress(&self, run: Run) -> Result<Progress, Error> {
        self.validate(run)?;
        let (hw_frames, available) = match self.direction {
            Direction::Playback => (
                self.cursor.frames.min(self.published_frames),
                self.writable(),
            ),
            Direction::Capture => (
                self.capture_dma.frames,
                self.capture_dma.frames - self.application_frame,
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
            // HDA 1.0a §3.3.32 publishes capture position after the
            // corresponding writes reach globally visible memory. LPIB
            // can bound overwrite but cannot publish any readable bytes.
            let dma = self.capture_dma.observe(
                Sample {
                    position_bytes: sample.dma_position_bytes,
                    ..sample
                },
                self.fifo_frames,
            )?;
            if dma.frames > next.frames {
                return Err(Error::Xrun);
            }
            self.capture_dma = dma;
            return Ok(true);
        }
        if next.frames > self.published_frames
            && (self.phase == Phase::Running || self.published_frames < self.application_frame)
        {
            return Err(Error::Xrun);
        }
        self.recycle_playback(io, sd)?;
        self.publish_playback(io, sd)?;
        Ok(true)
    }

    fn recycle_playback(&mut self, io: &impl HdaIo, sd: usize) -> Result<(), Error> {
        while self.recycled_frames < self.completed_frames() {
            let start = self.recycled_frames;
            let end = start + PERIOD_FRAMES;
            if start < self.published_frames {
                let window = PlaybackWindow {
                    retired_through: end,
                    next_access: start.checked_add(BUFFER_FRAMES).ok_or(Error::Xrun)?,
                };
                let mut chunk = start;
                while chunk < end {
                    let chunk_end = end.min(chunk + COMMIT_FRAMES);
                    self.commit_playback(
                        io,
                        sd,
                        chunk..chunk_end,
                        &window,
                        PlaybackContents::Silence,
                    )?;
                    chunk = chunk_end;
                }
            }
            self.recycled_frames = end;
        }
        Ok(())
    }

    fn publish_playback(&mut self, io: &impl HdaIo, sd: usize) -> Result<(), Error> {
        while self.published_frames < self.application_frame {
            let start = self.published_frames;
            let end = self
                .application_frame
                .min(start.saturating_add(COMMIT_FRAMES));
            let window = PlaybackWindow {
                retired_through: end.saturating_sub(BUFFER_FRAMES),
                next_access: start,
            };
            self.commit_playback(io, sd, start..end, &window, PlaybackContents::Staging)?;
            self.published_frames = end;
        }
        Ok(())
    }

    fn commit_playback(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        frames: Range<u64>,
        window: &PlaybackWindow,
        contents: PlaybackContents,
    ) -> Result<(), Error> {
        // The platform can exclude guest scheduling across these two samples
        // and at most COMMIT_FRAMES raw stores. DMA does not acquire this guard.
        io.with_playback_dma_commit(|| {
            let before =
                self.playback_window(io, sd, window.retired_through, window.next_access)?;
            for frame in frames {
                let value = match contents {
                    PlaybackContents::Silence => 0,
                    PlaybackContents::Staging => {
                        let staging = self.playback_staging.as_ref().ok_or(Error::BadState)?;
                        staging[(frame % BUFFER_FRAMES) as usize]
                    }
                };
                self.store_frame(frame, value);
            }
            fence(Ordering::SeqCst);
            self.check_window(io, sd, before, window.retired_through, window.next_access)?;
            Ok(())
        })
    }

    fn playback_window(
        &self,
        io: &impl HdaIo,
        sd: usize,
        after: u64,
        until: u64,
    ) -> Result<Cursor, Error> {
        let live = self.check_window(io, sd, self.cursor, after, until)?;
        if live
            .frames
            .saturating_add(self.fifo_frames + self.playback_burst_frames + 1)
            >= until
        {
            return Err(Error::Xrun);
        }
        Ok(live)
    }

    pub fn write(
        &mut self,
        io: &impl HdaIo,
        sd: usize,
        run: Run,
        pcm: &[u8],
    ) -> Result<u32, Error> {
        self.validate(run)?;
        let result = self.stage_pcm(pcm).and_then(|accepted| {
            if accepted != 0 && self.phase == Phase::Running && self.irq_sequence != 0 {
                // Previously consumed IOC work already authorized the
                // retired space. Copy the caller's bytes into staging before
                // taking a fresh hardware window, then commit immediately.
                self.publish_playback(io, sd)?;
            }
            Ok(accepted)
        });
        self.record_xrun(result)
    }

    fn stage_pcm(&mut self, pcm: &[u8]) -> Result<u32, Error> {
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
        let frames = self.writable().min((pcm.len() / FRAME_BYTES) as u64);
        let start = self.application_frame;
        if frames == 0 {
            return Err(Error::Again);
        }
        let end = start.checked_add(frames).ok_or(Error::Xrun)?;
        let bytes = frames as usize * FRAME_BYTES;
        let samples = (start..end).zip(pcm[..bytes].as_chunks::<FRAME_BYTES>().0.iter());
        if self.phase == Phase::Prepared {
            for (frame, sample) in samples {
                self.store_frame(frame, u32::from_ne_bytes(*sample));
            }
            self.published_frames = end;
        } else {
            // The caller can reuse its slice immediately. IRQ service alone
            // must already have been consumed before live DMA commit.
            let staging = self.playback_staging.as_mut().ok_or(Error::BadState)?;
            for (frame, sample) in samples {
                staging[(frame % BUFFER_FRAMES) as usize] = u32::from_ne_bytes(*sample);
            }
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
        let frames = (self.capture_dma.frames - self.application_frame)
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
        // The task owns CPU access, and a volatile raw store creates no reference
        // into the cyclic DMA memory. A live commit relies on a scheduling lead;
        // a missed deadline is an Xrun and cannot undo PCM already read by DMA.
        unsafe { self.audio.as_ptr().add(index).write_volatile(value) };
    }

    fn load_frame(&self, frame: u64) -> u32 {
        let index = (frame % BUFFER_FRAMES) as usize;
        // SAFETY: The aligned u32 is initialized and inside the live allocation.
        // The capture copy validates the DMA window before exposing these bytes.
        unsafe { self.audio.as_ptr().add(index).read_volatile() }
    }
}
