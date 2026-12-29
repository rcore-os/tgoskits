//! A loaded kernel and the firmware state it borrows until takeover or return.
use efi_boot::tables::{find_acpi_address, find_fdt_address};
use someboot::{
    boot_resources::PhysicalRange,
    handoff::{HandoffError, HandoffSpec, PreparedHandoff},
};

use super::elf_loader;
use crate::handoff_lease::HandoffLease;

pub struct BootExecution {
    handoff: PreparedHandoff<(elf_loader::LoadedElf, HandoffLease)>,
    pub image: PhysicalRange,
    pub entry: u64,
}

impl BootExecution {
    pub(super) fn prepare(
        elf: elf_loader::LoadedElf,
        cmdline: Option<&str>,
        initramfs: Option<&[u8]>,
        dtb: Option<&[u8]>,
    ) -> Result<Self, HandoffError> {
        let image = PhysicalRange::new(elf.load_addr, elf.load_end - elf.load_addr);
        let entry = elf.entry_point;
        let lease = HandoffLease::acquire(elf)?;
        let spec = HandoffSpec {
            image,
            cmdline,
            initramfs,
            metadata: None,
            preserve: &[],
        };
        let handoff = PreparedHandoff::prepare_with_dtb(spec, dtb, lease).inspect_err(|error| {
            if let HandoffError::RollbackFailed(status) = error {
                super::reset_failed_handoff(*status);
            }
        })?;
        if let Some(tree) = dtb {
            // Query the live tables after installation, before acknowledging
            // the job. Firmware diagnostics use ConOut, not a Rust log sink.
            let (published, acpi) = uefi::system::with_config_table(|tables| {
                (
                    find_fdt_address(tables).is_some_and(|ptr| !ptr.is_null()),
                    find_acpi_address(tables).is_some(),
                )
            });
            if !published {
                if let Err(HandoffError::RollbackFailed(status)) = handoff.finish() {
                    super::reset_failed_handoff(status);
                }
                return Err(HandoffError::Unavailable);
            }
            crate::logln!("uefi_dtb_published: bytes={} acpi={acpi}", tree.len());
        }
        Ok(Self {
            handoff,
            image,
            entry,
        })
    }

    #[cfg(not(target_arch = "riscv64"))]
    pub(super) fn cancel(self) {
        if let Err(error) = self.handoff.finish() {
            let status = match error {
                HandoffError::RollbackFailed(status) => status,
                _ => uefi::Status::ABORTED.0,
            };
            super::reset_failed_handoff(status);
        }
    }

    /// # Safety
    /// Caller-controlled services must have stopped before entering the target.
    pub(crate) unsafe fn enter(self) -> Result<(), HandoffError> {
        // SAFETY: the validated image and publication lease are held by this value.
        let result = unsafe { self.handoff.enter(self.entry) };
        self.handoff.finish()?;
        result
    }
}
