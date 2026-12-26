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
    if archive_staged {
        return Ok(());
    }
    let root = optional_esp_file(volume.open(
        uefi::cstr16!("\\EFI\\BOOT\\initramfs.cpio"),
        FileMode::Read,
        FileAttribute::empty(),
    ))?
    .map(files::regular_file)
    .transpose()?;
    let mut assets = None;
    if cfg!(feature = "boot-display")
        && crate::cmdline::cmdline()
            .unwrap_or_default()
            .split_ascii_whitespace()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "splash.assets=esp")
    {
        assets = read_assets(boot, &mut volume).ok();
    }
    let allocation = if let Some(mut file) = root {
        let result = (|| {
            let size = files::file_size(&mut file)?;
            if size == 0 || size > MAX_UEFI_INITRAMFS_BYTES {
                return Err(Status::BAD_BUFFER_SIZE.into());
            }
            if let Some(data) = assets
                .as_ref()
                .filter(|a| a.size <= MAX_UEFI_INITRAMFS_BYTES - size)
            {
                let result = firmware_payload::read_prefixed_file_below_image(
                    boot,
                    &mut file,
                    size,
                    asset_bytes(data),
                );
                if !matches!(&result,Err(e) if e.status()==Status::OUT_OF_RESOURCES) {
                    return result;
                }
                file.set_position(0)?;
            }
            firmware_payload::read_file_below_image(boot, &mut file, size)
        })();
        if let Some(data) = assets {
            release_assets(boot, data)?;
        }
        result?
    } else if let Some(data) = assets {
        data
    } else {
        return Ok(());
    };
    let start = allocation.address.as_ptr() as usize;
    crate::boot_payload::stage_uefi(
        start,
        start
            .checked_add(allocation.size)
            .expect("host archive range overflows"),
    );
    println!("UEFI host initramfs loaded: {} bytes", allocation.size);
    Ok(())
}

fn read_assets(
    boot: &FirmwareBootContext,
    volume: &mut uefi::proto::media::file::Directory,
) -> Result<firmware_payload::LoadedPages> {
    let mut file = files::regular_file(volume.open(
        uefi::cstr16!("\\EFI\\BOOT\\boot-assets.cpio"),
        FileMode::Read,
        FileAttribute::empty(),
    )?)?;
    let size = files::file_size(&mut file)?;
    if size == 0 || size > ax_newc::MAX_ASSETS {
        return Err(Status::BAD_BUFFER_SIZE.into());
    }
    let data = firmware_payload::read_file_below_image(boot, &mut file, size)?;
    if ax_newc::BootAssets::open(asset_bytes(&data)).is_some_and(|a| a.prefix_len() == size) {
        return Ok(data);
    }
    release_assets(boot, data)?;
    Err(Status::COMPROMISED_DATA.into())
}

fn asset_bytes(data: &firmware_payload::LoadedPages) -> &[u8] {
    // SAFETY: only called for live, initialized LoaderData from read_file_below_image.
    unsafe { core::slice::from_raw_parts(data.address.as_ptr(), data.size) }
}

fn release_assets(boot: &FirmwareBootContext, data: firmware_payload::LoadedPages) -> Result {
    // SAFETY: this temporary allocation was neither staged nor lent to the OS.
    unsafe { boot.free_pages(data.address, data.size.div_ceil(crate::consts::PAGE_SIZE)) }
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
