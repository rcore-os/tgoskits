use alloc::vec::Vec;
use core::{fmt, num::NonZeroU16, time::Duration};

use sdmmc_protocol::sdio::io::{AddressMode, FunctionNumber, IoAddress, TransferMode};
use thiserror::Error;
use zeroize::Zeroize;

/// Absolute value in the monotonic-clock domain supplied by the owner.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct MonotonicTime(u64);

impl MonotonicTime {
    /// Creates an absolute timestamp from nanoseconds in the owner's clock domain.
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Returns this timestamp as nanoseconds since the clock domain's origin.
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Returns a timestamp advanced by `duration`, saturating at `u64::MAX`.
    pub fn after(self, duration: Duration) -> Self {
        Self(
            self.0
                .saturating_add(u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)),
        )
    }
}

/// Caller-owned entropy used by WPA state.
#[derive(Clone, Eq, PartialEq)]
pub struct Entropy([u8; 32]);

impl Entropy {
    /// Wraps a 32-byte entropy block; the bytes are zeroized when dropped.
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrows the 32-byte entropy block.
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Entropy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Entropy([REDACTED])")
    }
}

impl Drop for Entropy {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Pairwise master key supplied through the Linux wireless ABI.
#[derive(Clone, Eq, PartialEq)]
pub struct Pmk([u8; 32]);

impl Pmk {
    /// Wraps a 32-byte pairwise master key; the bytes are zeroized when dropped.
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrows the 32-byte pairwise master key.
    pub const fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Pmk {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Pmk([REDACTED])")
    }
}

impl Drop for Pmk {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Opaque ownership token returned after the matching TX request is consumed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct TxToken(u64);

impl TxToken {
    /// Creates a transmit token carrying the caller-selected identifier.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the numeric identifier carried by this token.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Error category returned by the SDIO capability adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SdioFailure {
    /// The card or controller is temporarily unable to accept work.
    Busy,
    /// The request did not complete before the adapter's timeout.
    Timeout,
    /// A command, response, or data CRC check failed.
    Crc,
    /// The card was removed or no longer responds.
    NoCard,
    /// The adapter does not support the requested operation.
    Unsupported,
    /// The request parameters are invalid for the target card.
    InvalidRequest,
    /// A host-bus or controller-level transfer failure occurred.
    Bus,
    /// The request was aborted, including by driver cancellation.
    Aborted,
}

/// One operation executed exclusively by the SDIO capability adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SdioRequestKind {
    /// Enables the selected SDIO I/O function.
    EnableFunction(FunctionNumber),
    /// Sets the block size used by the selected SDIO function.
    SetBlockSize {
        /// Function whose block size is programmed.
        function: FunctionNumber,
        /// Non-zero block size in bytes.
        block_size: NonZeroU16,
    },
    /// Enables interrupt signaling from the selected SDIO function.
    EnableFunctionInterrupt(FunctionNumber),
    /// Performs a CMD52 read of one function register byte.
    ReadByte {
        /// Function containing the register.
        function: FunctionNumber,
        /// Function-local register address.
        address: IoAddress,
    },
    /// Performs a CMD52 write of one function register byte.
    WriteByte {
        /// Function containing the register.
        function: FunctionNumber,
        /// Function-local register address.
        address: IoAddress,
        /// Byte value written to the register.
        value: u8,
        /// Whether the response carries a read-back byte for the write.
        read_after_write: bool,
    },
    /// Performs a CMD53 read from a function register or FIFO.
    Read {
        /// Function containing the source address.
        function: FunctionNumber,
        /// Starting function-local address.
        address: IoAddress,
        /// Whether the address remains fixed or increments during the transfer.
        address_mode: AddressMode,
        /// Byte- or block-mode transfer framing.
        transfer_mode: TransferMode,
        /// Number of bytes to read; must be non-zero.
        length: usize,
    },
    /// Performs a CMD53 write to a function register or FIFO.
    Write {
        /// Function containing the destination address.
        function: FunctionNumber,
        /// Starting function-local address.
        address: IoAddress,
        /// Whether the address remains fixed or increments during the transfer.
        address_mode: AddressMode,
        /// Byte- or block-mode transfer framing.
        transfer_mode: TransferMode,
        /// Owned payload bytes to write; must be non-empty.
        bytes: Vec<u8>,
    },
    /// Requests a new SDIO bus clock frequency in hertz.
    SetClockHz(u32),
}

/// Correlated SDIO operation emitted by [`crate::AicDevice`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SdioRequest {
    /// Correlation identifier copied into the matching [`SdioCompletion`].
    pub id: u64,
    /// Operation the capability adapter must execute.
    pub kind: SdioRequestKind,
}

