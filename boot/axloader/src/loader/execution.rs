//! A loaded kernel and the firmware state it borrows until takeover or return.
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
    #[cfg(target_arch = "riscv64")]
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
