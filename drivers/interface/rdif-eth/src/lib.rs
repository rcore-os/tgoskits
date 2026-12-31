//! Network device driver interface and runtime handoff types.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, string::String, vec::Vec};
use core::{fmt, num::NonZeroUsize, ptr::NonNull};

mod queue_stop;

pub use dma_api;
pub use queue_stop::QueueStopState;
pub use rdif_base::{DriverGeneric, KError, io};
use zeroize::Zeroize;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// Errors that can occur during network device operations.
#[derive(thiserror::Error, Debug)]
pub enum NetError {
    /// Deferred hardware identification found no device handled by this
    /// network driver. The runtime may omit the unpublished poll group after
    /// cancelling startup and synchronizing its IRQ callbacks.
    #[error("Network device is not present")]
    DeviceNotPresent,

    /// The requested operation is not supported by the device.
    #[error("Operation not supported")]
    NotSupported,

    /// The operation can make progress after a queue IRQ or an explicit
    /// task-side device event (for example, a queue-full completion).
    ///
    /// The runtime retains the returned DMA token, rearms the interrupt source,
    /// and does not busy-poll this condition. Drivers must use a different
    /// error when no future event can make the operation ready.
    #[error("Operation should be retried")]
    Retry,

    /// Insufficient memory to complete the operation.
    #[error("Insufficient memory")]
    NoMemory,

    /// The network link is down.
    #[error("Link down")]
    LinkDown,

    /// The device parts or queue topology violate the runtime contract.
    #[error("Invalid network device parts")]
    InvalidParts,

    /// The queue or device has been stopped and rejects new work.
    #[error("Network queue stopped")]
    Stopped,

    /// The device cannot provide the required interrupt/rearm semantics.
    #[error("Required network interrupt semantics are unavailable")]
    IrqUnavailable,

    /// Hardware DMA shutdown could not be confirmed, so device-owned backing
    /// must remain quarantined instead of being released.
    #[error("Network DMA shutdown could not be confirmed")]
    DmaShutdownUnconfirmed,

    /// An unspecified error occurred.
    #[error("Other error: {0}")]
    Other(#[doc = "The underlying source error."] Box<dyn core::error::Error + Send + Sync>),
}

impl From<NetError> for io::ErrorKind {
    fn from(value: NetError) -> Self {
        match value {
            NetError::DeviceNotPresent => io::ErrorKind::NotAvailable,
            NetError::NotSupported => io::ErrorKind::Unsupported,
            NetError::Retry => io::ErrorKind::Interrupted,
            NetError::NoMemory => io::ErrorKind::OutOfMemory,
            NetError::LinkDown => io::ErrorKind::NotAvailable,
            NetError::InvalidParts => io::ErrorKind::InvalidData,
            NetError::Stopped => io::ErrorKind::NotAvailable,
            NetError::IrqUnavailable => io::ErrorKind::Unsupported,
            NetError::DmaShutdownUnconfirmed => io::ErrorKind::NotAvailable,
            NetError::Other(e) => io::ErrorKind::Other(e),
        }
    }
}

impl From<dma_api::DmaError> for NetError {
    fn from(value: dma_api::DmaError) -> Self {
        match value {
            dma_api::DmaError::NoMemory => NetError::NoMemory,
            e => NetError::Other(Box::new(e)),
        }
    }
}

impl From<dma_api::DmaAccessError> for NetError {
    fn from(value: dma_api::DmaAccessError) -> Self {
        match value {
            dma_api::DmaAccessError::Dma(err) => err.into(),
            dma_api::DmaAccessError::Full | dma_api::DmaAccessError::Busy => NetError::Retry,
            dma_api::DmaAccessError::Quarantined | dma_api::DmaAccessError::Closed => {
                NetError::Stopped
            }
            dma_api::DmaAccessError::Unsupported(_) => NetError::NotSupported,
            dma_api::DmaAccessError::IdExhausted => NetError::NoMemory,
            dma_api::DmaAccessError::RetirementFailed => NetError::DmaShutdownUnconfirmed,
            dma_api::DmaAccessError::CoherencyMismatch
            | dma_api::DmaAccessError::LengthOverflow
            | dma_api::DmaAccessError::TooManySegments { .. }
            | dma_api::DmaAccessError::WrongOwner
            | dma_api::DmaAccessError::Direction { .. }
            | dma_api::DmaAccessError::InvalidArgument(_)
            | dma_api::DmaAccessError::CpuAccessUnsupported
            | dma_api::DmaAccessError::UnknownLease => NetError::InvalidParts,
        }
    }
}

#[derive(Debug)]
struct DmaHandoffRollbackError {
    handoff: NetError,
    rollback: NetError,
}

impl fmt::Display for DmaHandoffRollbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DMA handoff failed: {}; restoring CPU ownership also failed: {}",
            self.handoff, self.rollback
        )
    }
}

impl core::error::Error for DmaHandoffRollbackError {}

// ---------------------------------------------------------------------------
// DMA buffer helpers
// ---------------------------------------------------------------------------

/// Queue configuration needed by the upper layer DMA pool.
#[derive(Debug, Clone, Copy)]
pub struct QueueConfig {
    /// DMA addressing mask for the device.
    pub dma_mask: u64,

    /// Required alignment for buffer addresses (in bytes).
    pub align: usize,

    /// DMA packet buffer size in bytes.
    pub buf_size: usize,

    /// Descriptor ring size.
    pub ring_size: usize,
}

/// Transport checksums a transmit queue can calculate for complete packets.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TxChecksumCapabilities(u8);

