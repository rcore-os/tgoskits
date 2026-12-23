//! Lazy per-host-CPU hardware virtualization initialization (`SVM` / `VMX`)
//! and per-host-CPU active guest VMCB residency tracking.

use core::{
    arch::x86_64::__cpuid,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use ax_cpu::virtualization::{Backend, PerCpu, XstateLayout, authorize_vmx};
use ax_std::os::arceos::sync::RawSpinLock;

use super::control_mem::KvmControlPages;
use crate::{StarryError, StarryResult};

const MAX_HOST_CPUS: usize = 64;
const CPUID_SVM_FEATURES: u32 = 0x8000_000a;

static LAST_VCPU_UID_ON_CPU: [AtomicU64; MAX_HOST_CPUS] =
    [const { AtomicU64::new(0) }; MAX_HOST_CPUS];
static CACHED_MAX_GUEST_ASID: AtomicU32 = AtomicU32::new(0);

/// Records `vcpu_uid` as the most recent guest VMCB executed on `cpu_id` and
/// returns the previous resident `vcpu_uid` (or `0` if none).
///
/// Must be called on `cpu_id` with local interrupts masked right before `VMRUN`.
pub(crate) fn swap_current_cpu_vcpu_uid(cpu_id: usize, vcpu_uid: u64) -> u64 {
    LAST_VCPU_UID_ON_CPU
        .get(cpu_id)
        .map_or(0, |slot| slot.swap(vcpu_uid, Ordering::AcqRel))
}

/// Returns the maximum usable AMD SVM guest ASID (`1..=max_guest_asid`),
/// reserving ASID `0` for the host as required by AMD APM Vol. 2 §15.16.
pub(crate) fn max_guest_asid() -> u32 {
    let cached = CACHED_MAX_GUEST_ASID.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    let nasids = __cpuid(CPUID_SVM_FEATURES).ebx;
    let max_guest = nasids.saturating_sub(1).max(1);
    CACHED_MAX_GUEST_ASID.store(max_guest, Ordering::Release);
    max_guest
}

struct EnabledHostCpu {
    percpu: PerCpu<KvmControlPages>,
    xstate_layout: XstateLayout,
}

struct HostCpuVirtSlot {
    owner: Option<EnabledHostCpu>,
}

// SAFETY: Each slot `PER_CPU_VIRT[cpu_id]` is accessed and mutated exclusively while
// executing on that exact `cpu_id` with local interrupts masked (`lock_irqsave()`),
// upholding `PerCpu::enable`'s CPU-pinning invariant.
unsafe impl Send for HostCpuVirtSlot {}

static PER_CPU_VIRT: [RawSpinLock<HostCpuVirtSlot>; MAX_HOST_CPUS] =
    [const { RawSpinLock::new(HostCpuVirtSlot { owner: None }) }; MAX_HOST_CPUS];

/// Ensures hardware virtualization (`EFER.SVME` + `VM_HSAVE_PA` on AMD, or `VMXON`
/// on Intel) is active on the current physical CPU and passes the active [`PerCpu`]
/// witness and cached [`XstateLayout`] to `f` while local IRQs remain masked.
pub(crate) fn with_current_cpu_enabled<R>(
    f: impl FnOnce(usize, &PerCpu<KvmControlPages>, &XstateLayout) -> StarryResult<R>,
) -> StarryResult<R> {
    let cpu_id = ax_runtime::hal::percpu::this_cpu_id();
    let slot_lock = PER_CPU_VIRT
        .get(cpu_id)
        .ok_or(StarryError::OperationNotSupported)?;
    let mut guard = slot_lock.lock_irqsave();
    if let Some(existing) = guard.owner.as_ref()
        && existing.percpu.is_enabled()
    {
        return f(cpu_id, &existing.percpu, &existing.xstate_layout);
    }

    let backend = Backend::detect().ok_or(StarryError::NoSuchDevice)?;
    if backend == Backend::Vmx {
        // SAFETY: Ring-0 execution on the target VMX CPU with IRQs masked by `lock_irqsave()`.
        unsafe {
            authorize_vmx().map_err(|_| StarryError::OperationNotSupported)?;
        }
    }

    let pages = KvmControlPages::alloc(1)?;
    let mut percpu = PerCpu::new(pages).map_err(|_| StarryError::OperationNotSupported)?;
    // SAFETY: `guard` holds the per-CPU IRQ-masked spinlock for `cpu_id`, guaranteeing
    // exclusive ownership of this CPU's virtualization state and preventing migration.
    let xstate_layout = unsafe {
        percpu.enable().map_err(|_| StarryError::InvalidInput)?;
        XstateLayout::current()
    };
    guard.owner = Some(EnabledHostCpu {
        percpu,
        xstate_layout,
    });
    let active = guard.owner.as_ref().expect("initialized percpu slot");
    f(cpu_id, &active.percpu, &active.xstate_layout)
}
