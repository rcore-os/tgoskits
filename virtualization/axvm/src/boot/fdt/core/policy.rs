//! Static target policies consumed by common guest FDT operations.

use std::vec::Vec;

use axdevice_base::InterruptTriggerMode;
use axvmconfig::GuestConfig;

use crate::AxVmResult;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub type RuntimeFdtPatch = fn(&[u8], &crate::AxVM, &GuestConfig) -> AxVmResult<Vec<u8>>;
pub type ProvidedFdtPatch = fn(&[u8], Option<&[u8]>, &GuestConfig) -> AxVmResult<Vec<u8>>;

/// Interrupt source and trigger semantics decoded from one firmware specifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedInterrupt {
    /// Architecture-local interrupt source number.
    pub source: u32,
    /// Trigger mode declared by firmware.
    pub trigger: InterruptTriggerMode,
    /// Full physical-controller trigger, when required by the architecture.
    pub controller_trigger: Option<crate::config::ControllerIrqTrigger>,
}

/// Architecture operations required by common guest FDT processing.
#[derive(Clone, Copy)]
pub struct GuestFdtPolicy {
    /// Require host firmware to authorize guest MMIO and physical IRQ routes.
    pub require_host_resources: bool,
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    pub patch_runtime: RuntimeFdtPatch,
    pub patch_provided: ProvidedFdtPatch,
    pub decode_interrupt: fn(&fdt_edit::Node, &[u32]) -> AxVmResult<Option<DecodedInterrupt>>,
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    pub resolve_cpu_index: fn(usize) -> Option<usize>,
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    pub host_cpu_count: fn() -> usize,
    pub guest_cpu_execution_property: fn(&str) -> bool,
}

impl GuestFdtPolicy {
    /// A virtual interrupt controller can hide the physical trigger and domain.
    /// Require independent host evidence before granting any such route.
    pub(super) fn mapping_authority<'a>(
        self,
        host: Option<&'a fdt_edit::Fdt>,
        routes: &[crate::config::PassthroughInterrupt],
    ) -> AxVmResult<Option<&'a fdt_edit::Fdt>> {
        if !self.require_host_resources {
            return Ok(None);
        }
        if host.is_none() && !routes.is_empty() {
            return Err(crate::AxVmError::invalid_config(
                "physical interrupt passthrough requires the host DTB",
            ));
        }
        Ok(host)
    }
}