impl TxChecksumCapabilities {
    /// The queue does not calculate transport checksums.
    pub const NONE: Self = Self(0);
    /// The queue calculates TCP checksums inside IPv4 packets.
    pub const IPV4_TCP: Self = Self(1 << 0);
    /// The queue calculates UDP checksums inside IPv4 packets.
    pub const IPV4_UDP: Self = Self(1 << 1);
    /// The queue calculates TCP checksums inside IPv6 packets.
    pub const IPV6_TCP: Self = Self(1 << 2);
    /// The queue calculates UDP checksums inside IPv6 packets.
    pub const IPV6_UDP: Self = Self(1 << 3);
    /// The queue calculates TCP and UDP checksums for IPv4 and IPv6 packets.
    pub const TCP_UDP: Self = Self(0b1111);

    /// Combines independent checksum capabilities.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Retains only checksum operations supported by both queues.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns whether TCP checksum calculation is supported for both IP versions.
    pub const fn supports_tcp(self) -> bool {
        self.supports(TxNetworkProtocol::Ipv4, TxTransportProtocol::Tcp)
            && self.supports(TxNetworkProtocol::Ipv6, TxTransportProtocol::Tcp)
    }

    /// Returns whether UDP checksum calculation is supported for both IP versions.
    pub const fn supports_udp(self) -> bool {
        self.supports(TxNetworkProtocol::Ipv4, TxTransportProtocol::Udp)
            && self.supports(TxNetworkProtocol::Ipv6, TxTransportProtocol::Udp)
    }

    /// Returns whether a specific network/transport pair is supported.
    pub const fn supports(
        self,
        network: TxNetworkProtocol,
        transport: TxTransportProtocol,
    ) -> bool {
        let required = match (network, transport) {
            (TxNetworkProtocol::Ipv4, TxTransportProtocol::Tcp) => Self::IPV4_TCP,
            (TxNetworkProtocol::Ipv4, TxTransportProtocol::Udp) => Self::IPV4_UDP,
            (TxNetworkProtocol::Ipv6, TxTransportProtocol::Tcp) => Self::IPV6_TCP,
            (TxNetworkProtocol::Ipv6, TxTransportProtocol::Udp) => Self::IPV6_UDP,
        };
        self.0 & required.0 != 0
    }
}

/// Network protocol containing a transport checksum requested from hardware.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxNetworkProtocol {
    /// IPv4 network protocol.
    Ipv4,
    /// IPv6 network protocol.
    Ipv6,
}

/// Transport protocol whose checksum hardware must calculate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxTransportProtocol {
    /// TCP transport checksum.
    Tcp,
    /// UDP transport checksum.
    Udp,
}

/// Per-packet transmit checksum request.
///
/// The caller must supply a complete, unfragmented IP packet with the indicated
/// transport header at `transport_offset`. Its transport checksum field is
/// zero: this requests full checksum calculation, not a partial-checksum seed.
/// The explicit request, not the field's value, carries the caller's intent.
/// Drivers may impose additional descriptor constraints and reject unsupported
/// requests without consuming the token. The caller can calculate the checksum
/// in software and retry without this option.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxChecksumOffload {
    /// Network-layer protocol containing the transport header.
    pub network: TxNetworkProtocol,
    /// Transport protocol whose checksum must be calculated.
    pub transport: TxTransportProtocol,
    /// Byte offset of the transport header from the start of the L2 frame.
    pub transport_offset: u16,
}

/// Move-only DMA ownership token passed between a runtime and one driver queue.
///
/// The token wraps a small preallocated pool handle by value (no per-packet
/// heap boxing) and uniquely tracks ownership across CPU, prepared, in-flight,
/// and quarantined states. It intentionally does not implement `Clone` or `Copy`.
pub struct DmaBuffer {
    buffer: dma_api::ContiguousBuffer,
    /// Logical packet/mapping length visible to the current owner.
    len: usize,
}

impl fmt::Debug for DmaBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaBuffer")
            .field("virt", &self.as_ptr())
            .field("bus_addr", &self.bus_addr())
            .field("len", &self.len)
            .field("capacity", &self.capacity())
            .field("state", &self.handoff_state())
            .finish()
    }
}

impl DmaBuffer {
    /// Creates a unique DMA ownership token without heap allocation.
    ///
    /// Returns the original pool handle unchanged when `len` exceeds its capacity.
    pub fn new(
        buffer: dma_api::ContiguousBuffer,
        len: usize,
    ) -> Result<Self, dma_api::ContiguousBuffer> {
        if len > buffer.len() {
            return Err(buffer);
        }
        Ok(Self { buffer, len })
    }

    /// Returns the CPU virtual address of the mapped range.
    pub fn as_ptr(&self) -> NonNull<u8> {
        self.buffer.as_ptr()
    }

    /// Returns the device-visible DMA address.
    pub fn bus_addr(&self) -> u64 {
        self.buffer.dma_addr().as_u64()
    }

    /// Reports whether this token was allocated from `device`'s scope.
    ///
    /// A queue may only publish a buffer whose device address was produced by the
    /// same capability it programmed its rings with; any other address names
    /// memory the device never agreed to reach.
    pub fn belongs_to(&self, device: &dma_api::DeviceDma) -> bool {
        self.buffer.belongs_to(device)
    }

    /// Returns the monotonic pool checkout generation of this token.
    pub fn generation(&self) -> u64 {
        self.buffer.generation()
    }

    /// Returns the owning pool's unique identifier.
    pub fn pool_id(&self) -> NonZeroUsize {
        self.buffer.pool_id()
    }

    /// Returns the current ownership and cache-synchronization phase.
    pub fn handoff_state(&self) -> dma_api::BufferHandoffState {
        self.buffer.handoff_state()
    }

