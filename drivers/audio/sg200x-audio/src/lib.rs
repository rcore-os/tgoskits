// SPDX-License-Identifier: GPL-2.0-or-later
//! SG2002 mono S16_LE capture. The platform owns probing, time and scheduling.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc};
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, Ordering, fence},
    time::Duration,
};

pub use dma_api::DeviceDma;
pub use mmio_api::Mmio;
use rdif_audio::{
    AudioDevice, Config, Control, ControlStep, DataGroup, Direction, DriverGeneric, Finish, Format,
    GroupId, Parts, Progress, Run, StreamId, StreamInfo,
};
pub use rdif_audio::{
    Error,
    locking::{AudioLocks, TaskMutex},
};

mod dma;
mod frontend;
mod irq;
#[cfg(test)]
mod tests;

pub use frontend::AudioClockRegisters;

const STREAM: StreamId = StreamId(0);
const GROUP: GroupId = GroupId(0);
const CONTROL_RETRY: Duration = Duration::from_micros(100);
const CONTROL_TIMEOUT_NS: u64 = 10_000_000;

const SERVICE_INTERVAL: Duration = Duration::from_millis(1);

#[inline]
fn io_fence() {
    #[cfg(target_arch = "riscv64")]
    // SAFETY: The fence has no operands and orders both MMIO and memory accesses.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack));
    }

    // SG2002 hardware uses RV64. Other architectures also build the host model.
    #[cfg(not(target_arch = "riscv64"))]
    mbarrier::mb();
}

/// Owned mappings of the SG2002 audio and system DMA registers.
pub struct Resources {
    /// ADC analog frontend mapping, at least 0x20 bytes and 4-byte aligned.
    pub adc: Mmio,
    /// DAC analog control mapping, at least 0x24 bytes and 4-byte aligned.
    pub dac: Mmio,
    /// I2S0 capture controller mapping, at least 0x84 bytes and 4-byte aligned.
    pub i2s: Mmio,
    /// I2S0 MCLK/clock generator mapping, at least 0x68 bytes and 4-byte aligned.
    pub mclk: Mmio,
    /// AIAO subsystem control mapping, at least 0x64 bytes and 4-byte aligned.
    pub aiao: Mmio,
    /// Clock and reset generator mapping, at least 0x858 bytes and 4-byte aligned.
    pub crg: Mmio,
    /// Reset-controller mapping, at least 0x0c bytes and 4-byte aligned.
    pub reset: Mmio,
    /// System DMAC mapping, at least 0x900 bytes and 8-byte aligned.
    pub dma: Mmio,
    /// Board reference oscillator frequency in hertz; must be nonzero.
    pub oscillator_hz: u32,
}

/// Platform-reserved system DMAC channel and receive handshake route.
#[derive(Clone, Copy, Debug)]
pub struct DmaRoute {
    /// DMAC channel index in the range `0..8`.
    pub channel: u8,
    /// DMAC receive handshake/request selector in the range `0..16`.
    pub request: u8,
    /// DMAC master port used for memory accesses; must be `0` or `1`.
    pub memory_master: u8,
    /// DMAC master port used for peripheral accesses; must be `0` or `1`.
    pub peripheral_master: u8,
}

/// Capture device with one control endpoint, one task-serviced data group and
/// two fault IRQ endpoints (source 0: DMAC, source 1: I2S).
///
/// The supplied [`AudioLocks`] provider serializes task-side capture access.
/// Both task endpoints use nonblocking acquisition even during shutdown. The
/// IRQ endpoints acknowledge faults independently of this gate.
pub struct Sg200xAudio<L: AudioLocks> {
    locks: core::marker::PhantomData<fn() -> L>,
    capture: Capture,
    allocator: DeviceDma,
    route: DmaRoute,
    fifo: u64,
}

impl<L: AudioLocks> Sg200xAudio<L> {
    /// Reads the clock registers without changing firmware configuration.
    ///
    /// Use this before transferring the device to its endpoint owners.
    pub fn clock_registers(&self) -> AudioClockRegisters {
        self.capture.frontend.clock_registers()
    }

