//! Scheduling policy, CPU placement and runtime accounting.

use crate::{
    runtime::context::{runtime_task_system, validate_task_context},
    thread::TaskError,
};
pub use crate::{
    sched::{
        affinity::ThreadAffinityChange,
        algorithm::SchedulerTimestamp,
        policy::{DeadlineFlags, DeadlinePolicy, FairMode, Nice, RtPriority, SchedulePolicy},
    },
    thread::spec::CpuSet,
};

/// A logical processor identifier in the configured topology.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CpuId(u32);

impl CpuId {
    /// Creates a logical processor identifier.
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    /// Returns the numeric identifier.
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the identifier as an array index.
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Returns cumulative non-idle runtime charged by one online CPU.
pub fn cpu_busy_runtime_ns(cpu: CpuId) -> Result<u64, TaskError> {
    runtime_task_system()?.cpu_busy_runtime_ns(cpu)
}

/// Returns the fixed topology width accepted by scheduler affinity masks.
pub fn cpu_topology_len() -> Result<usize, TaskError> {
    Ok(runtime_task_system()?.cpu_topology_len())
}

/// Returns the CPUs that currently accept ordinary shared placement.
///
/// Unlike [`cpu_topology_len`], this snapshot excludes possible CPUs that have
/// not completed scheduler online publication or no longer accept new work.
pub fn active_cpu_set() -> Result<CpuSet, TaskError> {
    validate_task_context()?;
    Ok(runtime_task_system()?.active_cpu_set())
}

/// Returns currently active CPUs allowed to run housekeeping services.
pub fn housekeeping_cpu_set() -> Result<CpuSet, TaskError> {
    validate_task_context()?;
    Ok(runtime_task_system()?.housekeeping_cpu_set())
}

/// Returns the full placement set for fixed per-CPU housekeeping services.
///
/// Returns [`TaskError::NotReady`] if a configured target is offline. This
/// snapshot does not reserve placement. Callers must still handle a failed
/// pinned spawn and publish their service only after every spawn succeeds.
pub fn complete_housekeeping_set() -> Result<CpuSet, TaskError> {
    validate_task_context()?;
    runtime_task_system()?
        .complete_housekeeping_set()?
        .try_clone()
}

/// Acquires a CPU reservation in the current scheduler's exclusive pool.
pub fn lease_exclusive_cpu(cpu: CpuId) -> Result<crate::runtime::ExclusiveCpuLease, TaskError> {
    runtime_task_system()?.lease_exclusive_cpu(cpu)
}

/// Returns the statically configured pool of logical CPUs available for leases.
pub fn exclusive_cpu_pool() -> Result<u128, TaskError> {
    Ok(runtime_task_system()?.exclusive_cpu_pool())
}

/// Acquires the requested exclusive CPUs in one scheduler transaction.
pub fn lease_exclusive_cpus(
    cpus: &[CpuId],
) -> Result<alloc::vec::Vec<crate::runtime::ExclusiveCpuLease>, TaskError> {
    runtime_task_system()?.lease_exclusive_cpus(cpus)
}

pub(crate) mod algorithm;

pub(crate) mod system;

pub(crate) mod policy;

pub(crate) mod affinity;

pub use crate::sched::system::{
    ChargeOutcome, DeadlineActivity, DeadlineActivitySnapshot, DeadlineBandwidthSnapshot,
    DeadlineRuntimeSnapshot, SchedulingClass,
};