    /// Returns the DMA transfer direction configured for this token's pool.
    pub fn direction(&self) -> dma_api::DmaDirection {
        self.buffer.direction()
    }

    /// Reports whether this token or its backing pool is quarantined.
    pub fn is_quarantined(&self) -> bool {
        self.buffer.is_quarantined()
    }

    /// Reports whether this token is currently owned by hardware.
    pub fn is_in_flight(&self) -> bool {
        self.buffer.is_in_flight()
    }

    /// Returns the mapped range length.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns whether the mapped range is empty.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the allocation capacity.
    pub fn capacity(&self) -> usize {
        self.buffer.len()
    }

    /// Updates the logical length without changing allocation ownership.
    ///
    /// Expanding beyond an earlier prepared prefix clears that prepared state so
    /// the next device handoff publishes the full range.
    pub fn set_len(&mut self, len: usize) -> Result<(), NetError> {
        if self.is_quarantined() {
            return Err(NetError::Stopped);
        }
        if self.is_in_flight() {
            return Err(NetError::Retry);
        }
        if len > self.capacity() {
            return Err(NetError::InvalidParts);
        }
        self.buffer.invalidate_prepared_if_expanded(len);
        self.len = len;
        Ok(())
    }

    /// Builds a single contiguous DMA segment covering the leading `len` bytes.
    pub fn segment(&self, len: usize) -> Result<dma_api::DmaSegment, NetError> {
        if len == 0 || len > self.capacity() {
            return Err(NetError::InvalidParts);
        }
        let nz_len = NonZeroUsize::new(len).ok_or(NetError::InvalidParts)?;
        Ok(dma_api::DmaSegment::new(self.buffer.dma_addr(), nz_len))
    }

    /// Validates quarantine status, transfer direction, device scope, and segment geometry
    /// before publication.
    pub fn validate_for_device(
        &self,
        device: &dma_api::DeviceDma,
        len: usize,
        max_segments: NonZeroUsize,
        expected_direction: dma_api::DmaDirection,
    ) -> Result<(), NetError> {
        if self.is_quarantined() {
            return Err(NetError::Stopped);
        }
        let direction = self.direction();
        let direction_ok = match expected_direction {
            dma_api::DmaDirection::ToDevice => {
                matches!(
                    direction,
                    dma_api::DmaDirection::ToDevice | dma_api::DmaDirection::Bidirectional
                )
            }
            dma_api::DmaDirection::FromDevice => {
                matches!(
                    direction,
                    dma_api::DmaDirection::FromDevice | dma_api::DmaDirection::Bidirectional
                )
            }
            dma_api::DmaDirection::Bidirectional => {
                direction == dma_api::DmaDirection::Bidirectional
            }
        };
        if !direction_ok {
            return Err(NetError::InvalidParts);
        }
        if !self.belongs_to(device) {
            return Err(NetError::InvalidParts);
        }
        let nz_len = NonZeroUsize::new(len).ok_or(NetError::InvalidParts)?;
        let segment = self.segment(len)?;
        device.validate_segments(&[segment], nz_len, max_segments)?;
        Ok(())
    }

    /// Runs a CPU write closure over the logical prefix.
    ///
    /// Writing to a previously prepared buffer transitions it back to CPU-owned
    /// state so the next submission re-publishes the modified bytes.
    pub fn write_with_cpu<R>(&mut self, f: impl FnOnce(&mut [u8]) -> R) -> R {
        self.buffer.write_cpu_checked(self.len, f)
    }

    /// Runs a CPU read closure over `len` bytes of the allocation.
    pub fn read_with_cpu<R>(&self, len: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        assert!(!self.is_quarantined(), "DMA read on quarantined buffer");
        assert!(len <= self.capacity(), "DMA read exceeds buffer capacity");
        self.buffer.read_with_cpu(len, f)
    }

    /// Publishes the logical prefix to the device once for non-coherent DMA.
    pub fn prepare_for_device(&self) -> Result<(), NetError> {
        self.buffer
            .prepare_prefix_for_device(self.len)
            .map_err(NetError::from)
    }

    /// Prepares this buffer for DMA and transfers its ownership to the device.
    ///
    /// If the ownership transition fails after preparation, restores CPU
    /// ownership before returning. A failed restoration is retained in the
    /// returned error rather than discarded.
    pub fn prepare_and_mark_in_flight(&self) -> Result<(), NetError> {
        self.prepare_for_device()?;
        if let Err(handoff) = self.buffer.mark_in_flight() {
            let handoff = NetError::from(handoff);
            return match self.buffer.rollback_to_cpu() {
                Ok(()) => Err(handoff),
                Err(rollback) => Err(NetError::Other(Box::new(DmaHandoffRollbackError {
                    handoff,
                    rollback: NetError::from(rollback),
                }))),
            };
        }
        Ok(())
    }

    /// Transitions a prepared token into hardware-owned state prior to doorbell publication.
    pub fn mark_in_flight(&self) -> Result<(), NetError> {
        self.buffer.mark_in_flight().map_err(NetError::from)
    }

    /// Rolls back an unpublished prepared token to CPU ownership without invalidation.
    pub fn rollback_to_cpu(&self) -> Result<(), NetError> {
        self.buffer.rollback_to_cpu().map_err(NetError::from)
    }

    /// Rolls back a token marked in flight before a fallible submission rejected
    /// publication to hardware.
    ///
    /// # Safety
    ///
    /// The caller must prove the descriptor chain was never published to
    /// hardware and no device DMA can access this buffer.
    pub unsafe fn rollback_unpublished_to_cpu(&self) {
        // SAFETY: caller proves no hardware descriptor references this buffer.
        unsafe { self.buffer.rollback_unpublished_to_cpu() };
    }

