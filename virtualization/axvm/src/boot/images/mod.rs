//! Architecture-neutral guest image loading and source access.

use axvmconfig::GuestConfig;
use byte_unit::Byte;

use super::BootImageProvider;
use crate::{AxVM, AxVmResult, GuestPhysAddr, PreparedMemoryLayout, VMMemoryRegion, ax_err_type};

mod linux;

/// Return the q35 PCI INTx route reserved for the passthrough block device.
#[cfg(all(target_arch = "x86_64", feature = "host-fs"))]
pub(crate) const fn x86_qemu_passthrough_block_intx() -> (u8, u8, u8, usize) {
    (3, 0, 1, 19)
}

/// Reads and parses the Linux boot-image header for the configured guest kernel.
///
/// Requests the Linux header prefix from `provider`. Returns `None` when the
/// kernel file cannot be read or its bytes do not form a valid Linux image
/// header.
pub fn get_image_header(
    config: &GuestConfig,
    provider: &dyn BootImageProvider,
) -> Option<linux::Header> {
    let data = fs::kernel_read(config, provider, linux::Header::hdr_size()).ok()?;
    linux::Header::parse(&data)
}

#[cfg(not(target_arch = "loongarch64"))]
pub(crate) struct BootImage {
    pub(crate) name: &'static str,
    pub(crate) address: GuestPhysAddr,
    pub(crate) bytes: std::vec::Vec<u8>,
}

pub(crate) struct ImageLoaderCore<'a> {
    pub(crate) provider: &'a dyn BootImageProvider,
    pub(crate) main_memory: VMMemoryRegion,
    ramdisk_placement: Option<crate::vm::boot::RamdiskPlacement>,
    pub(crate) vm: &'a mut AxVM,
    pub(crate) config: GuestConfig,
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    guest_dtb: Option<crate::boot::fdt::GuestDtbImage>,
    pub(crate) kernel_load_gpa: GuestPhysAddr,
    pub(crate) bios_load_gpa: Option<GuestPhysAddr>,
    pub(crate) ramdisk_load_gpa: Option<GuestPhysAddr>,
}

impl<'a> ImageLoaderCore<'a> {
    pub(crate) fn new(
        memory: &PreparedMemoryLayout,
        config: GuestConfig,
        vm: &'a mut AxVM,
        provider: &'a dyn BootImageProvider,
        guest_dtb: Option<crate::boot::fdt::GuestDtbImage>,
    ) -> Self {
        #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
        debug_assert!(guest_dtb.is_none());
        Self {
            provider,
            main_memory: memory.main_memory().clone(),
            ramdisk_placement: memory.ramdisk.clone(),
            vm,
            config,
            #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
            guest_dtb,
            kernel_load_gpa: GuestPhysAddr::default(),
            bios_load_gpa: None,
            ramdisk_load_gpa: None,
        }
    }

