use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::Ordering;

use rd_net::{NetError, NetRearmResult, WifiControlProgress};

use super::{super::WifiControlRequest, QueueGroupExecutor};

pub(in crate::queue_runtime) struct WifiExecutorSlot {
    pub(in crate::queue_runtime) group_index: usize,
    pub(in crate::queue_runtime) control: Box<dyn rd_net::WifiControl>,
    pub(in crate::queue_runtime) queue: Arc<concurrent_queue::ConcurrentQueue<WifiControlRequest>>,
    pub(in crate::queue_runtime) active: Option<ActiveWifiRequest>,
}

pub(in crate::queue_runtime) struct ActiveWifiRequest {
    request: WifiControlRequest,
    wait: WifiWait,
}

enum WifiWait {
    Ready,
    Interrupt {
        irq_generation: u64,
        owner_poll_generation: u64,
    },
    InterruptUntil {
        irq_generation: u64,
        owner_poll_generation: u64,
        deadline_nanos: u64,
    },
    Deadline {
        deadline_nanos: u64,
    },
}

pub(super) fn process_wifi_requests(
    groups: &mut [QueueGroupExecutor],
    wifi: &mut [WifiExecutorSlot],
) -> bool {
    let mut handled = false;
    for slot in wifi {
        let now_nanos = ax_time::monotonic_time_nanos();
        if let Some(active) = slot.active.take() {
            if !active.wait.is_ready(&groups[slot.group_index], now_nanos) {
                slot.active = Some(active);
                continue;
            }
            handled = true;
            advance_wifi_request(
                slot,
                &mut groups[slot.group_index],
                active.request,
                now_nanos,
            );
        } else if let Ok(request) = slot.queue.pop() {
            handled = true;
            start_wifi_request(slot, &mut groups[slot.group_index], request, now_nanos);
        }
    }
    handled
}

fn start_wifi_request(
    slot: &mut WifiExecutorSlot,
    group: &mut QueueGroupExecutor,
    request: WifiControlRequest,
    now_nanos: u64,
) {
    let progress = run_wifi_step(group, || {
        slot.control
            .start(request.transaction.operation(), now_nanos)
    });
    if progress.is_ok() {
        group.shared.schedule_task();
    }
    finish_wifi_step(slot, group, request, progress);
}

fn advance_wifi_request(
    slot: &mut WifiExecutorSlot,
    group: &mut QueueGroupExecutor,
    request: WifiControlRequest,
    now_nanos: u64,
) {
    let progress = run_wifi_step(group, || slot.control.advance(now_nanos));
    finish_wifi_step(slot, group, request, progress);
}

fn run_wifi_step(
    group: &mut QueueGroupExecutor,
    step: impl FnOnce() -> Result<WifiControlProgress, NetError>,
) -> Result<(WifiControlProgress, bool), NetError> {
    group.group.owner.control().quiesce()?;
    let progress = step();
    let rearm = group
        .group
        .owner
        .control()
        .rearm_and_check(ax_time::monotonic_time_nanos());
    match (progress, rearm) {
        (Ok(progress), Ok(NetRearmResult::Idle)) => Ok((progress, false)),
        (Ok(progress), Ok(NetRearmResult::WorkPending(_))) => Ok((progress, true)),
        (Ok(progress), Ok(NetRearmResult::RetryAt { deadline_nanos })) => {
            group.retry_at = Some(deadline_nanos);
            Ok((progress, false))
        }
        (Err(error), Ok(_)) => Err(error),
        (_, Err(error)) => {
            group.shared.disable();
            Err(error)
        }
    }
}