    /// Makes a completed device-written prefix visible to the CPU exactly once.
    ///
    /// # Safety
    ///
    /// If the token is in flight, the caller must prove the device has completed
    /// accessing this buffer or DMA has been confirmed stopped, and that any
    /// device writes lie within `0..len` for `FromDevice` or `Bidirectional` pools.
    pub unsafe fn complete_for_cpu(&self, len: usize) {
        // SAFETY: caller upholds device completion/stop and valid prefix bounds.
        unsafe { self.buffer.complete_prefix_for_cpu(len) };
    }

    /// Completes a transmit buffer back to CPU ownership without cache invalidation.
    ///
    /// # Safety
    ///
    /// If the token is in flight, the caller must prove the device has completed
    /// reading the transmit descriptor or DMA has been confirmed stopped.
    pub unsafe fn complete_tx(&self) {
        // SAFETY: caller upholds TX descriptor completion or confirmed DMA stop.
        unsafe { self.buffer.complete_prefix_for_cpu(0) };
    }

    /// Transitions an unpublished token back to CPU ownership without cache invalidation.
    ///
    /// Rejects in-flight and quarantined tokens so safe callers cannot bypass
    /// post-publication completion requirements.
    pub fn complete_from_cpu(&self) -> Result<(), NetError> {
        self.buffer.complete_from_cpu().map_err(NetError::from)
    }

    /// Transitions an in-flight token back to CPU ownership without cache invalidation
    /// after confirmed hardware stop or software-copied transport completion.
    ///
    /// # Safety
    ///
    /// The caller must prove hardware is no longer accessing this buffer and no
    /// un-invalidated device-written bytes will be read.
    pub unsafe fn complete_from_cpu_after_stop(&self) {
        // SAFETY: caller proves hardware quiescence and absence of live DMA writes.
        unsafe { self.buffer.complete_from_cpu_after_stop() };
    }

    /// Permanently quarantines this token so it can never be reused or freed.
    pub fn quarantine(&self) {
        self.buffer.quarantine();
    }

    /// Consumes this token and returns the underlying pool handle.
    pub fn into_inner(self) -> dma_api::ContiguousBuffer {
        self.buffer
    }
}

/// A queue submit failure that returns the unconsumed DMA token.
#[derive(Debug)]
pub struct SubmitError {
    buffer: DmaBuffer,
    error: NetError,
}

impl SubmitError {
    /// Creates a submit error while returning ownership of `buffer`.
    pub const fn new(buffer: DmaBuffer, error: NetError) -> Self {
        Self { buffer, error }
    }

    /// Returns the operation error.
    pub const fn error(&self) -> &NetError {
        &self.error
    }

    /// Splits the error into the returned token and typed reason.
    pub fn into_parts(self) -> (DmaBuffer, NetError) {
        (self.buffer, self.error)
    }

    /// Returns the unconsumed DMA token.
    pub fn into_buffer(self) -> DmaBuffer {
        self.buffer
    }
}

/// Stable identifier of one runtime poll group within a device.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub struct NetPollGroupId(u16);

impl NetPollGroupId {
    /// Creates a group identifier.
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    /// Returns the raw device-local identifier.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Stable identifier of one hardware queue within a device.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub struct NetQueueId(u16);

impl NetQueueId {
    /// Creates a queue identifier.
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    /// Returns the raw device-local identifier.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Stable identifier used to join endpoints that share one physical IRQ.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub struct NetIrqSourceId(u16);

impl NetIrqSourceId {
    /// Creates an IRQ source identifier.
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    /// Returns the driver-local source identifier.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Bounded hard-IRQ status snapshot for one poll group.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct NetIrqSnapshot(u8);

impl NetIrqSnapshot {
    /// RX completion or receive work is pending.
    pub const RX: Self = Self(1 << 0);
    /// TX completion or transmit progress is pending.
    pub const TX: Self = Self(1 << 1);
    /// A bounded device error/status transition needs task-context handling.
    pub const ERROR: Self = Self(1 << 2);

    /// Creates an empty snapshot.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Returns a snapshot containing all queue work classes.
    pub const fn all_queue_work() -> Self {
        Self(Self::RX.0 | Self::TX.0)
    }

    /// Returns whether `other` is present.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Combines two snapshots.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Result of one bounded network hard-IRQ endpoint invocation.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum NetHardIrqResult {
    /// The shared physical IRQ was not asserted by this endpoint.
    Spurious,
    /// The endpoint masked/acknowledged its source and scheduled this group.
    Schedule(#[doc = "Queue-local work observed while acknowledging the source."] NetIrqSnapshot),
    /// The transport could not be inspected without waiting for task context.
    ProbeDeferred,
}

/// Owned interrupt endpoint for a network device.
///
/// Drivers split this endpoint from control and queue ownership in
/// [`NetDevice::into_parts`]. The handler is moved into the platform IRQ
/// callback, so hard IRQ context never locks the complete network device.
pub trait NetHardIrqHandler: Send + 'static {
    /// Acknowledge/snapshot the device IRQ source and publish queue-local event
    /// bits. Packet copies, descriptor refills, DMA reclaim, and waker
    /// execution must stay in task/deferred context.
    fn handle_irq(&mut self) -> NetHardIrqResult;
}

/// A move-only hard-IRQ endpoint tied to one platform IRQ source.
pub struct NetHardIrqEndpoint {
    source_id: NetIrqSourceId,
    handler: Box<dyn NetHardIrqHandler>,
}

impl NetHardIrqEndpoint {
    /// Creates an endpoint for `source_id`.
    pub fn new(source_id: NetIrqSourceId, handler: Box<dyn NetHardIrqHandler>) -> Self {
        Self { source_id, handler }
    }