    pub(crate) fn load(&mut self) -> AxVmResult {
        self.config.kernel.validate_boot_config()?;
        debug!(
            "Loading VM[{}] images into memory region: gpa={:#x}, hva={:#x}, size={:#}",
            self.vm.id(),
            self.main_memory.gpa,
            self.main_memory.hva,
            Byte::from(self.main_memory.size())
        );
        self.capture_prepared_load_addresses();

        crate::arch::current::load_images_from_filesystem(self)
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    pub(crate) fn load_fdt_images(&mut self) -> AxVmResult {
        self.load_raw_images(Self::prepare_boot_firmware, |loader| {
            loader
                .guest_dtb
                .as_ref()
                .map(|dtb| {
                    crate::boot::fdt::core::create::prepare_fdt(
                        dtb.as_bytes(),
                        loader.vm,
                        &loader.config,
                    )
                })
                .transpose()
        })
    }

    #[cfg(not(target_arch = "loongarch64"))]
    pub(crate) fn load_raw_images(
        &mut self,
        prepare_firmware: fn(&Self) -> AxVmResult<std::vec::Vec<BootImage>>,
        prepare_dtb: fn(&Self) -> AxVmResult<Option<crate::boot::GuestDeviceTree>>,
    ) -> AxVmResult {
        // Validate the same buffers we copy. The final DTB depends on the
        // actual initramfs length, and patching can change its own size.
        let kernel = self.provider.read_file(&self.config.kernel.kernel_path)?;
        let ramdisk = self
            .config
            .kernel
            .ramdisk_path
            .as_deref()
            .map(|path| self.provider.read_file(path))
            .transpose()?;
        let initrd = if let Some(bytes) = &ramdisk {
            let address = self.prepare_ramdisk(bytes.len())?;
            Some((address.as_usize(), bytes.len()))
        } else {
            None
        };
        let dtb = prepare_dtb(self)?;
        let firmware = prepare_firmware(self)?;
        let firmware_ranges = firmware
            .iter()
            .map(|image| (image.name, (image.address.as_usize(), image.bytes.len())))
            .collect::<std::vec::Vec<_>>();
        validate_images(
            &self.vm.resources.memory_regions,
            (self.kernel_load_gpa.as_usize(), kernel.len()),
            initrd,
            dtb.as_ref().map(|tree| tree.range()),
            &firmware_ranges,
        )?;
        self.vm.write_to_guest(self.kernel_load_gpa, &kernel)?;
        drop(kernel);
        for image in firmware {
            self.vm.write_to_guest(image.address, &image.bytes)?;
        }
        if let (Some(bytes), Some((address, _))) = (ramdisk, initrd) {
            self.write_ramdisk(address.into(), &bytes)?;
        }
        if let Some(tree) = dtb {
            self.vm.write_to_guest(tree.load_gpa(), tree.bytes())?;
            self.vm.config_mut().set_dtb_load_gpa(tree.load_gpa());
            self.vm.resources.boot_description.set_device_tree(tree);
        }
        Ok(())
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
    pub(crate) fn load_ramdisk_from_memory(&mut self, ramdisk: &[u8]) -> AxVmResult {
        let load_gpa = self.prepare_ramdisk(ramdisk.len())?;
        self.write_ramdisk(load_gpa, ramdisk)
    }

    fn write_ramdisk(&mut self, load_gpa: GuestPhysAddr, ramdisk: &[u8]) -> AxVmResult {
        info!(
            "Loading ramdisk image from memory ({} bytes) into GPA @{:#x}",
            ramdisk.len(),
            load_gpa.as_usize()
        );
        load_vm_image_from_memory(ramdisk, load_gpa, &mut *self.vm)
    }

    pub(crate) fn ramdisk_load_gpa(&self) -> AxVmResult<GuestPhysAddr> {
        self.ramdisk_load_gpa
            .ok_or_else(|| ax_err_type!(NotFound, "Ramdisk load addr is missed"))
    }

    fn capture_prepared_load_addresses(&mut self) {
        let config = self.vm.config();
        self.kernel_load_gpa = config.image_config.kernel_load_gpa;
        self.bios_load_gpa = config.image_config.bios_load_gpa;
        self.ramdisk_load_gpa = config.image_config.ramdisk.as_ref().map(|r| r.load_gpa);
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    fn prepare_boot_firmware(&self) -> AxVmResult<std::vec::Vec<BootImage>> {
        if !self.config.kernel.enable_bios {
            return Ok(std::vec::Vec::new());
        }
        let Some(path) = self.config.kernel.boot_firmware_path() else {
            return Ok(std::vec::Vec::new());
        };
        let address = self
            .bios_load_gpa
            .ok_or_else(|| ax_err_type!(NotFound, "boot firmware load address is missing"))?;
        Ok(std::vec![BootImage {
            name: "boot firmware",
            address,
            bytes: self.provider.read_file(path)?,
        }])
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn load_ramdisk_from_filesystem(&mut self, ramdisk_path: &str) -> AxVmResult {
        let load_gpa = self.ramdisk_load_gpa()?;
        let ramdisk = self.provider.read_file(ramdisk_path)?;
        info!(
            "Reading guest ramdisk {} for GPA @{:#x}",
            ramdisk_path,
            load_gpa.as_usize()
        );
        self.load_ramdisk_from_memory(&ramdisk)
    }

    fn prepare_ramdisk(&mut self, size: usize) -> AxVmResult<GuestPhysAddr> {
        let address = self.ramdisk_load_gpa()?;
        if let Some(placement) = &self.ramdisk_placement {
            placement.validate_len(size)?;
        }
        if let Some(ramdisk) = self.vm.config_mut().image_config.ramdisk.as_mut() {
            ramdisk.size = Some(size);
        }
        Ok(address)
    }
}

pub(crate) fn load_vm_image_from_memory(
    image_buffer: &[u8],
    load_addr: GuestPhysAddr,
    vm: &mut AxVM,
) -> AxVmResult {
    vm.write_to_guest(load_addr, image_buffer)
}

/// File-backed helpers for reading guest boot images through [`BootImageProvider`].
pub mod fs {
    use std::vec::Vec;

    use axvmconfig::GuestConfig;

    use crate::{AxVmResult, boot::BootImageProvider};

    /// Reads exactly `read_size` bytes from the start of the configured kernel file.
    ///
    /// # Errors
    ///
    /// Returns an error when `provider` fails or the kernel file is shorter
    /// than `read_size`.
    pub fn kernel_read(
        config: &GuestConfig,
        provider: &dyn BootImageProvider,
        read_size: usize,
    ) -> AxVmResult<Vec<u8>> {
        provider.read_file_exact(&config.kernel.kernel_path, read_size)
    }

    /// Returns the byte length reported for `file_name` by `provider`.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`BootImageProvider::file_size`].
    pub fn image_size(file_name: &str, provider: &dyn BootImageProvider) -> AxVmResult<usize> {
        provider.file_size(file_name)
    }

    /// Reads the complete contents of `file_name` from `provider`.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`BootImageProvider::read_file`].
    pub fn read_full_image(
        file_name: &str,
        provider: &dyn BootImageProvider,
    ) -> AxVmResult<Vec<u8>> {
        provider.read_file(file_name)
    }
}

#[cfg(any(test, not(target_arch = "loongarch64")))]
fn validate_images(
    ram: &[VMMemoryRegion],
    kernel: (usize, usize),
    initrd: Option<(usize, usize)>,
    dtb: Option<(usize, usize)>,
    firmware: &[(&str, (usize, usize))],
) -> AxVmResult {
    let images = [
        ("kernel", Some(kernel)),
        ("initramfs", initrd),
        ("DTB", dtb),
    ]
    .into_iter()
    .filter_map(|(name, range)| range.map(|range| (name, range)))
    .chain(firmware.iter().copied());
    for (i, (name, (start, len))) in images.clone().enumerate() {
        if len == 0 {
            continue;
        }
        let end = start.checked_add(len).ok_or_else(|| {
            crate::AxVmError::invalid_config(std::format!("{name} address range overflows"))
        })?;
        // Guest RAM ranges may be adjacent even when backed by separate
        // allocations. Follow their coverage without crossing a gap.
        let mut covered = start;
        while covered < end {
            let next = ram
                .iter()
                .filter_map(|region| {
                    let base = region.gpa.as_usize();
                    let limit = base.checked_add(region.size())?;
                    (base <= covered && covered < limit).then_some(limit)
                })
                .max()
                .ok_or_else(|| {
                    crate::AxVmError::invalid_config(std::format!(
                        "{name} range {start:#x}..{end:#x} exceeds guest RAM at {covered:#x}"
                    ))
                })?;
            covered = next;
        }
        for (other, (base, size)) in images.clone().take(i) {
            if size != 0 && start < base + size && base < end {
                return Err(crate::AxVmError::invalid_config(std::format!(
                    "{name} overlaps {other}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_images_must_fit_ram_without_overlapping() {
        let ram = [VMMemoryRegion {
            gpa: 0x1000.into(),
            hva: 0.into(),
            layout: std::alloc::Layout::from_size_align(0x3000, 0x1000).unwrap(),
            needs_dealloc: false,
        }];
        let kernel = (0x1000, 0x1000);
        let initrd = Some((0x2000, 0x1000));
        let dtb = Some((0x3000, 0x1000));
        validate_images(&ram, kernel, initrd, dtb, &[]).unwrap();
        let mut adjacent = [
            VMMemoryRegion {
                gpa: 0x3000.into(),
                layout: std::alloc::Layout::from_size_align(0x1000, 0x1000).unwrap(),
                ..ram[0].clone()
            },
            VMMemoryRegion {
                layout: std::alloc::Layout::from_size_align(0x2000, 0x1000).unwrap(),
                ..ram[0].clone()
            },
        ];
        let spanning_initrd = Some((0x2800, 0x1000));
        validate_images(&adjacent, kernel, spanning_initrd, None, &[]).unwrap();
        adjacent[0].gpa = 0x4000.into();
        assert!(validate_images(&adjacent, kernel, spanning_initrd, None, &[]).is_err());

        // The firmware has an independently configured guest-backed window.
        validate_images(
            &adjacent,
            kernel,
            initrd,
            None,
            &[("boot firmware", (0x4000, 0x1000))],
        )
        .unwrap();
        for range in [(0x1800, 1), (0x3000, 1), (0x4000, 0x1001), (usize::MAX, 2)] {
            assert!(
                validate_images(&adjacent, kernel, initrd, None, &[("boot firmware", range)],)
                    .is_err()
            );
        }

        for (k, r, d) in [
            (kernel, Some((0x3800, 0x801)), None),
            ((0x1000, 0x1001), initrd, dtb),
            (kernel, initrd, Some((0x2fff, 1))),
            (kernel, None, Some((0x1fff, 1))),
            (kernel, initrd, Some((usize::MAX, 2))),
        ] {
            assert!(validate_images(&ram, k, r, d, &[]).is_err());
        }
    }
}
