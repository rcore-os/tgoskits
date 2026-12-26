use alloc::{boxed::Box, vec::Vec};

use ax_cpu::virtualization::{Backend, PerCpu, authorize_vmx};
use ax_lazyinit::LazyInit;
use ax_memory_addr::PAGE_SIZE_4K;
use ax_runtime::hal::{cpu_num, percpu::this_cpu_id};

use super::mem::KernelControlPage;
use crate::{
    StarryError, StarryResult,
    sync::{Mutex, RawSpinLock},
};

struct PerCpuVmxSlot {
    vmxon_region: Option<KernelControlPage>,
    percpu: Option<PerCpu<KernelControlPage>>,
}

// SAFETY: Each slot is only accessed by its owning physical CPU while preemption
// and IRQs are disabled under `RawSpinLock::lock_irqsave`.
unsafe impl Send for PerCpuVmxSlot {}

static VMX_INIT_LOCK: Mutex<()> = Mutex::new(());
static VMX_SLOTS: LazyInit<Box<[RawSpinLock<PerCpuVmxSlot>]>> = LazyInit::new();

pub(crate) fn is_vmx_supported() -> bool {
    Backend::detect() == Some(Backend::Vmx)
}

/// Pre-allocates one VMXON page per CPU outside IRQ-disabled sections.
pub(super) fn init_vmx_percpu() -> StarryResult<()> {
    if !is_vmx_supported() {
        return Err(StarryError::OperationNotSupported);
    }
    if VMX_SLOTS.is_inited() {
        return Ok(());
    }
    let _init_guard = VMX_INIT_LOCK.lock();
    if VMX_SLOTS.is_inited() {
        return Ok(());
    }
    let cpus = cpu_num().max(1);
    let mut slots = Vec::with_capacity(cpus);
    for _ in 0..cpus {
        let region = KernelControlPage::alloc(PAGE_SIZE_4K)?;
        slots.push(RawSpinLock::new(PerCpuVmxSlot {
            vmxon_region: Some(region),
            percpu: None,
        }));
    }
    VMX_SLOTS.init_once(slots.into_boxed_slice());
    Ok(())
}

/// Ensures VMX root operation (`VMXON`) is active on the current physical CPU.
///
/// # Safety
/// Caller must hold a `PreemptIrqSaveGuard` keeping execution pinned to this CPU.
pub(super) unsafe fn ensure_vmx_enabled_on_current_cpu() -> StarryResult<()> {
    if !is_vmx_supported() {
        return Err(StarryError::OperationNotSupported);
    }
    let slots = VMX_SLOTS.get().ok_or(StarryError::BadState)?;
    let cpu_id = this_cpu_id();
    let slot_lock = slots.get(cpu_id).ok_or(StarryError::BadState)?;
    let mut slot = slot_lock.lock_irqsave();
    if slot.percpu.as_ref().is_some_and(PerCpu::is_enabled) {
        return Ok(());
    }
    // SAFETY: Caller has preemption & IRQs disabled on this physical CPU.
    unsafe { authorize_vmx() }.map_err(|_| StarryError::OperationNotSupported)?;
    let region = slot.vmxon_region.take().ok_or(StarryError::BadState)?;
    let mut percpu = PerCpu::new(region).map_err(|_| StarryError::OperationNotSupported)?;
    // SAFETY: Caller has preemption & IRQs disabled on this physical CPU.
    unsafe { percpu.enable() }.map_err(|_| StarryError::OperationNotSupported)?;
    slot.percpu = Some(percpu);
    Ok(())
}
