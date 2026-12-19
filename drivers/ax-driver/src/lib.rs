//! rdrive + rdif host driver registration collection.

#![no_std]
#![feature(used_with_arg)]

extern crate alloc;

pub use rdrive::{DriverGeneric, IrqId, KError, PlatformDevice, ProbeError, probe, register};
#[doc(hidden)]
pub use rdrive_macros::__mod_maker;

/// Generates an `ax-driver` registration static in the `.driver.register`
/// section.
///
/// The macro accepts the fields of rdrive's `DriverRegister` as `name: value`
/// pairs. It creates a uniquely named module containing a static `DRIVER`
/// value that rdrive discovers during system bring-up.
#[macro_export]
macro_rules! model_register {
    (
        $($i:ident : $t:expr),+,
    ) => {
        $crate::__mod_maker! {
            /// Auto-generated driver registration module.
            pub mod some {
                #[allow(unused_imports)]
                use super::*;
                use $crate::register::*;

                /// Static instance of driver registration information.
                ///
                /// This static variable is placed in the `.driver.register` linker section
                /// so that the driver manager can automatically discover and load it during
                /// system startup.
                #[unsafe(link_section = ".driver.register")]
                #[unsafe(no_mangle)]
                #[used(linker)]
                pub static DRIVER: DriverRegister = DriverRegister {
                    $($i : $t),+
                };
            }
        }
    };
}

model_register!(
    name: "ax-driver macro placeholder",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[],
);

/// Whether a native CPU frequency driver is built in, even if probing fails.
pub const HAS_CPUFREQ_DRIVER: bool = cfg!(feature = "rk3588-cpufreq");

mod binding_info;
mod binding_resolver;
#[cfg(any(feature = "cv181x-sdhci", feature = "aic8800-wifi"))]
mod cv181x;
/// Host driver discovery and binding error types.
pub mod error;
mod irq_binding;
/// Physical MMIO mapping helpers used by host drivers.
pub mod mmio;
#[cfg(any(
    feature = "block",
    feature = "display",
    feature = "audio",
    feature = "input",
    feature = "net",
    feature = "usb",
    feature = "vsock"
))]
mod registration;
#[cfg(any(
    feature = "aic8800-wifi",
    feature = "cv181x-sdhci",
    feature = "k230-sdhci",
    feature = "rockchip-sdhci"
))]
mod sdhci_runtime;

#[cfg(feature = "audio")]
pub mod audio;
#[cfg(feature = "block")]
pub mod block;
#[cfg(feature = "display")]
/// Display controller discovery and transport registration.
pub mod display;
#[cfg(feature = "input")]
/// Input device discovery and transport registration.
pub mod input;
#[cfg(feature = "net")]
/// Network controller discovery and transport registration.
pub mod net;
#[cfg(feature = "vsock")]
/// Virtio socket device discovery and transport registration.
pub mod vsock;

#[cfg(feature = "jpeg")]
pub mod jpeg;
#[cfg(feature = "pci")]
/// PCI endpoint discovery, ECAM registration, and interrupt binding.
pub mod pci;
#[cfg(feature = "pwm")]
/// PWM controller discovery and registration.
pub mod pwm;
#[cfg(feature = "rga")]
/// Rockchip RGA device discovery and registration.
pub mod rga;
#[cfg(feature = "rknpu")]
/// Rockchip NPU device discovery and request submission.
pub mod rknpu;
#[cfg(feature = "serial")]
/// Serial controller discovery and port registration.
pub mod serial;
#[cfg(any(
    feature = "rockchip-soc",
    feature = "rockchip-pm",
    feature = "starfive-soc"
))]
/// SoC-specific platform helpers for Rockchip and StarFive integrations.
pub mod soc;
#[cfg(feature = "rtc")]
/// Real-time clock discovery and registration.
pub mod time;
#[cfg(feature = "usb")]
/// USB host controller discovery, registration, and IRQ handling.
pub mod usb;
#[cfg(virtio_dev)]
/// Virtio MMIO transport discovery and device registration.
pub mod virtio;

#[cfg(feature = "pci")]
pub use binding_info::PciIrqRequirement;
pub use binding_info::{BindingInfo, BindingIrq, BindingIrqBinding, BindingIrqSource, FdtIrqSpec};
#[cfg(feature = "pci")]
pub use binding_resolver::binding_info_from_pci;
pub use binding_resolver::{
    binding_info_from_acpi, binding_info_from_acpi_route, binding_info_from_fdt,
    binding_irq_from_named_fdt_interrupt,
};
pub use error::{Error, Result};
pub use irq_binding::IrqBindingLease;

/// Resolves a portable device's DMA metadata to the ArceOS-owned backend.
///
/// Block runtimes must retain the bound backend when they allocate I/O
/// buffers; rebuilding a direct capability from translated metadata would
/// hand a physical address to an IOMMU-managed PCI device.
pub fn dma_device_for_info(
    info: dma_api::DmaDeviceInfo,
) -> core::result::Result<dma_api::DeviceDma, dma_api::DmaError> {
    match info.domain() {
        dma_api::DmaDomainId::Direct => Ok(axklib::dma::device(info)),
        dma_api::DmaDomainId::Translated(_) => {
            #[cfg(feature = "arm-smmu-v3")]
            {
                pci::dma_for_info(info)
            }
            #[cfg(not(feature = "arm-smmu-v3"))]
            {
                Err(dma_api::DmaError::DomainMismatch {
                    requested: info.domain(),
                    backend: dma_api::DmaDomainId::Direct,
                })
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_support;
