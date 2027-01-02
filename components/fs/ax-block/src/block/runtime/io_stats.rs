//! Per-device accounting owned by request completion, independent of waiters.

use alloc::sync::Arc;
use core::time::Duration;

use rdif_block::RequestOp;

use crate::os::{monotonic_time, sync::RawSpinLock};

/// One device's cumulative admitted-request I/O statistics.
///
/// Durations use monotonic nanoseconds; sectors are terminally retired request
/// bytes in 512-byte units, including bytes completed with an I/O error. They
/// are not a measure of successful hardware transfers. Accounting begins after
/// runtime admission and includes software channel and hardware retry waits.
/// In-flight and busy time cover reads, writes and zero-range mutations. Zeroing
/// contributes to the write counters. `Flush` is the separate hardware flush
/// command, like Linux's internal `flush_rq`, not its containing write/PREFLUSH
/// request. Weighted time sums completed read/write/zero/flush latency;
/// snapshots never charge unfinished request latency to that field. A cancelled
/// pre-enqueue admission releases in-flight state without completing an I/O.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BlockIoStats {
    /// Terminal read operations, including failed reads.
    pub reads: u64,
    /// Successful terminal read operations transferred with multiple DMA segments.
    pub sg_reads: u64,
    /// Retired read bytes in 512-byte units, including failed reads.
    pub sectors_read: u64,
    /// Cumulative read latency in monotonic nanoseconds.
    pub read_ns: u64,
    /// Terminal write and write-zeroes operations, including failures.
    pub writes: u64,
    /// Successful terminal write and write-zeroes operations transferred with multiple DMA segments.
    pub sg_writes: u64,
    /// Retired write and write-zeroes bytes in 512-byte units.
    pub sectors_written: u64,
    /// Cumulative write and write-zeroes latency in monotonic nanoseconds.
    pub write_ns: u64,
    /// Terminal hardware flush operations, including failed flushes.
    pub flushes: u64,
    /// Cumulative hardware flush latency in monotonic nanoseconds.
    pub flush_ns: u64,
    /// Terminal completions reported with an I/O failure.
    pub failed_requests: u64,
    /// Admitted non-flush requests that have not completed or been cancelled.
    pub inflight: u64,
    /// Monotonic nanoseconds during which a non-flush request was in flight.
    pub busy_ns: u64,
    /// Sum of terminal read, write, zero, and flush latencies in nanoseconds.
    pub weighted_ns: u64,
}

#[derive(Default)]
struct IoState {
    counters: BlockIoStats,
    updated: Duration,
}

#[derive(Default)]
pub(super) struct DeviceIoMetrics {
    state: RawSpinLock<IoState>,
}

impl DeviceIoMetrics {
    pub(super) fn snapshot(&self) -> BlockIoStats {
        let mut state = self.state.lock_irqsave();
        state.advance(monotonic_time());
        state.counters
    }
}

impl IoState {
    fn advance(&mut self, now: Duration) {
        let elapsed = nanos(now.saturating_sub(self.updated));
        if self.counters.inflight != 0 {
            self.counters.busy_ns = self.counters.busy_ns.saturating_add(elapsed);
        }
        self.updated = self.updated.max(now);
    }

    fn begin(&mut self, now: Duration, op: RequestOp) {
        self.advance(now);
        if op != RequestOp::Flush {
            self.counters.inflight += 1;
        }
    }

    fn cancel(&mut self, now: Duration, op: RequestOp) {
        self.advance(now);
        if op != RequestOp::Flush {
            self.counters.inflight -= 1;
        }
    }

