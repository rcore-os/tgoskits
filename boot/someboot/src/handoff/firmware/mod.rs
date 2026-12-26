//! Standard firmware LoadOptions and Linux LoadFile2 publication.
use core::mem;

use efi_boot::publish::{
    ConfigTablePublication, ExitWatch, InitrdPublication, InstalledLoadOptions,
};
use uefi::{Status, boot};

use crate::{
    boot_resources::{PhysicalRange, boot_services_active},
    handoff::{
        HandoffError, HandoffGuard, HandoffSpec,
        load_options::PreparedLoadOptions,
        protocol::{HANDOFF_GUID, HandoffRecord},
        rollback,
    },
};

/// Firmware publication and its rollback state.
pub struct PreparedHandoff<G> {
    image: PhysicalRange,
    options: Option<InstalledLoadOptions>,
    payload: Option<InitrdPublication>,
    metadata: Option<ConfigTablePublication>,
    exit_watch: Option<ExitWatch>,
    guard: Option<HandoffGuard<G>>,
}

impl<G> PreparedHandoff<G> {
    /// Installs the requested handoff under the caller's exclusive guard.
    pub fn prepare(spec: HandoffSpec<'_>, guard: HandoffGuard<G>) -> Result<Self, HandoffError> {
        spec.validate()?;
        if !boot_services_active() {
            return Err(HandoffError::Unavailable);
        }
        let mut handoff = Self {
            image: spec.image,
            options: None,
            payload: None,
            metadata: None,
            exit_watch: None,
            guard: Some(guard),
        };
        if let Err(error) = handoff.install(spec) {
            handoff.rollback()?;
            return Err(error);
        }
        Ok(handoff)
    }

    fn install(&mut self, spec: HandoffSpec<'_>) -> Result<(), HandoffError> {
        let options = PreparedLoadOptions::new(spec.cmdline)?;
        // SAFETY: this transaction closes the watch before dropping it, or
        // retains it when the child exits Boot Services.
        self.exit_watch = Some(unsafe { ExitWatch::install() }.map_err(firmware_error)?);
        self.payload = spec
            .initramfs
            .map(InitrdPublication::new)
            .transpose()
            .map_err(firmware_error)?;
        if let Some(payload) = self.payload.as_mut() {
            // SAFETY: even a partially installed provider remains owned by
            // this transaction and is revoked on rollback before it is dropped.
            unsafe { payload.publish() }.map_err(firmware_error)?;
            log::info!(
                "linux_initrd_provider_ready: archive_bytes={}",
                spec.initramfs.map_or(0, <[u8]>::len),
            );
        }
        if spec.metadata.is_some() {
            let record = HandoffRecord::for_firmware(spec)?;
            // SAFETY: the exclusive handoff owns HANDOFF_GUID and uses the
            // wire layout recognized by the receiver of this record.
            self.metadata = Some(
                unsafe { ConfigTablePublication::install(&HANDOFF_GUID, record) }
                    .map_err(firmware_error)?,
            );
        }
        // SAFETY: the exclusive transaction retains the original image's
        // storage and restores the pointer before releasing the guard.
        self.options =
            Some(unsafe { InstalledLoadOptions::install(options.words) }.map_err(firmware_error)?);
        Ok(())
    }

    /// Invokes a validated EFI entry while retaining all published buffers.
    ///
    /// # Safety
    /// The entry must be executable EFI ABI code in the given image. Its
    /// allocation stays live throughout the call; all services owned by the
    /// caller must be quiesced first. A returning child must retain Boot Services.
    pub unsafe fn enter(&self, entry: u64) -> Result<(), HandoffError> {
        if !self.image.contains(PhysicalRange::new(entry, 1)) {
            return Err(HandoffError::InvalidTarget);
        }
        let system = uefi::table::system_table_raw().ok_or(HandoffError::Unavailable)?;
        let address = usize::try_from(entry).map_err(|_| HandoffError::InvalidTarget)?;
        // SAFETY: the caller guarantees the ABI, executable entry and lifetime.
        let status = unsafe { efi_boot::entry::enter(address, boot::image_handle(), system) };
        if self.services_active() {
            log::info!("uefi_entry_returned: {status:?}");
        }
        if status == Status::SUCCESS {
            Ok(())
        } else {
            Err(HandoffError::Firmware(status.0))
        }
    }

    /// Revokes the publication before releasing the caller's guard.
    ///
    /// A rollback error leaves firmware-referenced data and the guard live.
    /// The caller must terminate the boot attempt and reset before publishing again.
    pub fn finish(mut self) -> Result<(), HandoffError> {
        self.rollback()
    }

    fn services_active(&self) -> bool {
        !self.exit_watch.as_ref().is_some_and(ExitWatch::exited) && boot_services_active()
    }

    fn rollback(&mut self) -> Result<(), HandoffError> {
        let Some(guard) = self.guard.take() else {
            return Ok(());
        };
        if !self.services_active() {
            // The firmware may still hold these pointers. No Boot Services
            // calls or EFI allocator drops are valid after the transition.
            mem::forget((
                self.options.take(),
                self.payload.take(),
                self.exit_watch.take(),
            ));
            let _ = self.metadata.take();
            return rollback::finish(
                guard,
                [Err(HandoffError::RollbackFailed(Status::ABORTED.0))],
            );
        }
        rollback::finish(
            guard,
            [
                self.options
                    .take()
                    .map_or(Ok(()), |options| options.restore().map_err(rollback_error)),
                self.metadata
                    .take()
                    .map_or(Ok(()), |table| table.revoke().map_err(rollback_error)),
                self.payload
                    .take()
                    .map_or(Ok(()), |payload| payload.revoke().map_err(rollback_error)),
                self.exit_watch
                    .take()
                    .map_or(Ok(()), |watch| watch.close().map_err(rollback_error)),
            ],
        )
    }
}

impl<G> Drop for PreparedHandoff<G> {
    fn drop(&mut self) {
        if self.guard.is_none() {
            return;
        }
        let can_log = self.services_active();
        if let Err(error) = self.rollback()
            && can_log
        {
            log::error!("{error}");
        }
    }
}

fn firmware_error(status: Status) -> HandoffError {
    HandoffError::Firmware(status.0)
}

fn rollback_error(status: Status) -> HandoffError {
    HandoffError::RollbackFailed(status.0)
}
