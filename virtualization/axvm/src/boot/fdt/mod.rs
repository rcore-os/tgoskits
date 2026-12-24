//! Architecture-neutral guest device-tree artifact.

use std::vec::Vec;

#[cfg(any(
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    test
))]
pub(crate) mod device;

#[cfg(test)]
pub(crate) mod core;
#[cfg(all(not(test), any(target_arch = "aarch64", target_arch = "riscv64")))]
pub(crate) mod core;

/// Guest DTB artifact produced or patched before AxVM owns it.
#[derive(Debug, Clone)]
pub struct GuestDtbImage {
    bytes: Vec<u8>,
}

impl GuestDtbImage {
    /// Wraps finalized guest DTB bytes.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// Returns the encoded guest DTB.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn guest_fdt_policy() -> core::GuestFdtPolicy {
    crate::arch::current::guest_fdt_policy()
}

#[cfg(all(test, not(any(target_arch = "aarch64", target_arch = "riscv64"))))]
fn guest_fdt_policy() -> core::GuestFdtPolicy {
    core::GuestFdtPolicy {
        require_host_resources: false,
        patch_provided: test_provided_patch,
        decode_interrupt: |_, specifier| {
            Ok(specifier
                .first()
                .copied()
                .map(|source| core::DecodedInterrupt {
                    source,
                    trigger: axdevice_base::InterruptTriggerMode::LevelTriggered,
                    controller_trigger: None,
                }))
        },
        guest_cpu_execution_property: core::tree::is_guest_cpu_execution_property,
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn host_fdt_bootarg() -> Option<usize> {
    crate::arch::current::host_fdt_bootarg()
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn host_phys_to_virt(paddr: ax_memory_addr::PhysAddr) -> ax_memory_addr::VirtAddr {
    crate::arch::current::host_phys_to_virt(paddr)
}

#[cfg(all(test, not(any(target_arch = "aarch64", target_arch = "riscv64"))))]
fn test_provided_patch(
    fdt: &[u8],
    _host_fdt: Option<&[u8]>,
    _config: &axvmconfig::GuestConfig,
) -> crate::AxVmResult<Vec<u8>> {
    Ok(fdt.to_vec())
}