    /// Returns the driver-local source identity.
    pub const fn source_id(&self) -> NetIrqSourceId {
        self.source_id
    }

    /// Runs the bounded hard-IRQ endpoint.
    pub fn handle_irq(&mut self) -> NetHardIrqResult {
        self.handler.handle_irq()
    }
}

/// Result of atomically rearming a poll group and checking for new work.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum NetRearmResult {
    /// Interrupts are armed and no work was observed.
    Idle,
    /// Work appeared in the rearm window; the group must be repolled.
    WorkPending(#[doc = "Queue-local work observed in the rearm window."] NetIrqSnapshot),
    /// The device needs another owner poll at an absolute monotonic deadline.
    RetryAt {
        /// Absolute monotonic deadline in nanoseconds for the next owner poll.
        deadline_nanos: u64,
    },
}

/// Task-context interrupt control for exactly one poll group.
pub trait NetPollIrqControl: Send + 'static {
    /// Masks the group's complete IRQ domain and prevents new device work from
    /// being published. This method runs on the group's owner CPU.
    fn quiesce(&mut self) -> Result<(), NetError>;

    /// Stops the group's DMA engine and proves that descriptors and submitted
    /// buffers can be released.
    ///
    /// This method runs on the group's owner CPU after its IRQ registrations
    /// have been disabled and synchronized. Returning an error requires the
    /// runtime to quarantine the complete poll group; a driver must never
    /// report success while hardware can still reach queue memory.
    fn shutdown(&mut self) -> Result<(), NetError>;

    /// Rearms the group and atomically checks the source/queues for work that
    /// appeared in the enable window. This method runs on the owner CPU.
    fn rearm_and_check(&mut self, now_nanos: u64) -> Result<NetRearmResult, NetError>;
}

/// Result of one finite owner-startup step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetOwnerStartupProgress {
    /// Startup completed; queues may now be refilled and published.
    Ready,
    /// Startup needs a hardware interrupt before it can advance.
    WaitForInterrupt,
    /// Startup needs an interrupt, but must also be advanced at this absolute
    /// deadline so a missing interrupt becomes a terminal timeout.
    WaitForInterruptUntil {
        /// Absolute monotonic deadline in nanoseconds for the startup timeout.
        deadline_nanos: u64,
    },
    /// Startup needs another owner poll at an absolute monotonic deadline.
    RetryAt {
        /// Absolute monotonic deadline in nanoseconds for the next owner poll.
        deadline_nanos: u64,
    },
}

/// Move-only task-context initialization executed by one poll-group owner.
///
/// The runtime invokes this endpoint after the owner worker is pinned and all
/// IRQ callbacks are registered and enabled, but before initial queue refill
/// and queue publication. Probe code may use it to defer firmware and
/// device-control work that must share the queue's fixed CPU ownership. IRQs
/// observed during this phase wake only the startup state machine; normal RX/TX
/// queue polling remains disabled until startup reports [`Ready`](NetOwnerStartupProgress::Ready).
pub trait NetOwnerStartup: Send + 'static {
    /// Begins startup without blocking or polling hardware to completion.
    fn start(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError>;

    /// Advances startup for a hardware notification or elapsed deadline.
    fn advance(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError>;

    /// Cancels startup and stops any in-flight device operation.
    fn cancel(&mut self) -> Result<(), NetError>;
}

/// Result of one finite wireless-control step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WifiControlProgress {
    /// The requested hardware transition completed.
    Complete,
    /// The transition needs a hardware interrupt before it can advance.
    WaitForInterrupt,
    /// The transition needs an interrupt, but must also be advanced at this
    /// absolute deadline so cancellation and timeout remain deterministic.
    WaitForInterruptUntil {
        /// Absolute monotonic deadline in nanoseconds for the transition timeout.
        deadline_nanos: u64,
    },
    /// The transition needs another owner poll at an absolute monotonic deadline.
    RetryAt {
        /// Absolute monotonic deadline in nanoseconds for the next owner poll.
        deadline_nanos: u64,
    },
}

/// Static information published with one network device.
#[derive(Debug)]
pub struct NetDeviceInfo {
    /// Portable driver name.
    pub driver_name: String,
    /// Initial link-layer address.
    pub mac_address: [u8; 6],
}

impl NetDeviceInfo {
    /// Creates device information.
    pub fn new(driver_name: impl Into<String>, mac_address: [u8; 6]) -> Self {
        Self {
            driver_name: driver_name.into(),
            mac_address,
        }
    }
}

/// Receive address filtering policy requested from a network device.
///
/// The policy describes the observable receive mode, rather than a register
/// bit from one NIC family.  A driver may implement `AllUnicast` with an exact
/// address table or with a hardware promiscuous mode; it must return
/// [`NetError::NotSupported`] when it cannot provide the requested coverage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetRxMode {
    /// Accept the device address, broadcast, and the device's default multicast traffic.
    Normal,
    /// Accept every unicast destination in addition to normal traffic.
    AllUnicast,
    /// Accept every Ethernet frame that the device can deliver.
    Promiscuous,
}

impl NetRxMode {
    /// Returns the default host-only receive policy.
    pub const fn normal() -> Self {
        Self::Normal
    }

    /// Returns the policy needed by a lower device carrying guest MACs.
    pub const fn all_unicast() -> Self {
        Self::AllUnicast
    }

    /// Returns the broadest receive policy.
    pub const fn promiscuous() -> Self {
        Self::Promiscuous
    }
}

