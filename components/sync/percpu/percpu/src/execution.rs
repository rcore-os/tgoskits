//! Access to the pinned execution context in a per-CPU area.
use core::{pin::Pin, ptr::NonNull};

pub use cpu_local::{
    ContextSwitchError, CpuLocalError, ExecutionContextHeader, PreemptionSnapshot,
    PreparedContextSwitch, PreviousContextBinding, current_context_unpinned,
    is_permanent_boot_context, preemption_snapshot,
};

use crate::{CpuAreaRef, CpuPin};

/// Returns the direct current CPU-area base under an explicit pin.
pub fn cpu_base(pin: &CpuPin<'_>) -> NonNull<u8> {
    // CpuPin construction already validated the non-null initialized area.
    unsafe { NonNull::new_unchecked(pin.area().base() as *mut u8) }
}

/// Returns the validated current CPU area.
pub const fn current_cpu_area(pin: &CpuPin<'_>) -> CpuAreaRef {
    pin.area()
}

/// Returns the pinned current execution-context header.
pub fn current_context(pin: &CpuPin<'_>) -> Result<NonNull<ExecutionContextHeader>, CpuLocalError> {
    cpu_local::current_context(pin)
}

/// Prepares a complete execution-context switch transaction.
///
/// # Safety
///
/// The caller must own the IRQ-disabled scheduler path and keep both task
/// allocations pinned through the raw switch and incoming tail.
pub unsafe fn prepare_context_switch<'switch>(
    pin: &'switch CpuPin<'_>,
    previous: Pin<&ExecutionContextHeader>,
    next: Pin<&ExecutionContextHeader>,
) -> Result<(PreparedContextSwitch<'switch>, PreviousContextBinding), ContextSwitchError> {
    unsafe { cpu_local::prepare_context_switch(pin, previous, next) }
}

/// Installs the scheduler bootstrap task on an offline CPU.
///
/// # Safety
///
/// The CPU must be offline and trap-free, and `header` must remain pinned.
pub unsafe fn install_bootstrap_context(
    pin: &CpuPin<'_>,
    header: Pin<&ExecutionContextHeader>,
) -> Result<(), ContextSwitchError> {
    unsafe { cpu_local::install_bootstrap_context(pin, header) }
}

/// Allocates and installs CPU zero for host-side scheduler tests.
#[cfg(feature = "host-test")]
pub fn initialize_host_test_cpu() {
    use core::num::NonZeroU32;

    let layout = ax_percpu::host_test::initialize(NonZeroU32::new(1).unwrap())
        .expect("host per-CPU layout must initialize");
    let cpu_index = ax_percpu::CpuIndex::try_from(0).expect("CPU zero must be representable");
    let area = layout
        .area(cpu_index)
        .expect("host CPU zero area must exist");
    let cpu_area = area.cpu_area().expect("host CPU zero prefix must be valid");

    // SAFETY: the scheduler test worker models one offline, non-migrating CPU
    // and the process-lifetime fixture is fully initialized.
    match unsafe { cpu_local::install_cpu_area(cpu_area) } {
        Ok(()) => {}
        Err(CpuLocalError::AreaNotInstalled) => unreachable!(),
        Err(error) => {
            // Repeated host initialization is accepted when this thread
            // already has the same area installed.
            let current = unsafe { cpu_local::with_cpu_pin(|pin| pin.area()) };
            assert_eq!(
                current,
                Ok(cpu_area),
                "invalid host CPU-local state: {error}"
            );
        }
    }
}
