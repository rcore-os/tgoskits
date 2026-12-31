//! Contracts implemented by platform backends, not by device drivers.

mod allocation;
mod binding;
mod cache;
mod streaming;

pub use allocation::DmaAllocation;
pub use binding::DmaBinding;
pub use cache::{CacheOps, DmaCache};
pub use streaming::DmaStreaming;

/// The capabilities retained together by a [`crate::DeviceDma`].
///
/// Implement the four constituent contracts on the same domain owner.
/// The driver only receives `DeviceDma`, never independent parts from
/// different devices. There is no additional dispatch or registration.
pub trait DmaOp:
    DmaAllocation + DmaStreaming + DmaBinding + DmaCache + Send + Sync + 'static
{
}

impl<T> DmaOp for T where
    T: DmaAllocation + DmaStreaming + DmaBinding + DmaCache + Send + Sync + 'static
{
}
