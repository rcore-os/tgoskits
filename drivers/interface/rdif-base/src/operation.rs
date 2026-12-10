//! Acceptance and completion for owned, possibly asynchronous device requests.

use core::num::NonZeroU64;

/// Operation identity scoped to one device instance and reset generation.
/// Issuers must not reuse identities with unretired results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OperationId {
    pub device: NonZeroU64,
    pub generation: NonZeroU64,
    pub sequence: NonZeroU64,
}

/// A request whose resources the device has accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submission<T> {
    /// The operation ended successfully; the payload is ready for the caller.
    Complete(T),
    /// Exactly one typed terminal result will be published by the device.
    Pending(OperationId),
}

/// A request rejected before it changed device or published state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError<Request, Error> {
    /// Temporary backpressure. The caller retains the request and may retry.
    Busy(Request),
    /// The caller retains the request and may inspect the rejection reason.
    Rejected { request: Request, error: Error },
}

/// Terminal result of a previously accepted pending operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion<T, E> {
    pub operation: OperationId,
    pub result: Result<T, E>,
}