    /// Binds stopped hardware and keeps its register mappings alive.
    ///
    /// `now_ns` is a monotonic nanosecond clock usable from either task owner.
    /// It must be fast, non-blocking and must not re-enter the driver.
    ///
    /// # Safety
    /// The mappings must refer to the matching SG2002 audio and DMAC resources
    /// with device memory attributes. The platform must exclusively reserve ADC,
    /// I2S0, I2S3 MCLK, the audio fields used in the other mapped blocks, and
    /// the selected DMA channel, its handshake and its status/IRQ registers.
    /// The receive FIFO's physical MMIO address must be reachable by the DMAC
    /// at the same bus address. `allocator` must allocate for that controller.
    /// The platform must program the handshake route before construction,
    /// serialize shared DMAC/CRG/reset/AIAO setup and keep the clocks and global
    /// DMAC enable and IRQ gate stable in use. The platform must install both
    /// IRQ endpoints in non-reentrant callbacks before starting capture. A shared
    /// DMAC line may carry other channels, each with its own status ownership.
    /// After an unconfirmed stop the platform must keep the channel reserved
    /// until hardware quiescence is independently proven.
    pub unsafe fn new(
        resources: Resources,
        route: DmaRoute,
        allocator: DeviceDma,
        now_ns: fn() -> u64,
    ) -> Result<Self, Error> {
        for (mmio, minimum, alignment) in [
            (&resources.adc, 0x20, 4),
            (&resources.dac, 0x24, 4),
            (&resources.i2s, 0x84, 4),
            (&resources.mclk, 0x68, 4),
            (&resources.aiao, 0x64, 4),
            (&resources.crg, 0x858, 4),
            (&resources.reset, 0xc, 4),
            (&resources.dma, 0x900, 8),
        ] {
            if mmio.size() < minimum
                || !mmio.as_ptr().addr().is_multiple_of(alignment)
                || !mmio.phys_addr().as_usize().is_multiple_of(alignment)
            {
                return Err(Error::Invalid);
            }
        }
        if route.channel >= 8
            || route.request >= 16
            || route.memory_master > 1
            || route.peripheral_master > 1
            || resources.oscillator_hz == 0
        {
            return Err(Error::Invalid);
        }
        let Resources {
            adc,
            dac,
            i2s,
            mclk,
            aiao,
            crg,
            reset,
            dma,
            oscillator_hz,
        } = resources;
        let fifo = dma::fifo_address(&i2s)?;
        let channel = dma::Channel::new(dma, route)?;
        if i2s.read::<u32>(irq::I2S_ENABLE) != 0 || adc.read::<u32>(0) & 3 != 0 {
            return Err(Error::Busy);
        }
        let registers = Arc::new(irq::Registers::new(i2s, channel));
        registers.disarm();
        io_fence();
        registers.channel.initialize()?;
        let frontend = frontend::Frontend::new(adc, dac, mclk, aiao, crg, reset, oscillator_hz);
        let mut constraints = allocator.info().constraints();
        constraints.addr_mask &= u64::from(u32::MAX);
        let allocator = allocator.with_constraints(constraints);
        Ok(Self {
            locks: core::marker::PhantomData,
            capture: Capture {
                frontend,
                registers,
                now_ns,
                session: None,
                lifecycle: Lifecycle::Open,
            },
            allocator,
            route,
            fifo,
        })
    }
}

impl<L: AudioLocks> DriverGeneric for Sg200xAudio<L> {
    fn name(&self) -> &str {
        "SG2002 microphone"
    }
}

impl<L: AudioLocks> AudioDevice for Sg200xAudio<L> {
    fn into_parts(self: Box<Self>) -> Result<Parts, Error> {
        let Self {
            capture,
            allocator,
            route,
            fifo,
            ..
        } = *self;
        let clocks = capture.frontend.clock_registers();
        let configs: Box<[_]> = configurations()
            .filter(|config| clocks.divider(config.rate_hz).is_some())
            .collect();
        if configs.is_empty() {
            return Err(Error::Unsupported);
        }
        let registers = capture.registers.clone();
        let irqs = registers.endpoints();
        let capture = Arc::new(SharedCapture::<L> {
            state: L::Mutex::new(capture),
            closing: AtomicBool::new(false),
        });
        Ok(Parts {
            streams: Box::new([StreamInfo {
                id: STREAM,
                direction: Direction::Capture,
                group: GROUP,
                configs,
            }]),
            control: Box::new(ControlPort {
                capture: capture.clone(),
                allocator,
                route,
                fifo,
                registers,
                irqs_quiesced: false,
            }),
            groups: Box::new([Box::new(CaptureGroup(capture))]),
            irqs,
        })
    }
}

