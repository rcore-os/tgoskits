use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};

const EFI_DIR: &str = "EFI";

pub(super) fn publish(
    target_dir: &Path,
    preset_name: &str,
    efi_file_name: &str,
    elf_path: &Path,
    initramfs: Option<&Path>,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let initramfs = initramfs
        .filter(|path| path.is_file())
        .context("native export requires an existing host initramfs")?;
    let bin_path = crate::context::cargo_bin_path_for_elf(elf_path);
    ensure!(bin_path.is_file(), "native export EFI image does not exist");

    let output_dir = target_dir.join("axbuild/axvisor/native").join(preset_name);
    let published_efi = output_dir.join(EFI_DIR);
    let outputs = [
        Path::new("AxVisor").join(efi_file_name),
        Path::new("BOOT").join("initramfs.cpio"),
    ];
    let replaces_existing = match fs::symlink_metadata(&published_efi) {
        Ok(_) => {
            validate_existing_efi(&published_efi, &outputs)?;
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("failed to inspect native EFI directory"),
    };

    fs::create_dir_all(&output_dir)?;
    let staging = tempfile::Builder::new()
        .prefix(".native-efi-")
        .tempdir_in(&output_dir)?;
    let staged_efi = staging.path().join(EFI_DIR);
    for (source, relative) in [(bin_path.as_path(), &outputs[0]), (initramfs, &outputs[1])] {
        let destination = staged_efi.join(relative);
        fs::create_dir_all(
            destination
                .parent()
                .context("native export has no parent")?,
        )?;
        fs::copy(source, &destination)
            .with_context(|| format!("failed to stage {}", destination.display()))?;
    }

    if replaces_existing {
        exchange_directories(&staged_efi, &published_efi)?;
    } else {
        fs::rename(&staged_efi, &published_efi)
            .with_context(|| format!("failed to publish {}", published_efi.display()))?;
    }

    Ok((
        published_efi.join(&outputs[0]),
        published_efi.join(&outputs[1]),
    ))
}

fn validate_existing_efi(efi_dir: &Path, outputs: &[PathBuf]) -> anyhow::Result<()> {
    let directories = outputs
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|path| !path.as_os_str().is_empty())
        .collect::<Vec<_>>();
    for entry in walkdir::WalkDir::new(efi_dir).follow_root_links(false) {
        let entry = entry.with_context(|| format!("walk {}", efi_dir.display()))?;
        let path = entry.path();
        let relative = path.strip_prefix(efi_dir)?;
        ensure!(
            !entry.path_is_symlink(),
            "refusing symbolic link {}",
            path.display()
        );
        if relative.as_os_str().is_empty() {
            ensure!(
                entry.file_type().is_dir(),
                "{} is not a directory",
                path.display()
            );
            continue;
        }
        let allowed = if entry.file_type().is_dir() {
            directories.contains(&relative)
        } else {
            entry.file_type().is_file() && outputs.iter().any(|file| file.as_path() == relative)
        };
        ensure!(allowed, "unexpected native export entry {}", path.display());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn exchange_directories(staged: &Path, published: &Path) -> anyhow::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let staged = CString::new(staged.as_os_str().as_bytes())?;
    let published = CString::new(published.as_os_str().as_bytes())?;
    // SAFETY: Both pointers reference live NUL-terminated CStrings for the call,
    // AT_FDCWD and RENAME_EXCHANGE are valid, and no path pointer is retained.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            staged.as_ptr(),
            libc::AT_FDCWD,
            published.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()).context("failed to exchange native EFI directories")
    }
}

#[cfg(not(target_os = "linux"))]
fn exchange_directories(_staged: &Path, _published: &Path) -> anyhow::Result<()> {
    anyhow::bail!("atomic replacement of an existing native EFI directory requires Linux")
}
