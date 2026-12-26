//! Guest boot image address planning.

use core::ops::Range;

use axvmconfig::VMKernelConfig;

pub(crate) use crate::config::GuestBootPolicy;
use crate::{
    AxVmError, AxVmResult, GuestPhysAddr,
    config::{AxVMConfig, VMBootProtocol},
};

const BIOS_RESERVED_SIZE: usize = 2 * 1024 * 1024;

/// Boot image placement facts derived from prepared VM memory.
pub(crate) struct BootImagePlan {
    main_memory_gpa: GuestPhysAddr,
    main_memory_identical: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RamdiskPlacement {
    gpa: GuestPhysAddr,
    required_region: Range<usize>,
}

impl RamdiskPlacement {
    pub(crate) fn validate_len(&self, len: usize) -> AxVmResult {
        let start = self.gpa.as_usize();
        if !self.required_region.contains(&start)
            || start
                .checked_add(len)
                .is_none_or(|end| end > self.required_region.end)
        {
            return Err(AxVmError::invalid_config(
                "relocated initramfs exceeds primary RAM",
            ));
        }
        Ok(())
    }
}

impl BootImagePlan {
    pub(crate) const fn new(main_memory_gpa: GuestPhysAddr, main_memory_identical: bool) -> Self {
        Self {
            main_memory_gpa,
            main_memory_identical,
        }
    }

    pub(crate) fn apply_to_config(
        &self,
        config: &mut AxVMConfig,
        source: &VMKernelConfig,
        known_ramdisk_len: Option<usize>,
    ) -> AxVmResult<Option<RamdiskPlacement>> {
        let Some(kernel_load_gpa) = self.adjusted_kernel_load_gpa(config)? else {
            return Ok(None);
        };
        let placement = self.ramdisk_placement(config, source, kernel_load_gpa)?;
        if let Some(placement) = &placement {
            placement.validate_len(known_ramdisk_len.unwrap_or(0))?;
        }
        config.relocate_kernel_image(kernel_load_gpa);
        if let Some(ramdisk) = config.image_config.ramdisk.as_mut() {
            if let Some(placement) = &placement {
                ramdisk.load_gpa = placement.gpa;
            }
            if source.ramdisk_path.is_some() {
                ramdisk.size = None;
            }
        }
        Ok(placement)
    }

    fn ramdisk_placement(
        &self,
        config: &AxVMConfig,
        source: &VMKernelConfig,
        kernel_load_gpa: GuestPhysAddr,
    ) -> AxVmResult<Option<RamdiskPlacement>> {
        let (Some(old_ramdisk), Some(_)) = (
            source.ramdisk_load_addr,
            config.image_config.ramdisk.as_ref(),
        ) else {
            return Ok(None);
        };
        let primary = config.memory_regions().first().ok_or_else(|| {
            AxVmError::invalid_config("initramfs relocation requires the configured primary RAM")
        })?;
        let primary_size = primary.size_bytes();
        let old_base = primary.fixed_gpa().map_or(0, |gpa| gpa.as_usize());
        let old_end = old_base.checked_add(primary_size).ok_or_else(|| {
            AxVmError::invalid_config("configured primary RAM exceeds the guest address width")
        })?;
        // A fixed region does not move with the primary identical allocation.
        if !(old_base..old_end).contains(&old_ramdisk) {
            return Ok(None);
        }

        let old_kernel = source.kernel_load_addr;
        let new_kernel = kernel_load_gpa.as_usize();
        let start = if let Some(offset) = old_ramdisk.checked_sub(old_kernel) {
            new_kernel.checked_add(offset)
        } else {
            new_kernel.checked_sub(old_kernel - old_ramdisk)
        }
        .ok_or_else(|| {
            AxVmError::invalid_config("initramfs relocation exceeds guest address width")
        })?;
        let base = self.main_memory_gpa.as_usize();
        let end = base.checked_add(primary_size).ok_or_else(|| {
            AxVmError::invalid_config("relocated primary RAM exceeds the guest address width")
        })?;
        let placement = RamdiskPlacement {
            gpa: start.into(),
            required_region: base..end,
        };
        Ok(Some(placement))
    }

    fn adjusted_kernel_load_gpa(&self, config: &AxVMConfig) -> AxVmResult<Option<GuestPhysAddr>> {
        let GuestBootPolicy::AdjustKernelForBootProtocol { protocol } = config.boot_policy() else {
            return Ok(None);
        };
        if protocol == VMBootProtocol::Uefi || !self.main_memory_identical {
            return Ok(None);
        }

        let base = self.main_memory_gpa.as_usize();
        let gpa = if protocol == VMBootProtocol::Multiboot
            && config.image_config().bios_load_gpa.is_some()
        {
            base.checked_add(BIOS_RESERVED_SIZE).ok_or_else(|| {
                AxVmError::invalid_config("relocated kernel exceeds the guest address width")
            })?
        } else {
            base
        };
        Ok(Some(gpa.into()))
    }
}

#[cfg(test)]
mod tests {
    use std::string::String;

    use super::*;
    use crate::config::{AxVCpuConfig, AxVMConfig, AxVMConfigParams, PhysCpuList, VMImageConfig};

