use core::{num::NonZeroUsize, ptr::NonNull};

use ax_plat::arch::local::{CpuLocalRegisterError, CurrentContextSource, cpu_local_registers};
#[cfg(kernel_tls)]
use ax_plat::arch::{KernelTlsBase, local::kernel_tls_registers};

use crate::{CpuAreaRef, CpuLocalError};

pub(super) fn current_context_source() -> CurrentContextSource {
    cpu_local_registers::current_context_source()
}

pub(super) unsafe fn install_cpu_base(
    area_base: usize,
    boot_context: usize,
) -> Result<(), CpuLocalError> {
    let area_base =
        NonZeroUsize::new(area_base).ok_or(CpuLocalError::InvalidAreaBase { base: area_base })?;
    let context = NonNull::new(core::ptr::with_exposed_provenance_mut(boot_context))
        .ok_or(CpuLocalError::CurrentContextMismatch)?;
    // SAFETY: the caller supplies the validated area and owns the offline CPU.
    unsafe { cpu_local_registers::install_cpu_base(area_base, context) }.map_err(register_error)
}

pub(super) unsafe fn read_cpu_base() -> Result<usize, CpuLocalError> {
    // SAFETY: the caller is executing on an initialized runtime CPU.
    unsafe { cpu_local_registers::read_cpu_base() }.map_err(register_error)
}

pub(super) unsafe fn read_cpu_index() -> Option<u32> {
    // SAFETY: the caller pins the installed CPU area.
    unsafe { cpu_local_registers::read_cpu_index() }
}

pub(super) unsafe fn read_current_context(_area_base: usize) -> usize {
    // SAFETY: the caller keeps the selected execution context alive.
    unsafe { cpu_local_registers::read_current_context() }
}

pub(super) unsafe fn read_anchor_current(area: CpuAreaRef) -> usize {
    area.runtime_anchor().current_context_raw()
}

pub(super) unsafe fn write_current_context(value: usize) {
    let context = NonNull::new(core::ptr::with_exposed_provenance_mut(value))
        .unwrap_or_else(|| super::fatal_register_invariant());
    // SAFETY: the caller owns the register-backed bootstrap boundary and
    // keeps the published context pinned for its entire use.
    unsafe { cpu_local_registers::write_current_context(context) };
}

#[cfg(kernel_tls)]
pub(super) unsafe fn read_kernel_tls() -> usize {
    kernel_tls_registers::read_kernel_tls().as_usize()
}

#[cfg(kernel_tls)]
pub(super) unsafe fn write_kernel_tls(value: usize) {
    // SAFETY: the caller owns the bootstrap or final switch boundary.
    unsafe { kernel_tls_registers::write_kernel_tls(KernelTlsBase::new(value)) };
}

fn register_error(error: CpuLocalRegisterError) -> CpuLocalError {
    match error {
        CpuLocalRegisterError::UnsupportedHostLevel { level } => {
            CpuLocalError::UnsupportedHostLevel { level }
        }
        CpuLocalRegisterError::CurrentContextMismatch => CpuLocalError::CurrentContextMismatch,
    }
}
