//! Ext rootfs image resize helpers.
//!
//! This module operates on the rootfs image file itself. It sits beside
//! [`super::inject`] because both modules mutate rootfs images, while CLI
//! modules such as `image` only decide which operation to run.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Context;

const MIB: u64 = 1024 * 1024;
/// Leave room for ext4 metadata and block-alignment rounding when growing.
const GROW_MARGIN: u64 = 16 * MIB;

pub(crate) struct ResizeOptions {
    pub(crate) input: PathBuf,
    pub(crate) output: Option<PathBuf>,
    pub(crate) size_mib: u64,
}

pub(crate) fn resize_ext_rootfs_image(options: ResizeOptions) -> anyhow::Result<PathBuf> {
    let image = prepare_resize_target(&options.input, options.output.as_deref())?;
    let target_size = options
        .size_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| anyhow::anyhow!("image size is too large: {} MiB", options.size_mib))?;
    let current_size = fs::metadata(&image)
        .with_context(|| format!("failed to stat {}", image.display()))?
        .len();

    if target_size < current_size {
        anyhow::bail!(
            "refusing to shrink {} from {} bytes to {} bytes",
            image.display(),
            current_size,
            target_size
        );
    }

    fs::OpenOptions::new()
        .write(true)
        .open(&image)
        .and_then(|file| file.set_len(target_size))
        .with_context(|| format!("failed to resize {}", image.display()))?;

    run_e2fsck(&image)?;
    run_resize2fs(&image)?;

    Ok(image)
}

/// Grows an ext4 image in place until at least `required_free_bytes` are free.
///
/// The check is deliberately separate from [`resize_ext_rootfs_image`] so
/// callers can describe their actual demand (an overlay tree plus a reserve)
/// instead of guessing a final image size. The image only grows; a request
/// that is already satisfied leaves the file untouched.
pub(crate) fn ensure_rootfs_free_space(
    image: &Path,
    required_free_bytes: u64,
) -> anyhow::Result<()> {
    if required_free_bytes == 0 {
        return Ok(());
    }

    let (block_size, free_blocks) = ext4_space(image)?;
    let free_bytes = block_size.checked_mul(free_blocks).ok_or_else(|| {
        anyhow::anyhow!(
            "ext4 free-space accounting overflow for {}: {} blocks of {} bytes",
            image.display(),
            free_blocks,
            block_size
        )
    })?;
    if free_bytes >= required_free_bytes {
        return Ok(());
    }

    let deficit = required_free_bytes - free_bytes;
    let current_size = fs::metadata(image)
        .with_context(|| format!("failed to stat {}", image.display()))?
        .len();
    let target_mib = growth_target_mib(current_size, deficit)
        .ok_or_else(|| anyhow::anyhow!("rootfs image is too large to grow: {}", image.display()))?;

    println!(
        "[axbuild] growing rootfs {}: free {} MiB, required {} MiB, target {} MiB",
        image.display(),
        free_bytes / MIB,
        required_free_bytes / MIB,
        target_mib
    );
    resize_ext_rootfs_image(ResizeOptions {
        input: image.to_path_buf(),
        output: None,
        size_mib: target_mib,
    })?;

    let (block_size, free_blocks) = ext4_space(image)?;
    let after_bytes = block_size.checked_mul(free_blocks).ok_or_else(|| {
        anyhow::anyhow!(
            "ext4 free-space accounting overflow after resize for {}",
            image.display()
        )
    })?;
    anyhow::ensure!(
        after_bytes >= required_free_bytes,
        "resized {} but only {} MiB are free (required {} MiB)",
        image.display(),
        after_bytes / MIB,
        required_free_bytes / MIB
    );
    Ok(())
}

fn growth_target_mib(current_size: u64, deficit: u64) -> Option<u64> {
    let margin = std::cmp::max(GROW_MARGIN, deficit / 10);
    Some(
        current_size
            .checked_add(deficit)?
            .checked_add(margin)?
            .div_ceil(MIB),
    )
}

/// Returns the ext4 block size and free block count reported by `debugfs`.
fn ext4_space(image: &Path) -> anyhow::Result<(u64, u64)> {
    let debugfs = find_host_tool(
        "DEBUGFS",
        "debugfs",
        &[
            "/opt/homebrew/opt/e2fsprogs/sbin/debugfs",
            "/usr/local/opt/e2fsprogs/sbin/debugfs",
        ],
    )?;
    let output = Command::new(&debugfs)
        .arg("-R")
        .arg("stats")
        .arg(image)
        .output()
        .with_context(|| format!("failed to run {} stats", debugfs.display()))?;
    anyhow::ensure!(
        output.status.success(),
        "{} -R stats failed with {}",
        debugfs.display(),
        output.status
    );

    let text = String::from_utf8_lossy(&output.stdout);
    let block_size = parse_stat(&text, "Block size").with_context(|| {
        format!(
            "debugfs stats for {} has no `Block size` field",
            image.display()
        )
    })?;
    let free_blocks = parse_stat(&text, "Free blocks").with_context(|| {
        format!(
            "debugfs stats for {} has no `Free blocks` field",
            image.display()
        )
    })?;
    Ok((block_size, free_blocks))
}

