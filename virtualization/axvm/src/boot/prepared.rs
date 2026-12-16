//! Typed guest boot preparation shared by monitor integrations.

use std::format;

use axvmconfig::{GuestConfig, GuestType};

use super::{BootImageProvider, fdt::GuestDtbImage, images::ImageLoaderCore};
use crate::{AxVM, AxVmResult, PreparedMemoryLayout, ax_err, config::AxVMConfig};

/// Architecture-prepared VM configuration and optional guest DTB.
#[derive(Debug, Clone)]
pub struct PreparedGuestBoot {
    config: GuestConfig,
    guest_dtb: Option<GuestDtbImage>,
    initial_ramdisk_len: Option<usize>,
}

impl PreparedGuestBoot {
    /// Returns the architecture-enriched VM configuration.
    pub const fn config(&self) -> &GuestConfig {
        &self.config
    }

    pub(crate) fn initial_ramdisk_len(&self) -> Option<usize> {
        self.initial_ramdisk_len
    }

    /// Loads all configured guest images into prepared VM memory.
    ///
    /// # Errors
    ///
    /// Returns an error when an image source is unavailable, an image layout is
    /// invalid, or guest memory cannot hold the configured image.
    pub(crate) fn load_images(
        self,
        memory: &PreparedMemoryLayout,
        vm: &mut AxVM,
        provider: &dyn BootImageProvider,
    ) -> AxVmResult {
        let mut loader = ImageLoaderCore::new(memory, self.config, vm, provider, self.guest_dtb);
        loader.load()
    }
}

/// Applies architecture boot preparation and returns a typed load request.
///
/// # Errors
///
/// Returns an error when the kernel image is empty or unavailable, firmware
/// requirements are unsupported, or guest boot metadata cannot be validated.
pub fn prepare_guest_boot(
    vm_config: &mut AxVMConfig,
    mut config: GuestConfig,
    provider: &dyn BootImageProvider,
) -> AxVmResult<PreparedGuestBoot> {
    let guest_owns_cpu_dvfs = config.base.cpu_dvfs.is_guest();
    if guest_owns_cpu_dvfs
        && (config.base.guest_type != GuestType::Passthrough
            || config.kernel.dtb_path.is_some()
            || config.base.phys_cpu_sets.is_some()
            || config.base.phys_cpu_ids.is_none())
    {
        return ax_err!(
            InvalidInput,
            "cpu_dvfs = guest requires a passthrough guest, a host-derived DTB and native \
             phys_cpu_ids without phys_cpu_sets"
        );
    }
    validate_kernel_image(&config, provider)?;
    let guest_dtb = crate::arch::current::prepare_guest_boot(vm_config, &mut config, provider)?;
    if guest_owns_cpu_dvfs && guest_dtb.is_none() {
        return ax_err!(Unsupported, "guest CPU DVFS requires a host-derived DTB");
    }
    let initial_ramdisk_len = vm_config
        .image_config
        .ramdisk
        .as_ref()
        .and_then(|ramdisk| ramdisk.size);
    Ok(PreparedGuestBoot {
        config,
        guest_dtb,
        initial_ramdisk_len,
    })
}

fn validate_kernel_image(config: &GuestConfig, provider: &dyn BootImageProvider) -> AxVmResult {
    let kernel_size = provider.file_size(&config.kernel.kernel_path)?;
    if kernel_size == 0 {
        return ax_err!(
            InvalidData,
            format!(
                "VM[{}] kernel image is empty: {}",
                config.base.id, config.kernel.kernel_path
            )
        );
    }
    Ok(())
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::config::AxVMConfigParams;

    struct ImageProvider(&'static [u8]);
    impl BootImageProvider for ImageProvider {
        fn read_file(&self, _path: &str) -> AxVmResult<std::vec::Vec<u8>> {
            Ok(self.0.to_vec())
        }
    }

    #[test]
    fn boot_preparation_rejects_empty_kernel_files() {
        let mut config = GuestConfig::default();
        config.kernel.kernel_path = "guest-kernel.bin".into();
        let mut vm_config = AxVMConfig::new(AxVMConfigParams::default());
        let error = prepare_guest_boot(&mut vm_config, config.clone(), &ImageProvider(&[]))
            .expect_err("an empty kernel must not reach architecture boot preparation");
        assert!(
            error
                .to_string()
                .contains("kernel image is empty: guest-kernel.bin")
        );
        prepare_guest_boot(&mut vm_config, config, &ImageProvider(&[1]))
            .expect("nonempty kernels remain eligible for architecture boot preparation");
    }
}