fn finish_wifi_step(
    slot: &mut WifiExecutorSlot,
    group: &mut QueueGroupExecutor,
    request: WifiControlRequest,
    progress: Result<(WifiControlProgress, bool), NetError>,
) {
    match progress {
        Ok((WifiControlProgress::Complete, work_pending)) => {
            if work_pending {
                group.shared.schedule_task();
            }
            let _ = request.completion.try_send(Ok(()));
        }
        Ok((progress, work_pending)) => {
            let wait = if work_pending {
                WifiWait::Ready
            } else {
                WifiWait::from_progress(progress, group)
            };
            slot.active = Some(ActiveWifiRequest { request, wait });
        }
        Err(error) => {
            log::error!("Wi-Fi owner transaction failed: {error:?}");
            let _ = slot.control.cancel();
            let _ = request.completion.try_send(Err(error));
        }
    }
}

impl WifiWait {
    fn from_progress(progress: WifiControlProgress, group: &QueueGroupExecutor) -> Self {
        match progress {
            WifiControlProgress::Complete => Self::Ready,
            WifiControlProgress::WaitForInterrupt => Self::Interrupt {
                irq_generation: group.shared.stats.irq.load(Ordering::Acquire),
                owner_poll_generation: group.shared.stats.poll_batches.load(Ordering::Acquire),
            },
            WifiControlProgress::WaitForInterruptUntil { deadline_nanos } => Self::InterruptUntil {
                irq_generation: group.shared.stats.irq.load(Ordering::Acquire),
                owner_poll_generation: group.shared.stats.poll_batches.load(Ordering::Acquire),
                deadline_nanos,
            },
            WifiControlProgress::RetryAt { deadline_nanos } => Self::Deadline { deadline_nanos },
        }
    }

    fn is_ready(&self, group: &QueueGroupExecutor, now_nanos: u64) -> bool {
        match self {
            Self::Ready => true,
            Self::Interrupt {
                irq_generation,
                owner_poll_generation,
            } => owner_progress_ready(
                *irq_generation,
                group.shared.stats.irq.load(Ordering::Acquire),
                *owner_poll_generation,
                group.shared.stats.poll_batches.load(Ordering::Acquire),
            ),
            Self::InterruptUntil {
                irq_generation,
                owner_poll_generation,
                deadline_nanos,
            } => {
                owner_progress_ready(
                    *irq_generation,
                    group.shared.stats.irq.load(Ordering::Acquire),
                    *owner_poll_generation,
                    group.shared.stats.poll_batches.load(Ordering::Acquire),
                ) || now_nanos >= *deadline_nanos
            }
            Self::Deadline { deadline_nanos } => now_nanos >= *deadline_nanos,
        }
    }

    const fn deadline(&self) -> Option<u64> {
        match self {
            Self::Deadline { deadline_nanos } | Self::InterruptUntil { deadline_nanos, .. } => {
                Some(*deadline_nanos)
            }
            Self::Ready | Self::Interrupt { .. } => None,
        }
    }
}

const fn owner_progress_ready(
    irq_generation: u64,
    current_irq_generation: u64,
    owner_poll_generation: u64,
    current_owner_poll_generation: u64,
) -> bool {
    current_irq_generation != irq_generation
        || current_owner_poll_generation != owner_poll_generation
}

impl WifiExecutorSlot {
    pub(super) fn has_runnable_work(&self, groups: &[QueueGroupExecutor], now_nanos: u64) -> bool {
        match &self.active {
            Some(active) => active.wait.is_ready(&groups[self.group_index], now_nanos),
            None => !self.queue.is_empty(),
        }
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.active
            .as_ref()
            .and_then(|active| active.wait.deadline())
    }

    pub(super) fn cancel_active(&mut self) {
        if let Some(active) = self.active.take() {
            let _ = self.control.cancel();
            let _ = active.request.completion.try_send(Err(NetError::Stopped));
        }
        self.queue.close();
        while self.queue.pop().is_ok() {}
    }

    pub(super) fn abandon_active(&self) {
        if let Some(active) = &self.active {
            let _ = active.request.completion.try_send(Err(NetError::Stopped));
        }
        self.queue.close();
        while self.queue.pop().is_ok() {}
    }
}
