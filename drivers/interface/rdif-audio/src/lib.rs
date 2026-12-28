//! Portable interleaved PCM with separate control, data and hardware IRQ owners.
#![no_std]

extern crate alloc;

pub mod locking;

use alloc::boxed::Box;
#[cfg(not(target_has_atomic = "64"))]
use core::sync::atomic::AtomicU32;
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;
use core::{sync::atomic::Ordering, time::Duration};

pub use rdif_base::DriverGeneric;

/// Encoding of an interleaved channel sample. All-zero bytes encode silence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Format {
    /// Signed 16-bit little-endian integer PCM.
    S16Le,
    /// Signed 24-bit little-endian integer PCM packed into three bytes.
    S24PackedLe,
    /// Signed 24-bit sample in the low bits of a 32-bit little-endian container.
    S24In32LsbLe,
    /// Signed 32-bit little-endian integer PCM.
    S32Le,
    /// IEEE-754 binary32 little-endian floating-point PCM in `[-1.0, 1.0]`.
    F32Le,
}

impl Format {
    /// Number of bytes occupied by one channel sample.
    pub const fn sample_bytes(self) -> usize {
        match self {
            Self::S16Le => 2,
            Self::S24PackedLe => 3,
            Self::S24In32LsbLe | Self::S32Le | Self::F32Le => 4,
        }
    }
}

/// Direction of PCM frame flow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Frames flow from memory to the audio output.
    Playback,
    /// Frames flow from the audio input to memory.
    Capture,
}

/// A complete advertised configuration, with interleaved channels (L, R for stereo).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// Sample encoding used by every interleaved channel.
    pub format: Format,
    /// Sample rate in frames per second (hertz).
    pub rate_hz: u32,
    /// Number of interleaved channels; zero is invalid.
    pub channels: u16,
    /// Number of frames transferred in one period.
    pub period_frames: u32,
    /// Number of periods in the complete PCM ring buffer.
    pub periods: u16,
}

impl Config {
    /// Returns the interleaved frame size for a nonzero channel count.
    pub const fn frame_bytes(self) -> Option<usize> {
        if self.channels == 0 {
            return None;
        }
        self.format
            .sample_bytes()
            .checked_mul(self.channels as usize)
    }

    /// Returns the period size, rejecting zero or overflowing geometry.
    pub const fn period_bytes(self) -> Option<usize> {
        if self.rate_hz == 0 || self.period_frames == 0 || self.periods == 0 {
            return None;
        }
        match self.frame_bytes() {
            Some(frame_bytes) => frame_bytes.checked_mul(self.period_frames as usize),
            None => None,
        }
    }

    /// Returns the full PCM buffer size if representable on this target.
    pub const fn buffer_bytes(self) -> Option<usize> {
        match self.period_bytes() {
            Some(period_bytes) => period_bytes.checked_mul(self.periods as usize),
            None => None,
        }
    }
}

/// Backend-assigned identifier for one logical PCM stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct StreamId(
    /// Backend-defined numeric stream identifier.
    pub u16,
);

/// Identifier for one physical data queue owned by a [`DataGroup`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct GroupId(
    /// Backend-defined numeric group identifier.
    pub u16,
);

/// Device-local index into the IRQ sources published by the platform binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct IrqSourceId(
    /// Platform-local numeric interrupt source identifier.
    pub u16,
);

/// Device-local work mask representing data groups numbered 0 through 63.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GroupMask(u64);

impl GroupMask {
    /// Mask with no data-group bits set.
    pub const EMPTY: Self = Self(0);

    /// Returns a one-bit mask for `group`, or `None` when its index is 64 or greater.
    pub const fn for_group(group: GroupId) -> Option<Self> {
        match 1u64.checked_shl(group.0 as u32) {
            Some(bit) => Some(Self(bit)),
            None => None,
        }
    }

    /// Reports whether `group` is set; out-of-range indices return `false`.
    pub const fn contains(self, group: GroupId) -> bool {
        match Self::for_group(group) {
            Some(bit) => self.0 & bit.0 != 0,
            None => false,
        }
    }

