//! Time management module.

// RV32 没有 64 位原子指令；`fallback` 后端保持同一 API 与语义。
use portable_atomic::{AtomicU64};
use alloc::{
    borrow::ToOwned,
    sync::{Arc, Weak},
};
use core::{ sync::atomic::{ Ordering}, time::Duration};

use ax_lazyinit::LazyLock;
use ax_runtime::hal::time::{NANOS_PER_SEC, TimeValue, monotonic_time_nanos};
use ax_std::os::arceos::{task as scheduler, task::sync::WaitQueue};
use starry_signal::Signo;
use strum::FromRepr;

use super::PidIdentity;
use crate::{
    sync::{Mutex, RawSpinLock},
    task::poll_process_timer_for_alarm,
};

mod accounting;
mod alarm;
mod common;
mod itimer;
mod rttime;

pub use accounting::{CpuTimeAccounting, ProcessCpuTimeAccounting};
pub(crate) use accounting::{CpuTimeDelta, ProcessCpuTimeSnapshot};
pub(crate) use alarm::{AlarmChange, AlarmSlot, AlarmToken};
pub use alarm::{AlarmTarget, notify_realtime_clock_changed, spawn_alarm_task};
use common::time_value_from_nanos;
pub(crate) use itimer::{ITimerSetting, PendingTimerActions, SetITimerOutcome};
pub use itimer::{ITimerType, ProcessTimerManager};
pub(crate) use rttime::{RttimeLimitAction, check_realtime_tick_limit};

#[cfg(all(test, axtest))]
mod axtest;
