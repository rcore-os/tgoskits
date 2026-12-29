//! Acceptance and completion for owned, possibly asynchronous requests.
#![no_std]

use core::num::NonZeroU64;

/// Operation identity scoped to one device instance and reset generation.
/// Issuers must not reuse identities with unretired results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OperationId {
    /// Identity of the device instance that accepted the operation.
    pub device: NonZeroU64,
    /// Reset generation of that device, so identities do not survive a reset.
    pub generation: NonZeroU64,
    /// Per-device sequence number, issued once per accepted operation.
    pub sequence: NonZeroU64,
}

/// A request whose resources the device has accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submission<T, I = OperationId> {
    /// The operation ended successfully; the payload is ready for the caller.
    Complete(
        /// The payload the device produced for the caller.
        T,
    ),
    /// Exactly one typed terminal result will be published by the device.
    Pending(
        /// Identity under which the device will publish the terminal result.
        I,
    ),
}

/// A request rejected before it changed device or published state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError<Request, Error> {
    /// Temporary backpressure. The caller retains the request and may retry.
    Busy(
        /// The request, handed back unchanged so the caller can retry it.
        Request,
    ),
    /// The caller retains the request and may inspect the rejection reason.
    Rejected {
        /// The request, handed back unchanged.
        request: Request,
        /// Why the device refused it.
        error: Error,
    },
}

/// Terminal result of a previously accepted pending operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion<T, E, I = OperationId> {
    /// Identity of the operation this result terminates.
    pub operation: I,
    /// Outcome the device reported for that operation.
    pub result: Result<T, E>,
}