/// Successful result shape for one SDIO operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SdioResponse {
    /// The operation completed without a payload.
    Unit,
    /// The operation completed with one byte, such as a CMD52 response.
    Byte(u8),
    /// The operation completed with a byte buffer read through CMD53.
    Data(Vec<u8>),
}

/// Correlated SDIO completion returned by the capability adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SdioCompletion {
    /// Correlation identifier of the completed request.
    pub request_id: u64,
    /// Response or failure produced by the SDIO operation.
    pub result: Result<SdioResponse, SdioFailure>,
}

/// Bounded snapshot published by the controller hard-interrupt endpoint.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IrqSnapshot {
    /// Monotonic sequence assigned by the interrupt endpoint.
    pub sequence: u64,
    /// Whether the SDIO card-interrupt source is asserted.
    pub card_interrupt: bool,
    /// Whether an SDIO transfer-complete condition was observed.
    pub transfer_complete: bool,
    /// Optional bus error captured with the snapshot.
    pub error: Option<SdioFailure>,
}

/// Owned high-level operation submitted to the device owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlRequest {
    /// Requests an active scan, optionally filtered to one SSID.
    Scan {
        /// SSID filter of at most 32 bytes, or `None` to scan all networks.
        ssid: Option<Vec<u8>>,
    },
    /// Connects the station to an SSID, optionally using WPA2.
    Connect {
        /// Target SSID, between 1 and 32 bytes.
        ssid: Vec<u8>,
        /// Optional pairwise master key; `None` selects an open network.
        pmk: Option<Pmk>,
        /// Caller entropy required for WPA2 nonce derivation when `pmk` is set.
        entropy: Option<Entropy>,
    },
    /// Disconnects the current station from its network.
    Disconnect,
    /// Starts an open 2.4 GHz access point.
    StartOpenAccessPoint {
        /// Access-point SSID, between 1 and 32 bytes.
        ssid: Vec<u8>,
        /// IEEE 802.11 channel in `1..=14`.
        channel: u8,
    },
    /// Cancels the active startup or control operation.
    Cancel,
    /// Stops traffic, clears queued transmit work, and shuts the device down.
    Shutdown,
}

/// One explicit event delivered with an owner-provided timestamp.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AicInputEvent {
    /// Completion of a previously submitted SDIO request.
    Sdio(SdioCompletion),
    /// Interrupt snapshot captured by the controller endpoint.
    Irq(IrqSnapshot),
    /// High-level control request submitted by the device owner.
    Control(ControlRequest),
    /// One frame handed over for transmission, with the token the owner
    /// returns once the packet has left the device.  A full transmit queue
    /// reports the packet complete instead of failing the device, exactly as
    /// the overflow of [`Self::TxBatch`] does.
    Tx {
        /// Caller token returned when the frame completes or is dropped.
        token: TxToken,
        /// Ethernet frame bytes to transmit.
        frame: Vec<u8>,
    },
    /// Several frames handed over in one call, so a single CMD53 can carry
    /// them.  The firmware parses a write as a stream of self-delimiting
    /// frames, which is how the vendor driver reaches many packets per
    /// transaction.  Frames that do not fit the transmit queue are reported
    /// complete rather than failing the device.
    TxBatch(Vec<(TxToken, Vec<u8>)>),
}

/// Input to one finite advancement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AicInput {
    /// Owner-supplied monotonic timestamp for this advancement.
    pub now: MonotonicTime,
    /// Event to consume before advancing timers; `None` performs a timer tick.
    pub event: Option<AicInputEvent>,
}

impl AicInput {
    /// Creates a timer-only input at `now` with no external event.
    pub const fn tick(now: MonotonicTime) -> Self {
        Self { now, event: None }
    }
}

/// Externally observable device state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AicState {
    /// The device is stopped and has no active firmware session.
    Stopped,
    /// Firmware and hardware startup is in progress.
    Starting,
    /// Initialization completed and control and data operations are allowed.
    Ready,
    /// Shutdown is draining or completing outstanding work.
    Stopping,
    /// A fatal error moved the device into a terminal failure state.
    Failed,
}

/// Phase of a firmware mailbox transaction being driven or awaited.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxWaitPhase {
    /// Waiting for the firmware to report a non-zero flow-control credit.
    Flow,
    /// Writing the command frame into the firmware mailbox FIFO.
    Write,
    /// Waiting for the matching firmware confirmation message.
    Confirmation,
    /// The confirmation arrived and the response is ready to process.
    Complete,
}

