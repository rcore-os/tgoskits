//! AxVM-owned per-CPU virtualization state.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use ax_std::os::arceos::{guard::PreemptIrqSaveGuard, percpu as ax_percpu};
use axvm_types::VmArchPerCpuOps;

use crate::{
    AxVMPerCpu, AxVmResult,
    host::{HostCpu, default_host},
};

#[ax_percpu::def_percpu]
static mut AXVM_PER_CPU: AxVMPerCpu = AxVMPerCpu::empty();

pub(crate) static CPUS: axvm_execution::CpuSet = axvm_execution::CpuSet::new();
const MAX_TRACKED_CPUS: usize = usize::BITS as usize;
static CPU_MAX_GPT_LEVELS: [AtomicUsize; MAX_TRACKED_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_TRACKED_CPUS];
static CPU_GPA_BITS: [AtomicUsize; MAX_TRACKED_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_TRACKED_CPUS];
static CPU_TIMER_FREQUENCY_HZ: [AtomicU64; MAX_TRACKED_CPUS] =
    [const { AtomicU64::new(0) }; MAX_TRACKED_CPUS];
#[cfg(target_arch = "riscv64")]
static CPU_IMSIC_BANKS: [AtomicUsize; MAX_TRACKED_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_TRACKED_CPUS];

#[cfg(target_arch = "riscv64")]
pub(crate) fn cpu_imsic_banks(cpu_id: usize) -> Option<usize> {
    cpu_enabled(cpu_id)?;
    CPU_IMSIC_BANKS
        .get(cpu_id)
        .map(|banks| banks.load(Ordering::Acquire))
}

#[cfg(target_arch = "riscv64")]
static CPU_VECTOR_REGISTER_BYTES: [AtomicUsize; MAX_TRACKED_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_TRACKED_CPUS];

#[cfg(target_arch = "riscv64")]
pub(crate) fn cpu_vector_register_bytes(cpu_id: usize) -> Option<usize> {
    cpu_enabled(cpu_id)?;
    CPU_VECTOR_REGISTER_BYTES
        .get(cpu_id)
        .map(|bytes| bytes.load(Ordering::Acquire))
}

pub(crate) fn reset_enabled_cpu_mask() {
    CPUS.reset();
}

pub(crate) fn enabled_cpu_mask() -> usize {
    CPUS.mask()
}

/// Selects one value from the immutable capability snapshot published by a
/// target physical CPU.
pub(crate) fn select_cpu_virtualization_capability<R>(
    cpu_id: usize,
    select: impl FnOnce(usize, usize, Option<u64>) -> R,
) -> Option<R> {
    cpu_enabled(cpu_id)?;
    let page_table_levels = CPU_MAX_GPT_LEVELS
        .get(cpu_id)
        .map(|levels| levels.load(Ordering::Acquire))
        .filter(|levels| *levels != 0)?;
    let guest_phys_addr_bits = CPU_GPA_BITS
        .get(cpu_id)
        .map(|bits| bits.load(Ordering::Acquire))
        .filter(|bits| *bits != 0)?;
    let timer_frequency_hz = CPU_TIMER_FREQUENCY_HZ
        .get(cpu_id)
        .map(|frequency| frequency.load(Ordering::Acquire))
        .filter(|frequency| *frequency != 0);
    Some(select(
        page_table_levels,
        guest_phys_addr_bits,
        timer_frequency_hz,
    ))
}

// AxVisor keeps the static slot enabled until machine shutdown. Construction,
// enable and capability publication must observe one pinned physical CPU.
pub(crate) fn enable_current_cpu() -> AxVmResult {
    with_current_percpu_mut(|percpu| {
        let cpu_id = default_host().this_cpu_id();
        percpu.init(cpu_id).map_err(|error| {
            crate::vcpu::map_vcpu_backend_error("initialize per-CPU virtualization", error)
        })?;
        percpu
            .enable(cpu_id, &CPUS, |arch| record_capabilities(cpu_id, arch))
            .map_err(|error| {
                crate::vcpu::map_vcpu_backend_error("enable hardware virtualization", error)
            })
    })
}

fn record_capabilities(cpu_id: usize, arch: &crate::arch::current::ArchPerCpu) {
    #[cfg(target_arch = "riscv64")]
    if let Some(bytes) = CPU_VECTOR_REGISTER_BYTES.get(cpu_id) {
        CPU_IMSIC_BANKS[cpu_id].store(arch.imsic_banks(), Ordering::Release);
        bytes.store(
            ax_cpu::capability::vector_register_bytes().unwrap_or(0),
            Ordering::Release,
        );
    }
    if let Some(levels) = CPU_MAX_GPT_LEVELS.get(cpu_id) {
        levels.store(arch.max_guest_page_table_levels(), Ordering::Release);
    }
    if let Some(bits) = CPU_GPA_BITS.get(cpu_id) {
        bits.store(arch.guest_phys_addr_bits(), Ordering::Release);
    }
    if let Some(frequency) = arch.timer_frequency_hz()
        && let Some(recorded) = CPU_TIMER_FREQUENCY_HZ.get(cpu_id)
    {
        recorded.store(frequency, Ordering::Release);
    }
}

fn cpu_enabled(cpu_id: usize) -> Option<()> {
    CPUS.enabled(cpu_id).then_some(())
}

fn with_current_percpu_mut<R>(operation: impl FnOnce(&mut AxVMPerCpu) -> R) -> R {
    let _guard = PreemptIrqSaveGuard::new();
    // SAFETY: initialization and hardware enable are serialized once per CPU;
    // the guard excludes migration, IRQ/re-entry, and conflicting access.
    unsafe {
        ax_std::os::arceos::percpu::with_cpu_pin(|pin| {
            ax_std::os::arceos::percpu::with_exclusive_cpu(pin, |exclusive| {
                AXVM_PER_CPU.with_current_mut(exclusive, operation)
            })
        })
    }
    .expect("AxVM per-CPU state requires an installed CPU area")
}
