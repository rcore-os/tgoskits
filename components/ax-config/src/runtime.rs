use std::{alloc::Layout, env, num::ParseIntError};

use crate::{ConfigError, LogicalCpuList, RuntimeOptions};

/// Default fixed CPU capacity, independent of discovered online CPU count.
pub const DEFAULT_CPU_CAPACITY: usize = 16;
/// Default task stack size in bytes.
pub const DEFAULT_TASK_STACK_SIZE: usize = 0x40000;
/// Default scheduler tick interval in milliseconds.
pub const DEFAULT_SCHEDULER_TICK_MS: u64 = 10;

const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const PAGE_SIZE: usize = 4096;

/// Raw environment snapshot for one build request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeEnv {
    /// Raw `SMP` environment value, if present.
    pub smp: Option<String>,
    /// Raw `AX_TASK_STACK_SIZE` environment value, if present.
    pub task_stack_size: Option<String>,
    /// Raw `AX_TASK_THREAD_CAPACITY` environment value, if present.
    pub thread_capacity: Option<String>,
    /// Raw `AX_SCHEDULER_TICK_MS` environment value, if present.
    pub scheduler_tick_ms: Option<String>,
    /// Raw `AX_NOHZ_FULL` environment value, if present.
    pub nohz_full: Option<String>,
    /// Raw `AX_EXCLUSIVE_CPU_POOL` environment value, if present.
    pub exclusive_cpu_pool: Option<String>,
    /// Raw `AX_HOUSEKEEPING_CPUS` environment value, if present.
    pub housekeeping_cpus: Option<String>,
}

/// Effective runtime values returned by [`resolve_runtime`].
///
/// Callers constructing or modifying this value must preserve the same validated
/// nonzero, stack-layout and finite-clock-domain constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeValues {
    /// Effective nonzero logical CPU capacity.
    pub cpu_capacity: usize,
    /// Validated task stack size in bytes.
    pub task_stack_size: usize,
    /// Validated optional scheduler thread capacity.
    pub thread_capacity: Option<usize>,
    /// Validated scheduler tick interval in milliseconds.
    pub scheduler_tick_ms: u64,
    /// Logical CPUs selected for adaptive scheduler ticks.
    pub nohz_full: LogicalCpuList,
    /// Logical CPUs reserved for host-wide exclusive leases.
    pub exclusive_cpu_pool: LogicalCpuList,
    /// Shared logical CPUs available for ordinary host IRQ and worker placement.
    pub housekeeping_cpus: LogicalCpuList,
}

impl RuntimeEnv {
    /// Read each relevant variable once, rejecting non-Unicode values.
    ///
    /// Numeric parsing is deferred so typed overrides can supersede malformed
    /// numeric strings. No process environment is modified.
    pub fn capture() -> Result<Self, ConfigError> {
        Ok(Self {
            smp: capture("SMP")?,
            task_stack_size: capture("AX_TASK_STACK_SIZE")?,
            thread_capacity: capture("AX_TASK_THREAD_CAPACITY")?,
            scheduler_tick_ms: capture("AX_SCHEDULER_TICK_MS")?,
            nohz_full: capture("AX_NOHZ_FULL")?,
            exclusive_cpu_pool: capture("AX_EXCLUSIVE_CPU_POOL")?,
            housekeeping_cpus: capture("AX_HOUSEKEEPING_CPUS")?,
        })
    }
}

impl RuntimeValues {
    /// Convert the tick interval to nanoseconds without reparsing.
    ///
    /// Returns an error for zero, multiplication overflow, or values outside
    /// the signed clock domain, including values constructed without resolution.
    pub fn scheduler_tick_interval_nanos(&self) -> Result<u64, ConfigError> {
        checked_tick_interval_nanos(self.scheduler_tick_ms)
    }
}

