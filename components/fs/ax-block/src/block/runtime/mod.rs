//! IRQ-driven block runtime, completion tracking, and device statistics.

mod channel;
mod completion;
mod dma;
mod hctx;
mod io_stats;
mod irq;
mod lifecycle;
mod metrics;
#[cfg(test)]
mod test_progress;
mod waiters;
pub use completion::{CompletionGroup, CompletionSubscription};
pub use io_stats::BlockIoStats;
pub use irq::BlockIrqAction;
pub use lifecycle::{
    BlockIrqSource, BlockRuntime, DeviceRef, RdifBlockDevice, RdifBlockGroup, online_smp,
    release_block_irqs_for_passthrough,
};
pub use metrics::{BlockBatchStats, block_batch_stats};
#[cfg(feature = "cache")]
pub(super) use waiters::AsyncWaiters;
