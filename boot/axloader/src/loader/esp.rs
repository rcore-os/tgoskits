//! Local boot from the filesystem that supplied the EFI application.
use alloc::vec::Vec;

use efi_boot::files;
use someboot::handoff::HandoffError;
use uefi::{
    Status, boot,
    proto::media::file::{File, FileAttribute, FileMode},
};

use super::{elf_loader, execution::BootExecution};
use crate::logln;

fn read_kernel() -> uefi::Result<Vec<u8>> {
    let mut fs = boot::get_image_file_system(boot::image_handle())?;
    let mut volume = fs.open_volume()?;
    let mut file = files::regular_file(volume.open(
        uefi::cstr16!("\\EFI\\BOOT\\kernel.elf"),
        FileMode::Read,
        FileAttribute::empty(),
    )?)?;
    let len = files::file_size(&mut file)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| Status::OUT_OF_RESOURCES)?;
    bytes.resize(len, 0);
    files::read_exact_file(&mut file, &mut bytes)?;
    Ok(bytes)
}

pub(super) fn run() -> Status {
    let bytes = match read_kernel() {
        Ok(bytes) => bytes,
        Err(error) => {
            logln!("kernel_read_failed: {error:?}");
            return error.status();
        }
    };
    let elf = match elf_loader::load_elf(&bytes) {
        Ok(elf) => elf,
        Err(error) => {
            logln!("elf_load_failed: {error}");
            return Status::LOAD_ERROR;
        }
    };
    drop(bytes);
    // Retain the original image handle. The receiver reads the optional
    // cmdline.txt and initramfs.cpio from this same ESP.
    let execution = match BootExecution::prepare(elf, None, None, None) {
        Ok(execution) => execution,
        Err(error) => {
            logln!("handoff_prepare_failed: {error}");
            return Status::LOAD_ERROR;
        }
    };
    logln!(
        "elf_loaded: load={:#x} entry={:#x}",
        execution.image.start,
        execution.entry
    );
    // SAFETY: the trusted ESP supplies an EFI kernel. Its executable entry
    // was validated, the allocation is leased and all file handles are closed.
    let result = unsafe { execution.enter() };
    let status = match result {
        Err(HandoffError::RollbackFailed(status)) => super::reset_failed_handoff(status),
        Err(HandoffError::Firmware(status)) => Status(status),
        Err(error) => {
            logln!("handoff_enter_failed: {error}");
            return Status::ABORTED;
        }
        Ok(()) => Status::SUCCESS,
    };
    logln!("kernel_entry_returned: {status:?}");
    status
}