fn configurations() -> impl Iterator<Item = Config> {
    [16_000, 48_000].into_iter().flat_map(|rate_hz| {
        (dma::BLOCK_FRAMES..=8192)
            .step_by(dma::BLOCK_FRAMES as usize)
            .flat_map(move |period_frames| {
                (2..=16).rev().filter_map(move |periods| {
                    let config = Config {
                        format: Format::S16Le,
                        rate_hz,
                        channels: 1,
                        period_frames,
                        periods,
                    };
                    (dma::buffer_frames(config) <= 32768
                        && dma::safe_frames(config) > period_frames)
                        .then_some(config)
                })
            })
    })
}

// Only task owners access session state, using a non-blocking gate. The IRQ
// callbacks use only their source-local ack gates and the atomic fault latch.
struct SharedCapture<L: AudioLocks> {
    state: L::Mutex<Capture>,
    closing: AtomicBool,
}

impl<L: AudioLocks> SharedCapture<L> {
    fn try_access(&self) -> Option<CaptureAccess<'_, L>> {
        let mut state = self.state.try_lock()?;
        if self.closing.load(Ordering::Acquire) {
            state.close_on_drop();
        }
        Some(CaptureAccess {
            shared: self,
            state: Some(state),
        })
    }

    fn request_close(&self) {
        self.closing.store(true, Ordering::Release);
        // Pair with the fence after releasing the gate. Either we observe the
        // unlocked gate or its last owner observes this close request.
        fence(Ordering::SeqCst);
        self.close_if_requested();
    }

    fn close_if_requested(&self) {
        if self.closing.load(Ordering::Acquire)
            && let Some(mut state) = self.state.try_lock()
        {
            state.close_on_drop();
        }
    }
}

struct CaptureAccess<'a, L: AudioLocks> {
    shared: &'a SharedCapture<L>,
    state: Option<<L::Mutex<Capture> as TaskMutex<Capture>>::Guard<'a>>,
}

impl<L: AudioLocks> Deref for CaptureAccess<'_, L> {
    type Target = Capture;

    fn deref(&self) -> &Capture {
        self.state
            .as_deref()
            .expect("live capture access owns the gate")
    }
}

impl<L: AudioLocks> DerefMut for CaptureAccess<'_, L> {
    fn deref_mut(&mut self) -> &mut Capture {
        self.state
            .as_deref_mut()
            .expect("live capture access owns the gate")
    }
}

impl<L: AudioLocks> Drop for CaptureAccess<'_, L> {
    fn drop(&mut self) {
        drop(self.state.take());
        fence(Ordering::SeqCst);
        self.shared.close_if_requested();
    }
}

struct ControlPort<L: AudioLocks> {
    capture: Arc<SharedCapture<L>>,
    allocator: DeviceDma,
    route: DmaRoute,
    fifo: u64,
    registers: Arc<irq::Registers>,
    irqs_quiesced: bool,
}

impl<L: AudioLocks> Control for ControlPort<L> {
    fn configure(&mut self, stream: StreamId, config: Config) -> Result<ControlStep<Run>, Error> {
        if stream != STREAM {
            return Err(Error::Invalid);
        }
        if self.irqs_quiesced {
            return Err(Error::Gone);
        }
        {
            let Some(mut capture) = self.capture.try_access() else {
                return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
            };
            capture.check_open()?;
            if let Some(session) = &capture.session {
                if !matches!(session.phase, Phase::Preparing(_)) || session.ring.config != config {
                    return Err(Error::Busy);
                }
                return capture.poll_prepare();
            }
        }
        if config.buffer_bytes().is_none() {
            return Err(Error::Invalid);
        }
        if !configurations().any(|supported| supported == config) {
            return Err(Error::Unsupported);
        }
        // DMA allocation may call into the platform, so it runs outside the gate.
        let ring = dma::Ring::new(&self.allocator, self.route, self.fifo, config)?;
        let run = Run::new(stream)?;
        let Some(mut capture) = self.capture.try_access() else {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        };
        capture.check_open()?;
        capture
            .frontend
            .begin_prepare(&capture.registers.i2s, config.rate_hz)?;
        capture.session = Some(Session {
            run,
            ring,
            phase: Phase::Preparing((capture.now_ns)()),
            cursor: dma::Cursor::default(),
            delivered: 0,
        });
        capture.poll_prepare()
    }

