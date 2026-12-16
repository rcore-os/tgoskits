//! Build a diskless BusyBox root from an ext filesystem image.

use std::path::Path;

use anyhow::{Context, bail, ensure};
use flate2::Compression;

use super::{InitramfsBuilder, InitramfsCompression};
use crate::rootfs::inject::read_binary_file;

pub(crate) const COMPRESSION: InitramfsCompression =
    InitramfsCompression::Gzip(Compression::fast());

/// Replace the output only after the complete archive is written and synced.
pub(crate) fn prepare(
    rootfs: &Path,
    output: &Path,
    arch: &str,
    init: &[u8],
    applets: &[&str],
) -> anyhow::Result<()> {
    let loader_path = musl_loader_path(arch)?;
    let busybox = required_rootfs_file(rootfs, "/bin/busybox")?;
    let loader = required_rootfs_file(rootfs, loader_path)?;
    archive(&busybox, loader_path, &loader, init, applets)?
        .write_to_path(output, COMPRESSION)
        .with_context(|| format!("failed to install initramfs {}", output.display()))
}

pub(crate) fn archive(
    busybox: &[u8],
    loader_path: &str,
    loader: &[u8],
    init: &[u8],
    applets: &[&str],
) -> anyhow::Result<InitramfsBuilder> {
    ensure!(!init.is_empty(), "initramfs init is empty");
    let mut archive = InitramfsBuilder::new();
    for directory in ["bin", "dev", "lib", "proc", "root", "sys", "tmp"] {
        archive.add_directory(directory, 0o755)?;
    }
    archive.add_file("bin/busybox", busybox, 0o755)?;
    archive.add_file(
        loader_path
            .strip_prefix('/')
            .context("loader path must be absolute")?,
        loader,
        0o755,
    )?;
    archive.add_file("init", init, 0o755)?;
    for &applet in applets {
        ensure!(
            !matches!(applet, "" | "." | "..") && !applet.contains(['/', '\\', '\0']),
            "invalid BusyBox applet name: {applet:?}"
        );
        archive.add_symlink(&format!("bin/{applet}"), "busybox", 0o777)?;
    }
    Ok(archive)
}

fn required_rootfs_file(rootfs_path: &Path, guest_path: &str) -> anyhow::Result<Vec<u8>> {
    let contents = read_binary_file(rootfs_path, guest_path)?.with_context(|| {
        format!(
            "rootfs {} does not contain required file {guest_path}",
            rootfs_path.display()
        )
    })?;
    ensure!(
        !contents.is_empty(),
        "rootfs {} contains an empty required file {guest_path}",
        rootfs_path.display()
    );
    Ok(contents)
}

fn musl_loader_path(arch: &str) -> anyhow::Result<&'static str> {
    match arch {
        "aarch64" => Ok("/lib/ld-musl-aarch64.so.1"),
        "loongarch64" => Ok("/lib/ld-musl-loongarch64.so.1"),
        "riscv64" => Ok("/lib/ld-musl-riscv64.so.1"),
        "x86_64" => Ok("/lib/ld-musl-x86_64.so.1"),
        unsupported => {
            bail!("BusyBox initramfs does not support architecture `{unsupported}`")
        }
    }
}
