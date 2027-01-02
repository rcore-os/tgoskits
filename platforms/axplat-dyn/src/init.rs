use ax_plat::init::InitIf;

/// Early CPU setup and post-paging platform initialization.
pub struct Initialization;

impl InitIf for Initialization {
    fn init_early(_cpu_id: usize, _arg: usize) {
        enable_cpu_hardware();
    }

    #[cfg(feature = "smp")]
    fn init_early_secondary(_cpu_id: usize) {
        enable_cpu_hardware();
    }

    fn init_later(_cpu_id: usize, _dtb: usize) {
        somehal::post_paging();
        #[cfg(all(target_arch = "riscv64", not(feature = "thead-mae")))]
        crate::sifive_ccache::init_from_fdt();
        // Publish the built-in direct DMA capability before the post-kernel
        // probes start: `rdrive` already holds the device tree here, and no
        // device can ask for DMA until probing begins.
        crate::drivers::install_builtin_direct_dma();
        crate::drivers::install_builtin_bus_dma();
        #[cfg(all(feature = "rtc", target_arch = "loongarch64"))]
        crate::generic_timer::try_init_epoch_offset_from_firmware();
    }
}

fn enable_cpu_hardware() {
    #[cfg(all(
        feature = "fp-simd",
        any(target_arch = "aarch64", target_arch = "loongarch64")
    ))]
    {
        ax_cpu::registers::enable_fp();
        #[cfg(target_arch = "loongarch64")]
        {
            ax_cpu::registers::enable_lsx();
            ax_cpu::registers::enable_lasx();
        }
        debug!("axplat-dyn: fp/simd enabled");
    }
    somehal::timer::enable();
}