fn parse_stat(text: &str, label: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim() == label {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

fn prepare_resize_target(input: &Path, output: Option<&Path>) -> anyhow::Result<PathBuf> {
    let Some(output) = output else {
        return Ok(input.to_path_buf());
    };

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::copy(input, output)
        .with_context(|| format!("failed to copy {} to {}", input.display(), output.display()))?;
    Ok(output.to_path_buf())
}

fn run_e2fsck(image: &Path) -> anyhow::Result<()> {
    let e2fsck = find_host_tool(
        "E2FSCK",
        "e2fsck",
        &[
            "/opt/homebrew/opt/e2fsprogs/sbin/e2fsck",
            "/usr/local/opt/e2fsprogs/sbin/e2fsck",
        ],
    )?;
    let status = Command::new(&e2fsck)
        .arg("-fy")
        .arg(image)
        .status()
        .with_context(|| format!("failed to run {}", e2fsck.display()))?;
    match status.code() {
        Some(code) if code & !3 == 0 => {}
        _ => anyhow::bail!("{} -fy failed with {status}", e2fsck.display()),
    }
    Ok(())
}

fn run_resize2fs(image: &Path) -> anyhow::Result<()> {
    let resize2fs = find_host_tool(
        "RESIZE2FS",
        "resize2fs",
        &[
            "/opt/homebrew/opt/e2fsprogs/sbin/resize2fs",
            "/usr/local/opt/e2fsprogs/sbin/resize2fs",
        ],
    )?;
    let status = Command::new(&resize2fs)
        .arg(image)
        .status()
        .with_context(|| format!("failed to run {}", resize2fs.display()))?;
    if !status.success() {
        anyhow::bail!("{} failed with {status}", resize2fs.display());
    }
    Ok(())
}

fn find_host_tool(env_name: &str, tool_name: &str, fallbacks: &[&str]) -> anyhow::Result<PathBuf> {
    if let Some(configured) = std::env::var_os(env_name).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(configured));
    }
    if let Some(tool) = find_in_path(tool_name) {
        return Ok(tool);
    }
    for fallback in fallbacks {
        let path = PathBuf::from(fallback);
        if path.is_file() {
            return Ok(path);
        }
    }
    anyhow::bail!(
        "{} not found; install it or set {}=/path/to/{}",
        tool_name,
        env_name,
        tool_name
    )
}

fn find_in_path(tool_name: &str) -> Option<PathBuf> {
    let path = Path::new(tool_name);
    if path.components().count() > 1 && path.is_file() {
        return Some(path.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(tool_name))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_reserves_metadata_space_and_rounds_up() {
        assert_eq!(growth_target_mib(8 * MIB, 1), Some(25));
        assert_eq!(growth_target_mib(8 * MIB, 200 * MIB), Some(228));
        assert_eq!(growth_target_mib(u64::MAX - MIB, MIB), None);
    }

    #[test]
    fn parse_stats_fields() {
        let text = "Block count: 4096\nFree blocks: 1234\nBlock size: 4096\n";
        assert_eq!(parse_stat(text, "Block size"), Some(4096));
        assert_eq!(parse_stat(text, "Free blocks"), Some(1234));
        assert_eq!(parse_stat(text, "Missing"), None);
    }
}

#[cfg(all(test, unix, feature = "host-image-tests"))]
mod image_tests {
    use tempfile::tempdir;

    use super::*;

    fn make_ext4(path: &Path, size: &str) {
        assert!(
            Command::new("truncate")
                .args(["-s", size])
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("mkfs.ext4")
                .args(["-q", "-F"])
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn ext4_space_reads_a_real_image() {
        let root = tempdir().unwrap();
        let image = root.path().join("rootfs.img");
        make_ext4(&image, "16M");

        let (block_size, free_blocks) = ext4_space(&image).unwrap();
        assert!(block_size > 0);
        assert!(free_blocks > 0);
    }

    #[test]
    fn ensure_free_space_grows_a_small_image() {
        let root = tempdir().unwrap();
        let image = root.path().join("rootfs.img");
        make_ext4(&image, "16M");

        let (block_size, free_blocks) = ext4_space(&image).unwrap();
        let required = block_size * free_blocks + 8 * MIB;
        let before = fs::metadata(&image).unwrap().len();

        ensure_rootfs_free_space(&image, required).unwrap();

        let after = fs::metadata(&image).unwrap().len();
        let (block_size, free_blocks) = ext4_space(&image).unwrap();
        assert!(after > before);
        assert!(block_size * free_blocks >= required);
    }

    #[test]
    fn ensure_free_space_keeps_an_image_that_already_fits() {
        let root = tempdir().unwrap();
        let image = root.path().join("rootfs.img");
        make_ext4(&image, "16M");
        let before = fs::metadata(&image).unwrap().len();

        ensure_rootfs_free_space(&image, MIB).unwrap();

        assert_eq!(fs::metadata(&image).unwrap().len(), before);
    }
}