/// Resolve each parameter independently: typed input, environment, then default.
///
/// Only the winning numeric source is parsed. Resolution does not change the
/// caller's CPU Option or imply that SMP is enabled.
pub fn resolve_runtime(
    max_cpu_num: Option<usize>,
    options: RuntimeOptions,
    env: &RuntimeEnv,
) -> Result<RuntimeValues, ConfigError> {
    let cpu_capacity = choose(
        max_cpu_num,
        env.smp.as_deref(),
        DEFAULT_CPU_CAPACITY,
        "SMP",
        parse_usize,
    )?;
    if cpu_capacity == 0 {
        return Err(ConfigError::invalid(
            "max_cpu_num",
            cpu_capacity,
            "a nonzero CPU capacity",
        ));
    }
    let task_stack_size = choose(
        options.task_stack_size,
        env.task_stack_size.as_deref(),
        DEFAULT_TASK_STACK_SIZE,
        "AX_TASK_STACK_SIZE",
        parse_usize,
    )?;
    validate_stack(task_stack_size)?;
    let thread_capacity = match env.thread_capacity.as_deref() {
        None => None,
        Some(value) => {
            let capacity = parse_usize(value).map_err(|source| ConfigError::Number {
                field: "AX_TASK_THREAD_CAPACITY",
                value: value.into(),
                source,
            })?;
            if capacity == 0 {
                return Err(ConfigError::invalid(
                    "AX_TASK_THREAD_CAPACITY",
                    capacity,
                    "a nonzero thread capacity",
                ));
            }
            Some(capacity)
        }
    };
    let scheduler_tick_ms = choose(
        options.scheduler_tick_ms,
        env.scheduler_tick_ms.as_deref(),
        DEFAULT_SCHEDULER_TICK_MS,
        "AX_SCHEDULER_TICK_MS",
        parse_u64,
    )?;
    checked_tick_interval_nanos(scheduler_tick_ms)?;
    let nohz_full = resolve_cpu_list(
        options.nohz_full,
        env.nohz_full.as_deref(),
        "runtime.nohz_full",
        cpu_capacity,
    )?;
    let exclusive_cpu_pool = resolve_cpu_list(
        options.exclusive_cpu_pool,
        env.exclusive_cpu_pool.as_deref(),
        "runtime.exclusive_cpu_pool",
        cpu_capacity,
    )?;
    let housekeeping_cpus = resolve_cpu_list(
        options.housekeeping_cpus,
        env.housekeeping_cpus.as_deref(),
        "runtime.housekeeping_cpus",
        cpu_capacity,
    )?;
    if exclusive_cpu_pool.mask() & housekeeping_cpus.mask() != 0 {
        return Err(ConfigError::invalid(
            "runtime.housekeeping_cpus",
            housekeeping_cpus,
            "logical CPUs outside the exclusive CPU pool",
        ));
    }
    Ok(RuntimeValues {
        cpu_capacity,
        task_stack_size,
        thread_capacity,
        scheduler_tick_ms,
        nohz_full,
        exclusive_cpu_pool,
        housekeeping_cpus,
    })
}

/// Resolve runtime inputs for a Cargo build script and declare their invalidation.
pub fn load_build_env() -> Result<RuntimeValues, ConfigError> {
    for key in [
        "SMP",
        "AX_TASK_STACK_SIZE",
        "AX_TASK_THREAD_CAPACITY",
        "AX_SCHEDULER_TICK_MS",
        "AX_NOHZ_FULL",
        "AX_EXCLUSIVE_CPU_POOL",
        "AX_HOUSEKEEPING_CPUS",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }
    resolve_runtime(None, RuntimeOptions::default(), &RuntimeEnv::capture()?)
}

fn resolve_cpu_list(
    typed: Option<LogicalCpuList>,
    raw: Option<&str>,
    field: &'static str,
    cpu_capacity: usize,
) -> Result<LogicalCpuList, ConfigError> {
    let cpus = match (typed, raw) {
        (Some(cpus), _) => cpus,
        (None, Some(cpus)) => cpus
            .parse::<LogicalCpuList>()
            .map_err(|expected| ConfigError::invalid(field, cpus, expected))?,
        (None, None) => LogicalCpuList::default(),
    };
    if !cpus.fits(cpu_capacity) {
        return Err(ConfigError::invalid(
            field,
            cpus,
            "logical CPUs below the configured CPU capacity",
        ));
    }
    Ok(cpus)
}

fn capture(field: &'static str) -> Result<Option<String>, ConfigError> {
    match env::var(field) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(source) => Err(ConfigError::Encoding { field, source }),
    }
}

fn choose<T: Copy>(
    typed: Option<T>,
    raw: Option<&str>,
    default: T,
    field: &'static str,
    parse: fn(&str) -> Result<T, ParseIntError>,
) -> Result<T, ConfigError> {
    if let Some(value) = typed {
        return Ok(value);
    }
    match raw {
        None => Ok(default),
        Some(value) => parse(value).map_err(|source| ConfigError::Number {
            field,
            value: value.into(),
            source,
        }),
    }
}

fn parse_usize(value: &str) -> Result<usize, ParseIntError> {
    let value = value.replace('_', "");
    if let Some(hex) = value.strip_prefix("0x") {
        usize::from_str_radix(hex, 16)
    } else {
        value.parse()
    }
}

fn parse_u64(value: &str) -> Result<u64, ParseIntError> {
    let value = value.replace('_', "");
    if let Some(hex) = value.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        value.parse()
    }
}

fn checked_tick_interval_nanos(milliseconds: u64) -> Result<u64, ConfigError> {
    milliseconds
        .checked_mul(NANOS_PER_MILLISECOND)
        .filter(|&nanoseconds| nanoseconds != 0 && nanoseconds <= i64::MAX as u64)
        .ok_or_else(|| {
            ConfigError::invalid(
                "runtime.scheduler_tick_ms",
                milliseconds,
                "a nonzero interval whose nanoseconds fit in i64",
            )
        })
}

fn validate_stack(size: usize) -> Result<(), ConfigError> {
    let invalid = || {
        ConfigError::invalid(
            "runtime.task_stack_size",
            size,
            "a nonzero 16-byte-aligned size with a representable rounded allocation and \
             guard-page sum",
        )
    };
    if size == 0 || !size.is_multiple_of(16) {
        return Err(invalid());
    }
    let rounded = size.checked_add(PAGE_SIZE - 1).ok_or_else(invalid)? & !(PAGE_SIZE - 1);
    rounded.checked_add(PAGE_SIZE).ok_or_else(invalid)?;
    Layout::from_size_align(rounded, PAGE_SIZE).map_err(|source| ConfigError::StackLayout {
        field: "runtime.task_stack_size",
        value: size,
        source,
    })?;
    Ok(())
}
