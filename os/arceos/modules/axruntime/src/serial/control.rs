use alloc::collections::VecDeque;

use rdif_serial::Config;

use crate::{
    RuntimeError, RuntimeResult,
    completion::{self, Completion},
    task::sync::RawSpinLock,
};

pub(super) const CONTROL_QUEUE_CAPACITY: usize = 32;

pub(super) enum ControlOp {
    Start(Config),
    AdoptFirmwareConsole,
    Shutdown,
    SetConfig(Config),
    DiscardRx,
    DiscardTx,
}

pub(super) struct ControlCommand {
    pub(super) op: ControlOp,
    completion: Completion<RuntimeResult>,
}

impl ControlCommand {
    pub(super) fn complete(self, result: RuntimeResult) {
        self.completion.complete(result);
    }
}

pub(super) type DrainCompletion = Completion<RuntimeResult>;

pub(super) enum ControlRequest {
    Command(ControlCommand),
    DrainTx(DrainCompletion),
}

pub(super) struct ControlQueue {
    requests: RawSpinLock<VecDeque<ControlRequest>>,
}

impl ControlQueue {
    pub(super) fn new() -> Self {
        Self {
            requests: RawSpinLock::new(VecDeque::with_capacity(CONTROL_QUEUE_CAPACITY)),
        }
    }

    pub(super) fn submit(&self, op: ControlOp, notify: impl FnOnce()) -> RuntimeResult {
        self.enqueue(
            |completion| ControlRequest::Command(ControlCommand { op, completion }),
            notify,
        )
    }

    pub(super) fn submit_drain(&self, notify: impl FnOnce()) -> RuntimeResult {
        self.enqueue(ControlRequest::DrainTx, notify)
    }

    fn enqueue(
        &self,
        request: impl FnOnce(Completion<RuntimeResult>) -> ControlRequest,
        notify: impl FnOnce(),
    ) -> RuntimeResult {
        let (completion, waiter) = completion::pair();
        let request = request(completion);
        {
            let mut requests = self.requests.lock_irqsave();
            if requests.len() == CONTROL_QUEUE_CAPACITY {
                return Err(RuntimeError::SerialControlBusy);
            }
            requests.push_back(request);
        }
        notify();
        waiter.wait()
    }

    pub(super) fn try_pop(&self) -> Option<ControlRequest> {
        self.requests.lock_irqsave().pop_front()
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.requests.lock_irqsave().is_empty()
    }
}