    fn start(&mut self, run: Run) -> Result<ControlStep<()>, Error> {
        let Some(mut capture) = self.capture.try_access() else {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        };
        capture.validate_run(run)?;
        if self.irqs_quiesced {
            return Err(Error::Gone);
        }
        capture.start(run)
    }

    fn finish(&mut self, run: Run, how: Finish) -> Result<ControlStep<()>, Error> {
        let Some(mut capture) = self.capture.try_access() else {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        };
        capture.validate_run(run)?;
        if how == Finish::Drain {
            return Err(Error::Unsupported);
        }
        capture.stop_session()
    }

    fn service(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

    fn quiesce_irqs(&mut self) -> Result<(), Error> {
        // Only control can arm. Mask independently of any in-flight queue
        // work, which can only disable the same sources during fault recovery.
        self.irqs_quiesced = true;
        self.registers.disarm();
        io_fence();
        Ok(())
    }

    fn shutdown(&mut self) -> Result<ControlStep<()>, Error> {
        let Some(mut capture) = self.capture.try_access() else {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        };
        capture.shutdown()
    }
}

impl<L: AudioLocks> Drop for ControlPort<L> {
    fn drop(&mut self) {
        self.capture.request_close();
    }
}

struct CaptureGroup<L: AudioLocks>(Arc<SharedCapture<L>>);

impl<L: AudioLocks> DataGroup for CaptureGroup<L> {
    fn id(&self) -> GroupId {
        GROUP
    }

    fn service_interval(&self) -> Option<Duration> {
        Some(SERVICE_INTERVAL)
    }

    fn write(&mut self, run: Run, _: &[u8]) -> Result<u32, Error> {
        self.0.try_access().ok_or(Error::Again)?.validate_run(run)?;
        Err(Error::Unsupported)
    }

    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, Error> {
        self.0.try_access().ok_or(Error::Again)?.read(run, pcm)
    }

    fn progress(&self, run: Run) -> Result<Progress, Error> {
        self.0
            .try_access()
            .ok_or(Error::Again)?
            .validate_run(run)?
            .progress()
    }

