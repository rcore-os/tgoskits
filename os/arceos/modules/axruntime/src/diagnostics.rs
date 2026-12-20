//! Runtime observations for scheduler and execution-context diagnostics.

#[cfg(feature = "scheduler-tick-pause")]
pub use crate::clock_event_runtime::{SchedulerTickPauseError, with_scheduler_tick_paused};
#[cfg(feature = "qperf-metrics")]
pub use crate::thread::scheduler_events::{
    QperfRuntimeSchedulerMetricsSnapshot, qperf_runtime_scheduler_metrics_snapshot,
};
pub use crate::{
    clock_event_runtime::{active_scheduler_tick_stopped, periodic_scheduler_tick_count},
    thread::{
        context::{StackGuardPageFault, diagnose_current_stack_guard_page_fault},
        runtime_impl::{
            SchedSwitchTraceHook, install_sched_switch_trace_hook, publish_sched_switch_trace_gate,
        },
        scheduler_events::timer_irq_count,
    },
};