    /// Returns `true` when no group bit is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the bitwise union of two group masks.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// A logical PCM stream and its physical data queue group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamInfo {
    /// Logical stream identifier used in control and data calls.
    pub id: StreamId,
    /// Playback or capture direction of the stream.
    pub direction: Direction,
    /// Data group that services this stream's physical queue.
    pub group: GroupId,
    /// Complete configurations advertised for this stream.
    pub configs: Box<[Config]>,
}

#[cfg(target_has_atomic = "64")]
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
#[cfg(not(target_has_atomic = "64"))]
static NEXT_GENERATION: AtomicU32 = AtomicU32::new(1);

#[cfg(target_has_atomic = "64")]
fn next_generation() -> Result<u64, Error> {
    NEXT_GENERATION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| Error::Device)
}

#[cfg(not(target_has_atomic = "64"))]
fn next_generation() -> Result<u64, Error> {
    NEXT_GENERATION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map(u64::from)
        .map_err(|_| Error::Device)
}

/// Identifies one configured stream session, including across different devices.
/// Backends must validate the stream, group, direction and generation for each operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Run {
    stream: StreamId,
    generation: u64,
}

impl Run {
    /// Allocates a fresh routing value for a backend preparing a stream.
    pub fn new(stream: StreamId) -> Result<Self, Error> {
        // The counter only supplies unique IDs. Each backend publishes its own state.
        let generation = next_generation()?;
        Ok(Self { stream, generation })
    }

    /// Returns the logical stream identifier this session is bound to.
    pub const fn stream(self) -> StreamId {
        self.stream
    }

    /// Returns the generation that distinguishes this run from reused routes.
    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// How a stream should stop and dispose of queued PCM data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Finish {
    /// Plays all previously accepted frames, then stops. Playback only.
    Drain,
    /// Cancels pending PCM and stops. May interrupt an in-progress drain.
    Abort,
}

/// Progress snapshot reported by a [`DataGroup`] after confirmed transfers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Progress {
    /// Monotonic count of valid frames confirmed transferred in this session.
    pub hw_frames: u64,
    /// Frames currently writable for playback or readable for capture.
    pub available_frames: u32,
}

/// A control operation can remain in flight while data owners continue servicing queues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlStep<T> {
    /// The control operation completed.
    Ready(
        /// Value produced by the completed operation.
        T,
    ),
    /// Service the work published by an interrupt before retrying.
    WaitIrq,
    /// Give the affected data group an opportunity to service task-side work,
    /// then retry the same control operation after this interval.
    RetryAfter(
        /// Delay before retrying the same control operation.
        Duration,
    ),
}

/// Work published by one bounded hard IRQ invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqAck {
    /// Whether this invocation acknowledged a real interrupt from its source.
    pub handled: bool,
    /// Whether task context must service [`Control`] work before retrying.
    pub control_work: bool,
    /// Data groups that were signalled and need task-side service.
    pub groups: GroupMask,
}

impl IrqAck {
    /// Acknowledgement reporting no handled interrupt and no published work.
    pub const NONE: Self = Self {
        handled: false,
        control_work: false,
        groups: GroupMask::EMPTY,
    };
}

/// Error returned by audio configuration, control, and frame-transfer operations.
#[derive(Clone, Copy, Debug, thiserror::Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum Error {
    /// Arguments, configuration, or a routing token are invalid.
    #[error("invalid PCM arguments or routing value")]
    Invalid,
    /// The requested format, configuration, or operation is not supported.
    #[error("unsupported PCM configuration or operation")]
    Unsupported,
    /// The operation is not valid in the stream's current state.
    #[error("operation is invalid in the current PCM state")]
    BadState,
    /// A required PCM resource is in use or temporarily unavailable.
    #[error("PCM resources are in use")]
    Busy,
    /// Temporary inability to transfer frames or make progress; service and retry.
    #[error("no PCM frames can be transferred yet")]
    Again,
    /// Playback underrun, capture overrun, or ambiguous DMA progress occurred.
    #[error("PCM underrun, overrun or ambiguous DMA progress")]
    Xrun,
    /// The audio device or stream is no longer available.
    #[error("audio device is no longer available")]
    Gone,
    /// Allocation of PCM buffers or state failed.
    #[error("audio buffer allocation failed")]
    NoMemory,
    /// A bounded wait or operation expired.
    #[error("audio operation timed out")]
    TimedOut,
    /// DMA quiescence was not confirmed. Hardware-visible resources remain quarantined.
    #[error("audio DMA shutdown could not be confirmed")]
    ShutdownUnconfirmed,
    /// The audio device reported an I/O or hardware error.
    #[error("audio device operation failed")]
    Device,
}