/// Exclusive task-context control endpoint for a network device.
pub trait NetControlEndpoint: Send + 'static {
    /// Returns the current link-layer address.
    fn mac_address(&mut self) -> Result<[u8; 6], NetError>;

    /// Applies a receive address filtering policy to this device instance.
    ///
    /// The control endpoint owns the policy and the hardware resources for
    /// this exact device.  A lower-device bridge can therefore probe
    /// capabilities without relying on a driver name, interface name, or
    /// process-global flag.  The default reports [`NetError::NotSupported`].
    fn set_rx_mode(&mut self, _mode: NetRxMode) -> Result<(), NetError> {
        Err(NetError::NotSupported)
    }
}

/// Control endpoint for a device with an immutable link-layer address.
pub struct FixedNetControl {
    mac_address: [u8; 6],
}

impl FixedNetControl {
    /// Creates a fixed control endpoint.
    pub const fn new(mac_address: [u8; 6]) -> Self {
        Self { mac_address }
    }
}

impl NetControlEndpoint for FixedNetControl {
    fn mac_address(&mut self) -> Result<[u8; 6], NetError> {
        Ok(self.mac_address)
    }
}

/// One RX/TX hardware queue pair moved to a poll group owner.
pub struct NetQueuePairParts {
    /// Transmit queue.
    pub tx: Box<dyn ITxQueue>,
    /// Receive queue.
    pub rx: Box<dyn IRxQueue>,
}

/// All driver-owned parts sharing one IRQ mask/rearm domain.
pub struct NetPollGroupParts {
    /// Stable group identifier.
    pub id: NetPollGroupId,
    /// Hardware queues exclusively owned by the group executor.
    pub queues: NetQueuePairParts,
    /// Task-context mask/rearm endpoint.
    pub irq_control: Box<dyn NetPollIrqControl>,
    /// Optional one-shot device initialization owned by this group's CPU.
    pub owner_startup: Option<Box<dyn NetOwnerStartup>>,
    /// One or more hard endpoints whose sources all map to this group.
    pub irq_endpoints: Vec<NetHardIrqEndpoint>,
}

/// Destructured portable network device.
pub struct NetDeviceParts {
    /// Immutable device information.
    pub info: NetDeviceInfo,
    /// Exclusive task-context control endpoint.
    pub control: Box<dyn NetControlEndpoint>,
    /// Optional owned wireless control endpoint.
    pub wifi_control: Option<Box<dyn WifiControl>>,
    /// Every hardware poll group provided by the driver.
    pub poll_groups: Vec<NetPollGroupParts>,
}

/// Portable network device consumed exactly once into independent ownership
/// parts.
pub trait NetDevice: DriverGeneric + Send + 'static {
    /// Consumes the complete device and returns its control, queue and IRQ
    /// ownership parts. No complete-device handle remains after success.
    fn into_parts(self: Box<Self>) -> Result<NetDeviceParts, NetError>;
}

// ---------------------------------------------------------------------------
// Optional wireless control plane
// ---------------------------------------------------------------------------

/// Wireless link policy a device reports for itself, so the protocol stack can
/// apply it without any Wi-Fi/SoftAP-specific knowledge.
///
/// This is plain data carried alongside the device; the stack only sees a
/// static IPv4 + optional single-client DHCP server lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WifiLinkPolicy {
    /// This interface's static address / SoftAP gateway.
    pub ip: [u8; 4],
    /// Prefix length for [`ip`](Self::ip).
    pub prefix_len: u8,
    /// If set, run a built-in DHCP server handing out this single address.
    pub dhcp_server_client_ip: Option<[u8; 4]>,
}

/// Owned WPA2 pairwise master key that is zeroized on drop and redacted from
/// debug output.
#[derive(Clone, Eq, PartialEq)]
pub struct Wpa2Pmk([u8; 32]);

impl Wpa2Pmk {
    /// Creates one owned WPA2 pairwise master key.
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrows the PMK for transfer into a device owner.
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Wpa2Pmk {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Wpa2Pmk([REDACTED])")
    }
}

impl Drop for Wpa2Pmk {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// One owned wireless control operation.
///
/// Operations are submitted to the queue executor that owns the device's IRQ
/// domain. Callers must never execute them directly on their own CPU.
#[derive(Clone, Eq, PartialEq)]
pub enum WifiOperation {
    /// Configure station mode and connect to one network.
    Connect {
        /// Network name.
        ssid: String,
        /// Pairwise master key for WPA2, or `None` for an open network.
        pmk: Option<Wpa2Pmk>,
        /// Caller-owned entropy for a secured connection.
        ///
        /// A secured driver must reject the operation when this is `None`;
        /// time values are not an acceptable random source.
        entropy: Option<[u8; 32]>,
    },
    /// Disconnect the current station connection.
    Disconnect,
    /// Configure and start an open access point.
    StartOpenAccessPoint {
        /// Network name bytes advertised by the access point.
        ssid: Vec<u8>,
        /// IEEE 802.11 channel number.
        channel: u8,
    },
}

impl fmt::Debug for WifiOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { ssid, pmk, entropy } => formatter
                .debug_struct("Connect")
                .field("ssid", ssid)
                .field("pmk", pmk)
                .field("entropy", &entropy.as_ref().map(|_| "[REDACTED]"))
                .finish(),
            Self::Disconnect => formatter.write_str("Disconnect"),
            Self::StartOpenAccessPoint { ssid, channel } => formatter
                .debug_struct("StartOpenAccessPoint")
                .field("ssid", ssid)
                .field("channel", channel)
                .finish(),
        }
    }
}