    fn service(&mut self) -> Result<bool, Error> {
        let Some(mut capture) = self.0.try_access() else {
            return Ok(false);
        };
        capture.check_open()?;
        capture.observe()
    }
}

impl<L: AudioLocks> Drop for CaptureGroup<L> {
    fn drop(&mut self) {
        self.0.request_close();
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Preparing(u64),
    Prepared,
    Running,
    Faulted { error: Error, stopping_since: u64 },
    Stopping(u64),
    RollingBackStart(u64),
    StoppedWithError(Error),
}

struct Session {
    run: Run,
    ring: dma::Ring,
    phase: Phase,
    cursor: dma::Cursor,
    delivered: u64,
}

impl Session {
    fn progress(&self) -> Result<Progress, Error> {
        match self.phase {
            Phase::Prepared | Phase::Running => Ok(Progress {
                hw_frames: self.cursor.frames,
                available_frames: (self.cursor.frames - self.delivered) as u32,
            }),
            Phase::Faulted { error, .. } | Phase::StoppedWithError(error) => Err(error),
            Phase::Preparing(_) | Phase::Stopping(_) | Phase::RollingBackStart(_) => {
                Err(Error::BadState)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Lifecycle {
    Open,
    Closing,
    Closed,
    Quarantined,
}

struct Capture {
    frontend: frontend::Frontend,
    registers: Arc<irq::Registers>,
    now_ns: fn() -> u64,
    session: Option<Session>,
    lifecycle: Lifecycle,
}

impl Capture {
    fn check_open(&self) -> Result<(), Error> {
        match self.lifecycle {
            Lifecycle::Open => Ok(()),
            Lifecycle::Closing | Lifecycle::Closed => Err(Error::Gone),
            Lifecycle::Quarantined => Err(Error::ShutdownUnconfirmed),
        }
    }

    fn validate_run(&self, run: Run) -> Result<&Session, Error> {
        self.check_open()?;
        self.session
            .as_ref()
            .filter(|session| session.run == run)
            .ok_or(Error::Invalid)
    }

    fn poll_prepare(&mut self) -> Result<ControlStep<Run>, Error> {
        let session = self.session.as_mut().ok_or(Error::BadState)?;
        let Phase::Preparing(since) = session.phase else {
            return Err(Error::BadState);
        };
        let error = match self.frontend.poll_prepare(&self.registers.i2s) {
            Ok(true) => {
                session.phase = Phase::Prepared;
                return Ok(ControlStep::Ready(session.run));
            }
            Ok(false) if (self.now_ns)().saturating_sub(since) < CONTROL_TIMEOUT_NS => {
                return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
            }
            Ok(false) => Error::TimedOut,
            Err(error) => error,
        };
        self.frontend.cancel_prepare(&self.registers.i2s);
        self.session = None;
        Err(error)
    }

    fn start(&mut self, run: Run) -> Result<ControlStep<()>, Error> {
        match self.validate_run(run)?.phase {
            Phase::Prepared => (),
            Phase::RollingBackStart(since) => return self.finish_start_rollback(since),
            _ => return Err(Error::BadState),
        }
        if !self.registers.prepare_irqs()? {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        }
        let session = self.session.as_mut().ok_or(Error::Invalid)?;
        session.cursor.last_ns = (self.now_ns)();
        session.phase = Phase::Running;
        self.registers.channel.start(&session.ring);
        if self.registers.channel.check_started().is_ok() {
            self.registers.arm();
            self.registers.set_capture_enabled(true);
            io_fence();
            if self.registers.capture_enable() == 1 {
                return Ok(ControlStep::Ready(()));
            }
        }
        let since = self.request_hardware_stop();
        self.session.as_mut().ok_or(Error::Invalid)?.phase = Phase::RollingBackStart(since);
        self.finish_start_rollback(since)
    }

    fn finish_start_rollback(&mut self, since: u64) -> Result<ControlStep<()>, Error> {
        if !self.confirm_stop(since)? {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        }
        // The caller still owns this Run and must be able to abort it.
        self.session.as_mut().ok_or(Error::Invalid)?.phase = Phase::StoppedWithError(Error::Device);
        Err(Error::Device)
    }

    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, Error> {
        let session = self.validate_run(run)?;
        match session.phase {
            Phase::Running => (),
            Phase::Faulted { error, .. } | Phase::StoppedWithError(error) => return Err(error),
            _ => return Err(Error::BadState),
        }
        if !pcm.len().is_multiple_of(2) {
            return Err(Error::Invalid);
        }
        if pcm.is_empty() {
            return Ok(0);
        }
        self.observe()?;
        let session = self.validate_run(run)?;
        let ready = session
            .progress()?
            .available_frames
            .min(session.ring.config.period_frames);
        let count = (pcm.len() / 2).min(ready as usize);
        if count == 0 {
            return Err(Error::Again);
        }
        session.ring.copy(session.delivered, &mut pcm[..count * 2]);
        // DMA may have overwritten unread data while copying. Commit only
        // after the second observation accepts the entire copied range.
        self.observe()?;
        let session = self.session.as_mut().ok_or(Error::Invalid)?;
        session.delivered += count as u64;
        Ok(count as u32)
    }

    fn observe(&mut self) -> Result<bool, Error> {
        let Some(session) = &mut self.session else {
            return Ok(false);
        };
        match session.phase {
            Phase::Running => (),
            Phase::Faulted {
                error,
                stopping_since,
            } => {
                if self.confirm_stop(stopping_since)? {
                    self.session.as_mut().ok_or(Error::BadState)?.phase =
                        Phase::StoppedWithError(error);
                }
                return Err(error);
            }
            Phase::StoppedWithError(error) => return Err(error),
            _ => return Ok(false),
        }
        let result = Self::observe_running(&self.registers, self.now_ns, session);
        if let Err(error) = result {
            let stopping_since = self.request_hardware_stop();
            if let Some(session) = &mut self.session {
                session.phase = Phase::Faulted {
                    error,
                    stopping_since,
                };
            }
        }
        result
    }

    fn observe_running(
        registers: &irq::Registers,
        now_ns: fn() -> u64,
        session: &mut Session,
    ) -> Result<bool, Error> {
        registers.check_faults()?;
        registers.channel.check_started()?;
        if registers.capture_enable() != 1 {
            return Err(Error::Device);
        }
        let previous = session.cursor.frames;
        let before = now_ns();
        let position = registers.channel.position(&session.ring)?;
        let after = now_ns();
        let config = session.ring.config;
        session.cursor.advance(position, before, after, config)?;
        if session.cursor.frames - session.delivered > u64::from(dma::safe_frames(config)) {
            return Err(Error::Xrun);
        }
        Ok(session.cursor.frames != previous)
    }

    fn request_hardware_stop(&self) -> u64 {
        self.registers.disarm();
        io_fence();
        // Keep I2S available while the DMAC drains its outstanding bus accesses.
        self.registers.channel.request_disable();
        (self.now_ns)()
    }

    fn disable_frontend(&self) {
        self.registers.set_capture_enabled(false);
        io_fence();
        self.frontend.disable();
        io_fence();
    }

    fn stop_session(&mut self) -> Result<ControlStep<()>, Error> {
        let since = match self.session.as_ref().map(|session| session.phase) {
            None => return Ok(ControlStep::Ready(())),
            Some(Phase::Preparing(_) | Phase::Prepared) => {
                self.frontend.cancel_prepare(&self.registers.i2s);
                self.session = None;
                return Ok(ControlStep::Ready(()));
            }
            Some(Phase::StoppedWithError(_)) => {
                self.session = None;
                return Ok(ControlStep::Ready(()));
            }
            Some(Phase::Running) => {
                let since = self.request_hardware_stop();
                self.session.as_mut().ok_or(Error::BadState)?.phase = Phase::Stopping(since);
                since
            }
            Some(Phase::Stopping(since) | Phase::RollingBackStart(since)) => since,
            Some(Phase::Faulted { stopping_since, .. }) => stopping_since,
        };
        if !self.confirm_stop(since)? {
            return Ok(ControlStep::RetryAfter(CONTROL_RETRY));
        }
        self.session = None;
        Ok(ControlStep::Ready(()))
    }

    fn confirm_stop(&mut self, since: u64) -> Result<bool, Error> {
        match self.poll_stop(since) {
            Ok(stopped) => Ok(stopped),
            Err(error) => {
                self.disable_frontend();
                self.quarantine();
                Err(error)
            }
        }
    }

    fn poll_stop(&self, since: u64) -> Result<bool, Error> {
        if self.registers.channel.poll_disabled()? {
            self.disable_frontend();
            if self.registers.capture_enable() != 0 {
                return Err(Error::ShutdownUnconfirmed);
            }
            io_fence();
            return Ok(true);
        }
        if (self.now_ns)().saturating_sub(since) >= CONTROL_TIMEOUT_NS {
            return Err(Error::ShutdownUnconfirmed);
        }
        Ok(false)
    }

    fn quarantine(&mut self) {
        self.lifecycle = Lifecycle::Quarantined;
        if let Some(session) = self.session.take() {
            // Both coherent allocations and their DMA backend must survive an
            // unconfirmed stop. No path can read, reuse or free them afterwards.
            core::mem::forget(session.ring);
        }
    }

    fn shutdown(&mut self) -> Result<ControlStep<()>, Error> {
        match self.lifecycle {
            Lifecycle::Closed => return Ok(ControlStep::Ready(())),
            Lifecycle::Quarantined => return Err(Error::ShutdownUnconfirmed),
            Lifecycle::Open | Lifecycle::Closing => self.lifecycle = Lifecycle::Closing,
        }
        let step = self.stop_session()?;
        if step == ControlStep::Ready(()) {
            self.lifecycle = Lifecycle::Closed;
        }
        Ok(step)
    }

    fn close_on_drop(&mut self) {
        if matches!(self.lifecycle, Lifecycle::Open | Lifecycle::Closing) {
            self.lifecycle = Lifecycle::Closing;
            if self.stop_without_retry().is_ok() {
                self.lifecycle = Lifecycle::Closed;
            }
        }
    }

    fn stop_without_retry(&mut self) -> Result<(), Error> {
        // Drop has no caller to retry. Give the DMAC a bounded chance to
        // drain before quarantining the ring.
        for _ in 0..100_000 {
            if self.stop_session()? == ControlStep::Ready(()) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        self.disable_frontend();
        self.quarantine();
        Err(Error::ShutdownUnconfirmed)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.close_on_drop();
    }
}