/// Non-sensitive identity of the firmware request active at a mailbox timeout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxRequest {
    /// Reads one firmware memory word during startup or diagnostics.
    DebugMemoryRead {
        /// Firmware memory address being read.
        address: u32,
    },
    /// Writes one firmware memory word through the debug mailbox.
    DebugMemoryWrite {
        /// Firmware memory address being written.
        address: u32,
    },
    /// Writes a byte block into firmware memory.
    DebugMemoryBlockWrite {
        /// Firmware memory destination address.
        address: u32,
        /// Number of bytes in the block.
        length: u32,
    },
    /// Performs a masked firmware memory write.
    DebugMemoryMaskWrite {
        /// Firmware memory address whose bits are modified.
        address: u32,
    },
    /// Starts firmware execution at a firmware memory address.
    StartApplication {
        /// Firmware entry address passed to the start command.
        address: u32,
    },
    /// Generic debug-task message not covered by a specific request variant.
    Debug {
        /// Debug message ID sent to the firmware.
        message_id: u16,
    },
    /// LMAC command message sent to a firmware task.
    Lmac {
        /// LMAC command message ID sent to the firmware.
        message_id: u16,
    },
}

/// Completion or data event emitted by the pure core.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AicEvent {
    /// Startup completed and the device is ready with its assigned MAC address.
    Started {
        /// Six-byte unicast MAC address reported by firmware.
        mac_address: [u8; 6],
    },
    /// The active control request completed successfully.
    ControlComplete,
    /// The active startup or control operation was cancelled and cleared.
    ControlCancelled,
    /// The active control request failed without necessarily failing the device.
    ControlFailed(AicError),
    /// An Ethernet frame received from the firmware.
    Receive(Vec<u8>),
    /// One transmitted frame completed or was dropped; its token may be released.
    TransmitComplete(TxToken),
    /// One transmit write carried several packets and completed them together.
    /// They are published as one event so a burst of completions cannot crowd
    /// the receive frames that share the event queue.
    TransmitAggregateComplete(Vec<TxToken>),
    /// Shutdown completed and no further firmware work is pending.
    Stopped,
    /// A fatal device error moved the core to [`AicState::Failed`].
    Failed(AicError),
}

/// Next action required from the single owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AicAction {
    /// Submit the request once and feed its completion back via
    /// [`AicInputEvent::Sdio`].
    SubmitSdio(SdioRequest),
    /// Abort the in-flight SDIO request with this correlation ID.
    AbortSdio {
        /// Identifier of the request to abort.
        request_id: u64,
    },
    /// Retry advancement at the given time; no interrupt is required before then.
    RetryAt(MonotonicTime),
    /// Wait for a completion or interrupt before advancing the core again.
    WaitForInterrupt,
    /// Wait for a completion, interrupt, or the given deadline, whichever comes
    /// first, before advancing the core again.
    WaitForInterruptUntil(MonotonicTime),
    /// Publish the event to the caller, then advance again when ready.
    Event(AicEvent),
    /// No work is pending in the current state.
    Idle,
}