impl Drop for WifiOperation {
    fn drop(&mut self) {
        if let Self::Connect {
            entropy: Some(entropy),
            ..
        } = self
        {
            entropy.zeroize();
        }
    }
}

/// One atomic wireless reconfiguration transaction.
///
/// The hardware operation and the protocol-side link policy are carried
/// together so the runtime can commit the IP/DHCP role only after the owner-CPU
/// hardware transition succeeds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WifiTransaction {
    operation: WifiOperation,
    link_policy: Option<WifiLinkPolicy>,
}

impl WifiTransaction {
    /// Creates an open station-mode transaction.
    pub fn connect_open(ssid: impl Into<String>) -> Self {
        Self {
            operation: WifiOperation::Connect {
                ssid: ssid.into(),
                pmk: None,
                entropy: None,
            },
            link_policy: None,
        }
    }

    /// Creates a WPA2 station transaction. Runtime-owned entropy is added at
    /// submission when the caller does not provide it explicitly.
    pub fn connect_wpa2_pmk(ssid: impl Into<String>, pmk: Wpa2Pmk) -> Self {
        Self {
            operation: WifiOperation::Connect {
                ssid: ssid.into(),
                pmk: Some(pmk),
                entropy: None,
            },
            link_policy: None,
        }
    }

    /// Creates a WPA2 station transaction with explicit caller-owned entropy.
    pub fn connect_wpa2_pmk_with_entropy(
        ssid: impl Into<String>,
        pmk: Wpa2Pmk,
        entropy: [u8; 32],
    ) -> Self {
        Self {
            operation: WifiOperation::Connect {
                ssid: ssid.into(),
                pmk: Some(pmk),
                entropy: Some(entropy),
            },
            link_policy: None,
        }
    }

    /// Returns whether this secured station transaction still needs entropy
    /// from the owning network runtime.
    pub fn needs_connect_entropy(&self) -> bool {
        matches!(
            &self.operation,
            WifiOperation::Connect {
                pmk: Some(_),
                entropy: None,
                ..
            }
        )
    }

    /// Installs runtime-owned entropy only when a secured connection does not
    /// already carry explicit caller entropy.
    pub fn provide_connect_entropy(&mut self, provided: [u8; 32]) {
        if let WifiOperation::Connect {
            pmk: Some(_),
            entropy,
            ..
        } = &mut self.operation
            && entropy.is_none()
        {
            *entropy = Some(provided);
        }
    }

    /// Creates a station disconnect transaction.
    pub const fn disconnect() -> Self {
        Self {
            operation: WifiOperation::Disconnect,
            link_policy: None,
        }
    }

    /// Creates an open-access-point transaction and its matching IP policy.
    pub fn open_access_point(
        ssid: impl Into<Vec<u8>>,
        channel: u8,
        link_policy: WifiLinkPolicy,
    ) -> Self {
        Self {
            operation: WifiOperation::StartOpenAccessPoint {
                ssid: ssid.into(),
                channel,
            },
            link_policy: Some(link_policy),
        }
    }

    /// Returns the hardware operation executed by the queue owner.
    pub const fn operation(&self) -> &WifiOperation {
        &self.operation
    }

    /// Returns the protocol policy committed after hardware success.
    pub const fn link_policy(&self) -> Option<WifiLinkPolicy> {
        self.link_policy
    }
}

/// Optional owned control plane for a wireless [`NetDevice`].
///
/// Bundles wireless-specific STA/SoftAP operations and link policy into an
/// owned endpoint returned alongside the queue parts. Wireless devices use the
/// same runtime lifecycle and IRQ topology as every other network device.
pub trait WifiControl: Send + 'static {
    /// Begins one hardware transition on the poll-group owner CPU.
    ///
    /// The runtime quiesces the poll group for this finite step and rearms it
    /// before waiting for the returned interrupt or deadline.
    fn start(
        &mut self,
        operation: &WifiOperation,
        now_nanos: u64,
    ) -> Result<WifiControlProgress, NetError>;

    /// Advances the active hardware transition by one finite owner step.
    fn advance(&mut self, now_nanos: u64) -> Result<WifiControlProgress, NetError>;

    /// Cancels the active transition and aborts any in-flight device request.
    fn cancel(&mut self) -> Result<(), NetError>;

    /// Returns the optional board-selected startup transaction. The network
    /// runtime executes it only after worker affinity and IRQ registration are
    /// ready, but before publishing the network service.
    fn startup_transaction(&self) -> Option<WifiTransaction>;
}

// ---------------------------------------------------------------------------
// Transmit queue
// ---------------------------------------------------------------------------

/// Hardware-notification policy for one transmit submission.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TxNotify {
    /// Make the submitted descriptor visible to the device immediately.
    #[default]
    Immediate,
    /// Hint that notification may be deferred until [`ITxQueue::flush`].
    /// Drivers may notify earlier, including on every submission.
    Deferred,
}

/// Per-packet options passed across the runtime transmit boundary.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TxSubmitOptions {
    /// None preserves transport checksum bytes supplied by the caller.
    pub checksum: Option<TxChecksumOffload>,
    /// Device-notification policy for this submission.
    pub notify: TxNotify,
}

impl TxSubmitOptions {
    /// Creates options requesting immediate descriptor visibility.
    pub const fn immediate(checksum: Option<TxChecksumOffload>) -> Self {
        Self {
            checksum,
            notify: TxNotify::Immediate,
        }
    }

    /// Creates options hinting deferred notification until
    /// [`ITxQueue::flush`].
    pub const fn deferred(checksum: Option<TxChecksumOffload>) -> Self {
        Self {
            checksum,
            notify: TxNotify::Deferred,
        }
    }
}

