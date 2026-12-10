use thiserror::Error;

use super::IvshmemMessageId;

/// Errors produced while sending or receiving an ivshmem logical message.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum IvshmemMessageTransferError {
    /// The slot ring has no free entry for the requested operation.
    #[error("the ivshmem slot ring is full")]
    SlotFull,
    /// A new message was requested while another message is still being sent.
    #[error("an ivshmem message send is already in progress")]
    SendInProgress,
    /// The operation requires an active outgoing message.
    #[error("no ivshmem message send is in progress")]
    NoMessageInProgress,
    /// The supplied input is longer than the unsent part of the message.
    #[error("input has {provided} bytes but only {remaining} message bytes remain")]
    InputExceedsRemaining {
        /// Number of bytes not yet sent.
        remaining: u64,
        /// Number of bytes supplied by the caller.
        provided: usize,
    },
    /// This sender has used every nonzero V1 message identifier.
    #[error("the ivshmem message identifier space is exhausted")]
    MessageIdExhausted,
    /// The frame uses a message protocol version unsupported by this crate.
    #[error("unsupported ivshmem message version {version}")]
    UnsupportedVersion {
        /// Version byte observed in the slot.
        version: u8,
    },
    /// The frame contains flag bits unknown to this protocol version.
    #[error("unknown ivshmem message flags {flags:#04x}")]
    UnknownFlags {
        /// Raw flags byte observed in the slot.
        flags: u8,
    },
    /// The frame header or its flag/length combination is invalid.
    #[error("malformed ivshmem message frame header")]
    MalformedHeader,
    /// A frame without `FIRST` was observed while no message was active.
    #[error("ivshmem message frame is missing FIRST")]
    MissingFirst,
    /// A second `FIRST` frame was observed during an active message.
    #[error("unexpected FIRST in an active ivshmem message")]
    UnexpectedFirst,
    /// A fragment does not belong to the active message.
    #[error("expected ivshmem message {expected:?}, received {actual:?}")]
    UnexpectedMessageId {
        /// Active transport message identifier.
        expected: IvshmemMessageId,
        /// Identifier found in the frame.
        actual: IvshmemMessageId,
    },
    /// A fragment changed the declared total message length.
    #[error("expected ivshmem message length {expected}, received {actual}")]
    InconsistentMessageLength {
        /// Length declared by the first frame.
        expected: u64,
        /// Length declared by the inconsistent frame.
        actual: u64,
    },
    /// A frame declares more fragment bytes than its slot can hold.
    #[error("ivshmem fragment length {length} exceeds slot capacity {capacity}")]
    FragmentTooLarge {
        /// Declared fragment length.
        length: usize,
        /// Maximum fragment capacity for the frame.
        capacity: usize,
    },
    /// Received fragments exceed the declared message length.
    #[error("received {received} bytes for an ivshmem message declared as {declared} bytes")]
    MessageLengthExceeded {
        /// Length declared by the message.
        declared: u64,
        /// Length after accepting the offending fragment.
        received: u64,
    },
    /// A `LAST` frame did not end at the declared message length.
    #[error("LAST ended at {actual} bytes, expected {expected}")]
    LengthMismatchAtLast {
        /// Declared message length.
        expected: u64,
        /// Accumulated length at `LAST`.
        actual: u64,
    },
    /// A frame without `LAST` already reached the declared message length.
    ///
    /// Non-empty messages reject zero-length fragments, so no later frame can
    /// complete the message without exceeding the declared length.
    #[error("frame without LAST reached the declared {declared} byte message length")]
    MissingLast {
        /// Declared message length.
        declared: u64,
    },
    /// The output cannot hold the next complete slot fragment.
    #[error("output has {provided} bytes but the next fragment requires {required}")]
    BufferTooSmall {
        /// Space required for the next fragment.
        required: usize,
        /// Space currently available.
        provided: usize,
    },
    /// A full ring has no terminal frame; waiting without consuming cannot finish.
    /// This is an inspection limit, not a protocol error. Use streaming reads.
    #[error("the ivshmem message requires streaming consumption of the full ring")]
    StreamingRequired,
    /// The peer explicitly aborted the active message.
    #[error("the peer aborted the active ivshmem message")]
    TransferAborted,
    /// The ivshmem incarnation no longer matches the session that created this
    /// endpoint.
    #[error("the ivshmem message session changed")]
    SessionLost,
    /// An ivshmem producer/consumer cursor pair is outside one ring window.
    #[error(
        "ivshmem cursors producer={producer} consumer={consumer} are outside one ring capacity"
    )]
    CursorOutOfRange {
        /// TX tail observed for this direction.
        producer: u32,
        /// RX head observed for this direction.
        consumer: u32,
    },
}