    fn config_for_boot_policy(
        protocol: VMBootProtocol,
        bios_load_gpa: Option<usize>,
    ) -> AxVMConfig {
        AxVMConfig::new(AxVMConfigParams {
            id: 1,
            name: String::from("boot-policy-test"),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            cpu_config: AxVCpuConfig {
                bsp_entry: GuestPhysAddr::from(0x101000),
                ap_entry: GuestPhysAddr::from(0x102000),
            },
            image_config: VMImageConfig {
                kernel_load_gpa: GuestPhysAddr::from(0x100000),
                loaded_from_filesystem: false,
                bios_load_gpa: bios_load_gpa.map(GuestPhysAddr::from),
                dtb_load_gpa: None,
                ramdisk: None,
            },
            boot_policy: GuestBootPolicy::AdjustKernelForBootProtocol { protocol },
            ..Default::default()
        })
    }

    #[test]
    fn boot_policy_moves_multiboot_kernel_after_reserved_bios_space() {
        use crate::config::RamdiskInfo;

        for (old, base, expected) in [
            (0x180000, 0x4000_0000, Some(0x4028_0000)),
            (0x1ff800, 0x4000_0000, None),
            (0x080000, 0x4000_0000, Some(0x4018_0000)),
            (0x8000_0000, 0x4000_0000, Some(0x8000_0000)),
            (0x180000, usize::MAX - BIOS_RESERVED_SIZE - 0x40000, None),
        ] {
            let mut config = config_for_boot_policy(VMBootProtocol::Multiboot, Some(0x8000));
            config.set_memory_regions(std::vec![
                axvm_types::GuestRamRequest::try_new(
                    core::num::NonZeroUsize::new(0x300000).unwrap(),
                    axvm_types::RamSource::Allocate {
                        constraints: axvm_types::PageConstraints::new(0x1000, None),
                    },
                    axvm_types::GuestPlacement::Identity,
                    axvm_types::GuestPermissions::default(),
                )
                .unwrap(),
                axvm_types::GuestRamRequest::fixed(0x8000_0000, 0x100000).unwrap(),
            ]);
            config.image_config.ramdisk = Some(RamdiskInfo {
                load_gpa: GuestPhysAddr::from(old),
                size: Some(0x1000),
            });
            let plan = BootImagePlan::new(GuestPhysAddr::from(base), true);
            let mut source = VMKernelConfig {
                kernel_load_addr: 0x100000,
                ramdisk_load_addr: Some(old),
                ..Default::default()
            };
            let result = plan.apply_to_config(&mut config, &source, Some(0x1000));
            let kernel = if expected.is_some() {
                result.unwrap();
                base + BIOS_RESERVED_SIZE
            } else {
                assert!(matches!(result, Err(AxVmError::InvalidConfig { .. })));
                0x100000
            };
            assert_eq!(config.image_config().kernel_load_gpa.as_usize(), kernel);
            assert_eq!(config.bsp_entry().as_usize(), kernel + 0x1000);
            assert_eq!(config.ap_entry().as_usize(), kernel + 0x2000);
            assert_eq!(
                config
                    .image_config()
                    .ramdisk
                    .as_ref()
                    .unwrap()
                    .load_gpa
                    .as_usize(),
                expected.unwrap_or(old)
            );
            if old == 0x1ff800 {
                // The known boundary and the actual loaded length use the
                // same check, including on a new preparation of this VM.
                assert!(
                    plan.apply_to_config(&mut config, &source, Some(0x800))
                        .is_ok()
                );
                let mut file_config = config;
                source.ramdisk_path = Some("initramfs".into());
                let placement = plan
                    .apply_to_config(&mut file_config, &source, None)
                    .unwrap()
                    .unwrap();
                assert_eq!(placement.gpa, 0x402f_f800.into());
                assert_eq!(
                    file_config.image_config.ramdisk.as_ref().unwrap().size,
                    None
                );
                file_config.image_config.ramdisk.as_mut().unwrap().size = Some(0x1000);
                assert_eq!(
                    plan.apply_to_config(&mut file_config, &source, None)
                        .unwrap()
                        .unwrap()
                        .gpa,
                    placement.gpa
                );
                placement.validate_len(0x800).unwrap();
                assert!(matches!(
                    placement.validate_len(0x801),
                    Err(AxVmError::InvalidConfig { .. })
                ));
            }
        }
    }

    #[test]
    fn boot_policy_keeps_uefi_kernel_load_address() {
        let mut config = config_for_boot_policy(VMBootProtocol::Uefi, Some(0x2000_0000));
        let plan = BootImagePlan::new(GuestPhysAddr::from(0x4000_0000), true);

        plan.apply_to_config(&mut config, &VMKernelConfig::default(), None)
            .unwrap();

        assert_eq!(config.image_config().kernel_load_gpa.as_usize(), 0x100000);
        assert_eq!(config.bsp_entry().as_usize(), 0x101000);
        assert_eq!(config.ap_entry().as_usize(), 0x102000);
    }

    #[test]
    fn keep_configured_boot_policy_does_not_relocate_identical_memory() {
        let mut config = config_for_boot_policy(VMBootProtocol::Multiboot, Some(0x8000));
        config.set_boot_policy(GuestBootPolicy::KeepConfigured);
        let plan = BootImagePlan::new(GuestPhysAddr::from(0x4000_0000), true);

        plan.apply_to_config(&mut config, &VMKernelConfig::default(), None)
            .unwrap();

        assert_eq!(config.image_config().kernel_load_gpa.as_usize(), 0x100000);
        assert_eq!(config.bsp_entry().as_usize(), 0x101000);
        assert_eq!(config.ap_entry().as_usize(), 0x102000);
    }
}