/// Errors reported by the AIC device core and its protocol state machines.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum AicError {
    /// No firmware and startup profile exists for the selected chip variant.
    #[error("unsupported AIC chip variant")]
    UnsupportedChip,
    /// A WPA2 connection required caller entropy that was not supplied.
    #[error("caller did not provide WPA entropy")]
    EntropyUnavailable,
    /// The control request is invalid in the current state or has bad parameters.
    #[error("invalid control request")]
    InvalidControlRequest,
    /// The requested operation conflicts with the active lifecycle or control.
    #[error("an operation is already active")]
    Busy,
    /// An SDIO capability operation failed with the enclosed category.
    #[error("SDIO request failed: {0:?}")]
    Sdio(SdioFailure),
    /// A completion or expected firmware response did not match the active
    /// operation or state.
    #[error("SDIO completion did not match the active request")]
    CompletionMismatch,
    /// A firmware mailbox transaction timed out before its confirmation arrived.
    #[error(
        "AIC mailbox timed out for {request:?} waiting for message {expected_message_id:#06x} in \
         {phase:?} phase"
    )]
    MailboxTimeout {
        /// Non-sensitive identity of the timed-out firmware request.
        request: MailboxRequest,
        /// Firmware confirmation message ID that was expected.
        expected_message_id: u16,
        /// Mailbox phase active when the timeout occurred.
        phase: MailboxWaitPhase,
    },
    /// A firmware response had an unexpected shape or length.
    #[error("AIC mailbox response was malformed")]
    MalformedResponse,
    /// The receive FIFO contained a frame with an invalid header or length.
    #[error(
        "AIC receive frame at offset {offset} has type {packet_type:#04x}, declared length \
         {declared_length}, and only {available_length} bytes available (header \
         {header_words:016x?})"
    )]
    MalformedRxFrame {
        /// Byte offset of the malformed frame within the receive buffer.
        offset: usize,
        /// SDIO frame type byte from the malformed header.
        packet_type: u8,
        /// Frame length declared by the header, in bytes.
        declared_length: usize,
        /// Bytes actually available in the receive transfer.
        available_length: usize,
        /// First 24 received bytes as three little-endian 64-bit words.
        header_words: [u64; 3],
    },
    /// A byte-mode receive length register held an out-of-range value.
    #[error("AIC byte-mode receive length has invalid raw value {units}")]
    InvalidRxByteLength {
        /// Raw length in four-byte units; valid values are `1..=128`.
        units: u8,
    },
    /// A mailbox confirmation reached completion with a malformed payload.
    #[error(
        "AIC mailbox response for {request:?} message {expected_message_id:#06x} was malformed \
         ({payload_length} payload bytes)"
    )]
    MalformedMailboxResponse {
        /// Firmware request whose response was malformed.
        request: MailboxRequest,
        /// Confirmation message ID expected for the request.
        expected_message_id: u16,
        /// Length of the received payload in bytes.
        payload_length: usize,
    },
    /// Firmware delivered a confirmation for a different message ID.
    #[error(
        "AIC mailbox received confirmation {actual_message_id:#06x} while waiting for \
         {expected_message_id:#06x}"
    )]
    UnexpectedConfirmation {
        /// Confirmation message ID the core was waiting for.
        expected_message_id: u16,
        /// Confirmation message ID actually received.
        actual_message_id: u16,
    },
    /// A byte write's read-back value did not match the protocol expectation.
    #[error("AIC CMD52 RAW readback mismatch: expected {expected:#04x}, received {actual:#04x}")]
    SdioWriteReadbackMismatch {
        /// Byte value the driver expected to read back.
        expected: u8,
        /// Byte value actually returned by the card.
        actual: u8,
    },
    /// Firmware rejected an LMAC command with a nonzero status.
    #[error("firmware rejected message {message_id:#06x} with status {status}")]
    FirmwareRejected {
        /// LMAC message ID that firmware rejected.
        message_id: u16,
        /// Firmware status code from the response.
        status: u16,
    },
    /// Firmware rejected a debug mailbox command with a nonzero status.
    #[error("firmware rejected debug message {message_id:#06x} with status {status:#010x}")]
    DebugFirmwareRejected {
        /// Debug message ID that firmware rejected.
        message_id: u16,
        /// 32-bit debug status code from the response.
        status: u32,
    },
    /// The selected firmware asset has an invalid internal layout.
    #[error("pinned AIC firmware asset has an invalid internal layout")]
    InvalidFirmwareAsset,
    /// Firmware returned or supplied a zero or multicast MAC address.
    #[error("firmware returned an invalid MAC address")]
    InvalidMacAddress,
    /// WPA2 EAPOL MIC verification failed.
    #[error("WPA2 EAPOL MIC verification failed")]
    WpaMic,
    /// A WPA2 EAPOL replay counter failed validation.
    #[error("WPA2 EAPOL replay validation failed")]
    WpaReplay,
    /// The WPA2 RSN information does not match the requested profile.
    #[error("WPA2 RSN information does not match the requested profile")]
    WpaRsn,
    /// A WPA2 handshake message or state transition was invalid.
    #[error("invalid WPA2 handshake message or state")]
    WpaProtocol,
    /// WPA2 key data was invalid, could not be unwrapped, or lacked a GTK.
    #[error("WPA2 key data validation failed")]
    WpaKeyData,
    /// Firmware disconnected the station with a reason code.
    #[error("firmware disconnected the station with reason code {reason_code}")]
    Disconnected {
        /// IEEE 802.11 disconnect reason code reported by firmware.
        reason_code: u16,
    },
    /// The chip or firmware reported an unsupported revision code.
    #[error("unsupported chip revision {0}")]
    UnsupportedRevision(u8),
    /// No room was available for an internal EAPOL transmit frame.
    #[error("TX queue is full")]
    TxQueueFull,
    /// A transmit aggregation policy set either packets or bytes to zero.
    #[error("TX aggregation limits must both be non-zero")]
    InvalidTxAggregation,
    /// The firmware control-command queue exceeded its count or byte capacity.
    #[error("AIC control command queue is full")]
    ControlQueueFull,
    /// The event queue could not accept a non-receive event.
    #[error("AIC event queue is full")]
    EventQueueFull,
    /// An advancement timestamp was earlier than the previous timestamp.
    #[error("owner supplied a non-monotonic timestamp")]
    NonMonotonicTime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum IoPurpose {
    Startup,
    MailboxFlow,
    MailboxWrite,
    ReceiveCount(RxPath),
    ReceiveByteLength(RxPath),
    ReceiveData(RxPath),
    ReceiveOtherAck(RxPath),
    ReceiveOtherClear(RxPath),
    TransmitFlow,
    TransmitData,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RxPath {
    Command,
    Data,
}

pub(super) struct PendingIo {
    pub id: u64,
    pub purpose: IoPurpose,
}
