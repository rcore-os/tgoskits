use core::{
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_cpu::registers;
use cpu_local::{
    CPU_AREA_CPU_INDEX_OFFSET, CPU_AREA_CURRENT_CONTEXT_OFFSET, CPU_AREA_PREEMPTION_STATE_OFFSET,
    CPU_AREA_SELF_BASE_OFFSET,
};

use super::{CpuLocalRegisterError, CurrentContextSource};

pub(super) const CURRENT_SOURCE: CurrentContextSource = CurrentContextSource::CpuSelectedAnchor;

pub(super) fn validate_environment() -> Result<(), CpuLocalRegisterError> {
    Ok(())
}

pub(super) unsafe fn install_cpu_base(area_base: usize, _boot_context: usize) {
    // SAFETY: the caller owns installation of this permanent CPU area.
    unsafe { registers::write_gs_base(area_base) };
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
    // SAFETY: installation retains the CPU area's initialized self pointer.
    Ok(unsafe { registers::read_gs_usize::<CPU_AREA_SELF_BASE_OFFSET>() })
}

pub(super) unsafe fn read_cpu_index() -> u32 {
    // SAFETY: GS selects the installed CPU area and the caller retains its pin.
    unsafe { registers::read_gs_u32::<CPU_AREA_CPU_INDEX_OFFSET>() }
}

pub(super) unsafe fn read_current_context() -> usize {
    // SAFETY: the installed GS area retains its current-context publication.
    unsafe { registers::read_gs_usize::<CPU_AREA_CURRENT_CONTEXT_OFFSET>() }
}

pub(super) unsafe fn write_current_context(value: usize) {
    // SAFETY: the caller owns the offline or final IRQ-masked switch; the
    // GS-selected area contains an initialized AtomicUsize at this offset.
    let area_base = unsafe { registers::read_gs_usize::<CPU_AREA_SELF_BASE_OFFSET>() };
    let slot = core::ptr::with_exposed_provenance::<AtomicUsize>(
        area_base + CPU_AREA_CURRENT_CONTEXT_OFFSET,
    );
    unsafe { &*slot }.store(value, Ordering::Release);
}

struct GsPreemption;

// SAFETY: GS is bound to the current processor's runtime area. Every update
// uses one processor-local instruction and no other processor owns the word.
ax_plat::arch::local::cpu_owned_preemption::impl_trait! {
    unsafe impl CpuOwnedPreemption for GsPreemption {
        unsafe fn enter_preemption() {
            unsafe { registers::increment_gs_u32::<CPU_AREA_PREEMPTION_STATE_OFFSET>() };
        }

        unsafe fn read_preemption_state() -> u32 {
            unsafe { registers::read_gs_u32::<CPU_AREA_PREEMPTION_STATE_OFFSET>() }
        }

        unsafe fn current_preemption_word() -> NonNull<u32> {
            let area_base = unsafe { registers::read_gs_usize::<CPU_AREA_SELF_BASE_OFFSET>() };
            let state = area_base.checked_add(CPU_AREA_PREEMPTION_STATE_OFFSET)
                .expect("CPU-local preemption word address overflow");
            NonNull::new(core::ptr::with_exposed_provenance_mut(state))
                .expect("CPU-local preemption word must be installed")
        }

        unsafe fn compare_exchange_preemption_state(current: u32, next: u32) -> bool {
            let observed = unsafe {
                registers::compare_exchange_gs_u32::<CPU_AREA_PREEMPTION_STATE_OFFSET>(current, next)
            };
            observed == current
        }

        unsafe fn decrement_preemption_state() {
            unsafe { registers::decrement_gs_u32::<CPU_AREA_PREEMPTION_STATE_OFFSET>() };
        }
    }
}
