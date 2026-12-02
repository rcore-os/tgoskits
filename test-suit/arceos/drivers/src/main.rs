#![no_std]
#![no_main]
extern crate ax_std as std;
#[cfg(driver_case = "acpica-interpreter")]
mod acpica;
#[cfg(any(
    driver_case = "intel-hda",
    driver_case = "hda-duplex",
    driver_case = "virtio-snd",
    driver_case = "virtio-snd-aarch64",
))]
mod audio;
#[cfg(any(driver_case = "intel-hda", driver_case = "hda-duplex"))]
mod intel_hda;
#[cfg(any(driver_case = "virtio-snd", driver_case = "virtio-snd-aarch64"))]
mod virtio_snd;

// The selected calls come from the same declaration used by host planning.
include!(concat!(env!("OUT_DIR"), "/selected_drivers.rs"));

#[unsafe(no_mangle)]
fn main() {
    run_selected_batch();
    std::process::exit(0);
}
