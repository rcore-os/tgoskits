// SPDX-License-Identifier: MIT
//! Detached display workers.
pub type TaskEntry = alloc::boxed::Box<dyn FnOnce() + Send + 'static>;
#[cfg(any(not(test), axtest))]
pub(crate) use super::{
    relax as yield_now,
    scheduler::{can_block_current, current_task_id, sleep_ns, spawn},
};
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_support::{
    host_can_block as can_block_current, host_current_task_id as current_task_id,
    host_relax as yield_now, host_sleep_ns as sleep_ns, host_spawn as spawn,
};
