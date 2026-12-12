//! Kernel policy for EFI command-line and initramfs sources.

use core::ptr::NonNull;

use efi_boot::{FirmwareBootContext, files, payload as firmware_payload};
use uefi::{
    Result, Status,
    proto::media::file::{File, FileAttribute, FileMode},
};

use crate::handoff::{MAX_CMDLINE, cmdline::decode_efi_cmdline};

const MAX_UEFI_INITRAMFS_BYTES: usize = 1024 * 1024 * 1024;

pub(crate) fn load_firmware_entry_payload(boot: &FirmwareBootContext) -> Result {
    load_efi_cmdline(boot)?;
    load_efi_payload(boot)
}

pub(crate) fn discard_staged_initramfs(boot: &FirmwareBootContext) {
    if let Some((start, end)) = crate::boot_payload::take_staged_uefi() {
        let address = NonNull::new(start as *mut u8).expect("staged initramfs address");
        let pages = (end - start).div_ceil(crate::consts::PAGE_SIZE);
        // SAFETY: these allocated pages have not been published, and Boot
        // Services are still active on this context.
        unsafe { boot.free_pages(address, pages) }.expect("failed to release rejected initramfs");
    }
}

fn optional_esp_file<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.status() == Status::NOT_FOUND => Ok(None),
        Err(error) => Err(error),
    }
}

fn load_efi_payload(boot: &FirmwareBootContext) -> Result {
    let archive_staged = load_linux_initrd(boot)?;
    if crate::cmdline::has_handoff_cmdline() && archive_staged {
        return Ok(());
    }

    let mut fs = match boot.get_image_file_system(boot.image_handle()) {
        Ok(fs) => fs,
        // Network-loaded images may lack a device or a filesystem protocol.
        Err(error) if matches!(error.status(), Status::UNSUPPORTED | Status::NOT_FOUND) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut volume = fs.open_volume()?;
    if !crate::cmdline::has_handoff_cmdline()
        && let Some(file) = optional_esp_file(volume.open(
            uefi::cstr16!("\\EFI\\BOOT\\cmdline.txt"),
            FileMode::Read,
            FileAttribute::empty(),
        ))?
    {
        let mut file = files::regular_file(file)?;
        let size = files::file_size(&mut file)?;
        if size > MAX_CMDLINE {
            return Err(Status::BAD_BUFFER_SIZE.into());
        }
        let mut bytes = [0u8; MAX_CMDLINE];
        files::read_exact_file(&mut file, &mut bytes[..size])?;
        let command = core::str::from_utf8(&bytes[..size]).map_err(|_| Status::COMPROMISED_DATA)?;
        if command.contains('\0') {
            return Err(Status::COMPROMISED_DATA.into());
        }
        crate::cmdline::set_cmdline(command.trim_end_matches(['\r', '\n']));
    }
    if !archive_staged
        && let Some(file) = optional_esp_file(volume.open(
            uefi::cstr16!("\\EFI\\BOOT\\initramfs.cpio"),
            FileMode::Read,
            FileAttribute::empty(),
        ))?
    {
        let mut file = files::regular_file(file)?;
        let size = files::file_size(&mut file)?;
        if size == 0 || size > MAX_UEFI_INITRAMFS_BYTES {
            return Err(Status::BAD_BUFFER_SIZE.into());
        }
        let allocation = firmware_payload::read_file_below_image(boot, &mut file, size)?;
        let start = allocation.address.as_ptr() as usize;
        crate::boot_payload::stage_uefi(
            start,
            start
                .checked_add(size)
                .expect("host archive range overflows"),
        );
        println!("UEFI host initramfs loaded: {size} bytes");
    }
    Ok(())
}

fn load_linux_initrd(boot: &FirmwareBootContext) -> Result<bool> {
    let Some(initrd) = firmware_payload::load_linux_initrd(boot, MAX_UEFI_INITRAMFS_BYTES)? else {
        return Ok(false);
    };
    let start = initrd.address.as_ptr() as usize;
    let end = start
        .checked_add(initrd.size)
        .expect("Linux initrd range overflows");
    crate::boot_payload::stage_uefi(start, end);
    println!("Linux EFI initrd loaded: {} bytes", initrd.size);
    Ok(true)
}

fn load_efi_cmdline(boot: &FirmwareBootContext) -> Result {
    let mut bytes = [0u8; MAX_CMDLINE];
    firmware_payload::with_load_options(boot, |options| {
        match decode_efi_cmdline(options, &mut bytes) {
            Ok("") => Ok(()),
            Ok(cmdline) => {
                crate::cmdline::set_cmdline(cmdline);
                Ok(())
            }
            Err(_) => Err(Status::COMPROMISED_DATA.into()),
        }
    })?
    .unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_esp_file_propagates_media_errors() {
        assert_eq!(optional_esp_file(Ok(42)).unwrap(), Some(42));
        assert_eq!(
            optional_esp_file::<()>(Err(Status::NOT_FOUND.into())).unwrap(),
            None
        );
        assert!(optional_esp_file::<()>(Err(Status::VOLUME_CORRUPTED.into())).is_err());
    }
}