/// Transmit queue interface.
///
/// A driver moves one TX queue into each [`NetPollGroupParts`].
pub trait ITxQueue: Send + 'static {
    /// Queue identifier (unique within the device).
    fn id(&self) -> NetQueueId;

    /// DMA buffer configuration for this queue.
    fn config(&self) -> QueueConfig;

    /// Returns transport checksums this queue can calculate.
    fn checksum_capabilities(&self) -> TxChecksumCapabilities {
        TxChecksumCapabilities::NONE
    }

    /// Submit a DMA buffer for transmission.
    ///
    /// `bus_addr` must point to a DMA-capable buffer whose first `len` bytes
    /// contain the packet to be transmitted. A [`NetError::Retry`] or
    /// [`NetError::LinkDown`] failure must have a future queue or link event
    /// that can wake the fixed-CPU poll owner after it rearms IRQs.
    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError>;

    /// Submits a buffer with checksum and device-notification options.
    ///
    /// The default rejects checksum requests and otherwise preserves the
    /// existing immediate-notification behavior. A rejected submission must
    /// return the original move-only token to the runtime.
    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> Result<(), SubmitError> {
        if options.checksum.is_some() {
            Err(SubmitError::new(buffer, NetError::NotSupported))
        } else {
            self.submit(buffer)
        }
    }

    /// Ensures the device has been notified of every previously accepted
    /// submission. This does not wait for transmission or completion.
    fn flush(&mut self) {}

    /// Reclaim the next completed transmit buffer.
    ///
    /// Returns the original move-only token after the device completes it.
    fn reclaim(&mut self) -> Option<DmaBuffer>;
}

// ---------------------------------------------------------------------------
// Receive queue
// ---------------------------------------------------------------------------

/// Receive queue interface.
///
/// A driver moves one RX queue into each [`NetPollGroupParts`].
pub trait IRxQueue: Send + 'static {
    /// Queue identifier (unique within the device).
    fn id(&self) -> NetQueueId;

    /// DMA buffer configuration for this queue.
    fn config(&self) -> QueueConfig;

    /// Submit an empty DMA buffer to hardware.
    ///
    /// `bus_addr` must point to a DMA-capable buffer whose total size is `len`.
    /// A [`NetError::Retry`] failure must have a future queue or task-side
    /// device event that can wake the fixed-CPU poll owner after it rearms IRQs.
    fn submit(&mut self, buffer: DmaBuffer) -> Result<(), SubmitError>;

    /// Reclaim the next completed receive buffer.
    ///
    /// Return a CPU-readable token. Only the driver knows whether DMA
    /// targeted the token itself or a separate staging buffer. Use
    /// [`RxCompletion::from_dma`] before exposing device-written bytes and
    /// [`RxCompletion::from_cpu`] after copying or modifying them on the CPU.
    fn reclaim(&mut self) -> Option<RxCompletion>;
}

/// A completed receive buffer whose bytes are already owned by the CPU.
#[derive(Debug)]
#[non_exhaustive]
pub struct RxCompletion {
    /// Original buffer token submitted to the queue.
    pub buffer: DmaBuffer,
    /// Number of received bytes at the beginning of `buffer`.
    pub packet_len: usize,
}

impl RxCompletion {
    /// Synchronize the device-written prefix exactly once. Preserve the raw
    /// reported length so the protocol owner can reject malformed frames.
    ///
    /// # Safety
    ///
    /// If `buffer` is in flight, the caller must prove hardware has completed
    /// writing the frame or DMA has been confirmed stopped before calling.
    pub unsafe fn from_dma(buffer: DmaBuffer, packet_len: usize) -> Self {
        // SAFETY: caller proves hardware completion/stop for `buffer`.
        unsafe { buffer.complete_for_cpu(packet_len.min(buffer.len())) };
        Self { buffer, packet_len }
    }

    /// The queue already owns CPU-visible data, including any edits it made.
    /// Invalidating this range again could discard dirty cache lines.
    ///
    /// # Panics
    ///
    /// Panics if `buffer` is still marked in flight.
    pub fn from_cpu(buffer: DmaBuffer, packet_len: usize) -> Self {
        if !buffer.is_quarantined() {
            buffer
                .complete_from_cpu()
                .expect("cannot complete an in-flight DMA buffer from CPU");
        }
        Self { buffer, packet_len }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_capabilities_distinguish_transport_and_ip_version() {
        use TxChecksumCapabilities as Caps;
        use TxNetworkProtocol::{Ipv4, Ipv6};
        use TxTransportProtocol::{Tcp, Udp};

        let pairs = [
            (Caps::IPV4_TCP, Ipv4, Tcp),
            (Caps::IPV4_UDP, Ipv4, Udp),
            (Caps::IPV6_TCP, Ipv6, Tcp),
            (Caps::IPV6_UDP, Ipv6, Udp),
        ];
        for (capability, network, transport) in pairs {
            assert!(!Caps::NONE.supports(network, transport));
            assert!(Caps::TCP_UDP.supports(network, transport));
            for (other, other_network, other_transport) in pairs {
                assert_eq!(
                    capability.supports(other_network, other_transport),
                    capability == other
                );
            }
        }
        let ipv4 = Caps::IPV4_TCP.union(Caps::IPV4_UDP);
        let tcp = Caps::IPV4_TCP.union(Caps::IPV6_TCP);
        assert_eq!(ipv4.intersection(tcp), Caps::IPV4_TCP);
        assert!(!ipv4.supports_tcp());
        assert!(!ipv4.supports_udp());
        assert!(tcp.supports_tcp());
        assert!(!tcp.supports_udp());
    }
}