    fn complete(
        &mut self,
        now: Duration,
        started: Duration,
        op: RequestOp,
        sectors: u64,
        failed: bool,
        multi_segment: bool,
    ) {
        self.advance(now);
        if op != RequestOp::Flush {
            self.counters.inflight -= 1;
        }
        let elapsed = nanos(now.saturating_sub(started));
        self.counters.weighted_ns = self.counters.weighted_ns.saturating_add(elapsed);
        if failed {
            self.counters.failed_requests += 1;
        }
        match op {
            RequestOp::Read => {
                self.counters.reads += 1;
                if !failed && multi_segment {
                    self.counters.sg_reads += 1;
                }
                self.counters.sectors_read = self.counters.sectors_read.saturating_add(sectors);
                self.counters.read_ns = self.counters.read_ns.saturating_add(elapsed);
            }
            RequestOp::Write | RequestOp::WriteZeroes => {
                self.counters.writes += 1;
                if !failed && multi_segment {
                    self.counters.sg_writes += 1;
                }
                self.counters.sectors_written =
                    self.counters.sectors_written.saturating_add(sectors);
                self.counters.write_ns = self.counters.write_ns.saturating_add(elapsed);
            }
            RequestOp::Flush => {
                self.counters.flushes += 1;
                self.counters.flush_ns = self.counters.flush_ns.saturating_add(elapsed);
            }
        }
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Moves with the sole completion sender from runtime admission onward.
/// Dropping a receiver cannot stop accounting. Validation and admission errors
/// precede construction. A pre-enqueue return/cancellation abandons this lease;
/// accepted requests must publish a terminal completion, even on failure.
pub(super) struct RequestAccounting {
    metrics: Arc<DeviceIoMetrics>,
    op: RequestOp,
    sectors: u64,
    multi_segment: bool,
    started: Option<Duration>,
}

impl RequestAccounting {
    pub(super) fn new(
        metrics: Arc<DeviceIoMetrics>,
        op: RequestOp,
        sectors: u64,
        multi_segment: bool,
    ) -> Self {
        let started = {
            let mut state = metrics.state.lock_irqsave();
            let now = monotonic_time();
            state.begin(now, op);
            now
        };
        Self {
            metrics,
            op,
            sectors,
            multi_segment,
            started: Some(started),
        }
    }

    pub(super) fn complete(&mut self, failed: bool) {
        if let Some(started) = self.started.take() {
            let mut state = self.metrics.state.lock_irqsave();
            state.complete(
                monotonic_time(),
                started,
                self.op,
                self.sectors,
                failed,
                self.multi_segment,
            );
        }
    }
}

impl Drop for RequestAccounting {
    fn drop(&mut self) {
        // Only pre-enqueue returns/cancellation abandon accounting. Accepted
        // requests publish terminal completions through the hctx, including
        // shutdown/protocol failures; dropping a receiver does not own this lease.
        if self.started.take().is_some() {
            let mut state = self.metrics.state.lock_irqsave();
            state.cancel(monotonic_time(), self.op);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_rw_and_hardware_flush_account_completed_latency_and_retired_bytes() {
        for write_op in [RequestOp::Write, RequestOp::WriteZeroes] {
            let ms = Duration::from_millis;
            let mut state = IoState::default();
            state.begin(ms(10), RequestOp::Read);
            state.begin(ms(20), write_op);
            state.begin(ms(22), RequestOp::Flush);
            assert_eq!(state.counters.inflight, 2);
            state.advance(ms(25));
            assert_eq!(state.counters.busy_ns, 15_000_000);
            assert_eq!(
                state.counters.weighted_ns, 0,
                "unfinished latency must not enter weighted time"
            );
            state.complete(ms(30), ms(10), RequestOp::Read, 8, false, true);
            assert_eq!(state.counters.weighted_ns, 20_000_000);
            state.complete(ms(40), ms(20), write_op, 16, true, true);
            state.complete(ms(50), ms(22), RequestOp::Flush, 0, false, false);
            state.advance(ms(100));
            assert_eq!(state.counters.busy_ns, 30_000_000);
            assert_eq!(state.counters.weighted_ns, 68_000_000);
            assert_eq!(state.counters.flush_ns, 28_000_000);
            assert_eq!(state.counters.inflight, 0);
            assert_eq!(state.counters.read_ns, 20_000_000);
            assert_eq!(state.counters.write_ns, 20_000_000);
            assert_eq!(state.counters.sectors_read, 8);
            assert_eq!(
                state.counters.sectors_written, 16,
                "failed retirement still accounts request bytes"
            );
            assert_eq!(state.counters.failed_requests, 1);
            assert_eq!(state.counters.sg_reads, 1);
            assert_eq!(
                state.counters.sg_writes, 0,
                "failed multi-segment writes must not count as SG successes"
            );
            let completed = state.counters;
            state.begin(ms(110), RequestOp::Read);
            state.begin(ms(120), write_op);
            state.begin(ms(125), RequestOp::Flush);
            state.cancel(ms(130), write_op);
            assert_eq!(state.counters.inflight, 1);
            state.cancel(ms(140), RequestOp::Read);
            state.cancel(ms(150), RequestOp::Flush);
            state.advance(ms(200));
            assert_eq!(
                state.counters,
                BlockIoStats {
                    busy_ns: completed.busy_ns + 30_000_000,
                    ..completed
                },
                "pre-enqueue cancellation only closes the observed busy interval"
            );
        }
    }
}
