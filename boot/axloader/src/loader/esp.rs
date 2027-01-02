//! Local boot from the filesystem that supplied the EFI application.
use alloc::vec::Vec;

use efi_boot::files;
use someboot::handoff::HandoffError;
use uefi::{
    CStr16, Status, boot,
    proto::media::file::{File, FileAttribute, FileMode, RegularFile},
};

use super::{elf_loader, execution::BootExecution};
use crate::logln;

fn open(path: &CStr16) -> uefi::Result<Option<RegularFile>> {
    let mut fs = match boot::get_image_file_system(boot::image_handle()) {
        Ok(fs) => fs,
        Err(error) if matches!(error.status(), Status::UNSUPPORTED | Status::NOT_FOUND) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut volume = fs.open_volume()?;
    let handle = match volume.open(path, FileMode::Read, FileAttribute::empty()) {
        Ok(file) => file,
        Err(error) if error.status() == Status::NOT_FOUND => return Ok(None),
        Err(error) => return Err(error),
    };
    files::regular_file(handle).map(Some)
}

pub(super) fn read_kernel() -> uefi::Result<Option<Vec<u8>>> {
    let Some(mut file) = open(uefi::cstr16!(r"\EFI\BOOT\kernel.elf"))? else {
        return Ok(None);
    };
    let len = files::file_size(&mut file)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| Status::OUT_OF_RESOURCES)?;
    bytes.resize(len, 0);
    files::read_exact_file(&mut file, &mut bytes)?;
    Ok(Some(bytes))
}

pub(super) fn run(bytes: Vec<u8>) -> Status {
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
