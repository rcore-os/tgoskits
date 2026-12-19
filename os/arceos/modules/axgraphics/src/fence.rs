use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicU8, Ordering},
    time::Duration,
};

use ax_task::sync::WaitQueue;

/// Terminal failure of an accepted graphics operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[repr(u8)]
pub enum FenceFailure {
    /// The device is gone, so the accepted operation has no completion left to
    /// report.
    #[error("device lost")]
    DeviceLost = 2,
    /// The device reported that this operation itself failed.
    #[error("device operation failed")]
    Device     = 3,
    /// An input this operation depends on did not complete successfully, so
    /// this operation cannot succeed either.
    #[error("required input did not complete successfully")]
    Dependency = 4,
    /// The operation was canceled before it produced a device result, as
    /// happens to a timeline placeholder that is never submitted.
    #[error("operation canceled")]
    Canceled   = 5,
}

/// A wait ending does not cancel the accepted operation or release DMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FenceWaitError {
    /// The wait gave up before a terminal result was published; the operation
    /// stays accepted and may still reach a result later.
    #[error("waiting for the operation timed out")]
    Timeout,
    /// The operation reached a terminal failure, which the fence keeps
    /// reporting to every later waiter.
    #[error(transparent)]
    Failed(#[from] FenceFailure),
}

struct FenceState {
    terminal: AtomicU8,
    waiters: WaitQueue,
}

impl FenceState {
    fn new() -> Self {
        Self {
            terminal: AtomicU8::new(PENDING),
            waiters: WaitQueue::new(),
        }
    }
}

const PENDING: u8 = 0;
const SUCCESS: u8 = 1;

/// Allocation failure while creating a fallible fence pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("fence state allocation failed")]
pub struct FenceAllocError;

/// Wait-side reference to one operation's actual result.
#[derive(Clone)]
pub struct Fence(Arc<FenceState>);

/// Unique completion authority retained by the operation owner until a
/// terminal result is known. It is not a DMA stop proof.
#[must_use = "the operation owner must publish a terminal result"]
pub struct FenceSignal(Arc<FenceState>);

impl Fence {
    /// Creates a pending fence and its single completion authority. This
    /// aborts when the shared fence state cannot be allocated;
    /// [`Fence::try_pair`] reports that failure instead.
    pub fn pair() -> (Self, FenceSignal) {
        let state = Arc::new(FenceState::new());
        (Self(state.clone()), FenceSignal(state))
    }

    /// Fallible [`Fence::pair`] for task paths that report allocation failure
    /// instead of aborting. The resulting fence has the same terminal state and
    /// wait queue as [`Fence::pair`].
    pub fn try_pair() -> Result<(Self, FenceSignal), FenceAllocError> {
        let state = Arc::try_new(FenceState::new()).map_err(|_| FenceAllocError)?;
        Ok((Self(state.clone()), FenceSignal(state)))
    }

    /// Read the same immutable terminal result observed by every waiter.
    pub fn result(&self) -> Option<Result<(), FenceFailure>> {
        match self.0.terminal.load(Ordering::Acquire) {
            PENDING => None,
            SUCCESS => Some(Ok(())),
            value if value == FenceFailure::DeviceLost as u8 => Some(Err(FenceFailure::DeviceLost)),
            value if value == FenceFailure::Device as u8 => Some(Err(FenceFailure::Device)),
            value if value == FenceFailure::Dependency as u8 => Some(Err(FenceFailure::Dependency)),
            value if value == FenceFailure::Canceled as u8 => Some(Err(FenceFailure::Canceled)),
            _ => unreachable!("only FenceSignal writes a terminal state"),
        }
    }

    /// Wait in task context, without holding the device control lock.
    pub fn wait(&self, timeout: Duration) -> Result<(), FenceWaitError> {
        self.0
            .waiters
            .wait_timeout_until(timeout, || self.result().is_some());
        match self.result() {
            Some(result) => result.map_err(Into::into),
            None => Err(FenceWaitError::Timeout),
        }
    }
}

impl FenceSignal {
    /// Publish the actual result and wake waiters in task context. Call after
    /// releasing the device lock. Losing the signal capability is not success
    /// or cancellation; the operation owner must choose an explicit result.
    pub fn complete(self, result: Result<(), FenceFailure>) {
        let terminal = result.map_or_else(|failure| failure as u8, |()| SUCCESS);
        // This single-use token is the only writer. The release pairs with
        // result() and publishes the device owner's earlier software updates.
        self.0.terminal.store(terminal, Ordering::Release);
        self.0.waiters.notify_all();
    }
}
