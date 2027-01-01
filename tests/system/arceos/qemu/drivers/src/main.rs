#![no_std]
#![no_main]
extern crate ax_std as std;
#[cfg(driver_case = "acpica-interpreter")]
mod acpica;
#[cfg(driver_case = "aplic")]
mod aplic;
#[cfg(any(
    driver_case = "intel-hda",
    driver_case = "hda-duplex",
    driver_case = "virtio-snd",
    driver_case = "virtio-snd-aarch64",
))]
mod audio;
#[cfg(any(driver_case = "intel-hda", driver_case = "hda-duplex"))]
mod intel_hda;
#[cfg(driver_case = "plic-ownership")]
mod plic;
#[cfg(any(driver_case = "virtio-snd", driver_case = "virtio-snd-aarch64"))]
mod virtio_snd;

// The selected calls come from the same declaration used by host planning.
include!(concat!(env!("OUT_DIR"), "/selected_drivers.rs"));

#[cfg(target_arch = "riscv64")]
mod guest;
#[cfg(target_arch = "riscv64")]
use ax_irq::riscv64_hv::ExternalClaimToken;

#[cfg(target_arch = "riscv64")]
struct Ingress;

#[cfg(target_arch = "riscv64")]
#[ax_plat::impl_extern_trait]
impl ax_irq::riscv64_hv::RiscvHvIrqSink for Ingress {
    fn publish_physical_external_claim(
        token: ExternalClaimToken,
    ) -> Result<(), ExternalClaimToken> {
        #[cfg(driver_batch = "riscv-aia")]
        return aplic::publish_physical_external_claim(token);
        #[cfg(driver_batch = "riscv-plic")]
        guest::accept(token)
    }
}

#[unsafe(no_mangle)]
fn main() {
    run_selected_batch();
    std::process::exit(0);
}

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start(boot: arceos::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run(main)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