/// Single task-context owner of control operations and interrupt masking.
/// After a wait result, drive the indicated work and retry the same operation.
pub trait Control: Send + 'static {
    /// Validates and prepares a stream, leaving it stopped on success.
    /// A returned `Error::TimedOut` ends the attempt without reserving a run
    /// for it. A caller deadline while waiting for progress has no such guarantee.
    fn configure(&mut self, stream: StreamId, config: Config) -> Result<ControlStep<Run>, Error>;
    /// Explicitly starts a prepared stream.
    fn start(&mut self, run: Run) -> Result<ControlStep<()>, Error>;
    /// Seals submissions and stops one stream while unrelated streams remain usable.
    fn finish(&mut self, run: Run, how: Finish) -> Result<ControlStep<()>, Error>;
    /// Consumes a bounded amount of control work and reports whether any was processed.
    fn service(&mut self) -> Result<bool, Error>;
    /// Masks device interrupt sources after the streams have been stopped. The platform
    /// then disables, synchronizes and frees its IRQ actions before calling `shutdown`.
    fn quiesce_irqs(&mut self) -> Result<(), Error>;
    /// Permanently shuts down the device or reports unconfirmed DMA quiescence.
    fn shutdown(&mut self) -> Result<ControlStep<()>, Error>;
}

/// Task-context owner of one physical data queue, possibly serving multiple streams.
pub trait DataGroup: Send + 'static {
    /// Returns the data-group identifier used for routing and interrupt work.
    fn id(&self) -> GroupId;
    /// Maximum service interval for active streams whose device cannot signal
    /// normal PCM progress with an IRQ. Fault IRQs can still be present.
    fn service_interval(&self) -> Option<Duration> {
        None
    }
    /// Copies a prefix of complete frames and returns the number accepted. The slice
    /// may be reused immediately. A prepared stream can be prefilled without starting.
    fn write(&mut self, run: Run, pcm: &[u8]) -> Result<u32, Error>;
    /// Copies a prefix of complete frames and returns the number delivered.
    fn read(&mut self, run: Run, pcm: &mut [u8]) -> Result<u32, Error>;
    /// Returns a snapshot of progress last confirmed by the data owner.
    fn progress(&self, run: Run) -> Result<Progress, Error>;
    /// Processes bounded IRQ or timer work, reporting whether any progress occurred.
    fn service(&mut self) -> Result<bool, Error>;
}

/// Moved into a non-reentrant platform callback before device interrupts are enabled.
pub trait HardIrq: Send + 'static {
    /// Identifies and acknowledges sources, then publishes work to preallocated state.
    /// No PCM copying, queue draining, allocation or task-context locking is allowed here.
    fn ack(&mut self) -> IrqAck;
}

/// Hard-IRQ handler bound to one platform-local interrupt source.
pub struct IrqEndpoint {
    /// Platform-local identifier of the interrupt source serviced by `handler`.
    pub source_id: IrqSourceId,
    /// Exclusive non-reentrant handler invoked in hard-IRQ context.
    pub handler: Box<dyn HardIrq>,
}

/// Independently movable endpoints. Backing resources must outlive every endpoint
/// that can access them, regardless of drop order. DMA must be stopped or quarantined.
pub struct Parts {
    /// Logical streams and their advertised configurations.
    pub streams: Box<[StreamInfo]>,
    /// Task-context control owner for configuration, start, and shutdown.
    pub control: Box<dyn Control>,
    /// Physical data-queue owners addressed by [`GroupId`].
    pub groups: Box<[Box<dyn DataGroup>]>,
    /// Hard-IRQ endpoints to register before enabling device interrupts.
    pub irqs: Box<[IrqEndpoint]>,
}

/// Audio controller that can be split into independent control, data, and IRQ owners.
pub trait AudioDevice: DriverGeneric + Send + 'static {
    /// Transfers control, data queues and interrupt handlers to their respective owners.
    fn into_parts(self: Box<Self>) -> Result<Parts, Error>;
}
