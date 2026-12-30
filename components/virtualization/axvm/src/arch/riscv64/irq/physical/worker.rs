//! A fresh waiter and a single task own each run's guest injections.

use std::sync::{Arc, atomic::Ordering};

use super::RunInputs;
use crate::{AxVmError, AxVmResult, ThreadHandle, host::task};

pub(super) struct Worker(ThreadHandle);

impl Worker {
    pub(super) fn start(inputs: Arc<RunInputs>) -> AxVmResult<Self> {
        let vm_id = inputs.guest.vm_id;
        let cpus = task::housekeeping_cpu_set()
            .map_err(|error| AxVmError::host("read housekeeping CPU availability", error))?;
        task::builder(std::format!("VM[{vm_id}]-plic-physical"))
            .affinity(cpus)
            .stack_size(0x20_000)
            .spawn(move || {
                loop {
                    inputs.notify.wait();
                    if !inputs.accepting.load(Ordering::Acquire) {
                        break;
                    }
                    inputs.inject_pending();
                }
            })
            .map(Self)
            .map_err(|error| AxVmError::host("start RISC-V physical IRQ worker", error))
    }

    pub(super) fn stop(&mut self, inputs: &RunInputs) -> AxVmResult {
        inputs.notify.notify();
        self.0
            .clone()
            .join()
            .map(|_| ())
            .map_err(|error| AxVmError::host("join RISC-V physical IRQ worker", error))
    }
}
