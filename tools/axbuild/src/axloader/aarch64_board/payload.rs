//! Payload loading, validation, and host-side device-tree overlay merging
//! for remote AArch64 board runs.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, ensure};
use httpboot_protocol::MAX_HTTP_BOOT_INITRAMFS_BYTES;
use regex::Regex;
use tempfile::TempDir;

use super::ArgsTestBoard;

/// Maximum device tree blob size in bytes accepted by HTTP v7 and session fetch.
pub(super) const MAX_HTTP_BOOT_DTB_BYTES: usize = 2 * 1024 * 1024;
/// Maximum uncompressed AArch64 direct-boot kernel Image size in bytes.
pub(super) const MAX_ARM64_KERNEL_BYTES: usize = 128 * 1024 * 1024;

const ARM64_IMAGE_HEADER_SIZE: usize = 64;
const ARM64_IMAGE_MAGIC: u32 = 0x644d_5241;
const ARM64_IMAGE_ALIGNMENT: u64 = 2 * 1024 * 1024;
const ARM64_PAGE_SIZE: u64 = 4096;
const ARM64_FLAG_BE: u64 = 1 << 0;
const ARM64_FLAG_PAGE_SIZE_SHIFT: u32 = 1;
const ARM64_FLAG_PAGE_SIZE_MASK: u64 = 0b11 << ARM64_FLAG_PAGE_SIZE_SHIFT;
const ARM64_FLAG_PAGE_SIZE_4K: u64 = 1;
const ARM64_FLAG_PHYS_PLACEMENT_ANY: u64 = 1 << 3;
const FDT_HEADER_SIZE: usize = 40;
const FDT_MAGIC: u32 = 0xd00d_feed;
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Payload bytes and verification mode prepared for a board run.
pub(super) struct PreparedPayload {
    pub(super) kernel: Vec<u8>,
    pub(super) dtb: Option<Vec<u8>>,
    pub(super) initramfs: Option<Vec<u8>>,
    pub(super) mode: PayloadMode,
}

/// Verification and command-line mode for the second-stage kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PayloadMode {
    /// Built-in `arceos-helloworld` smoke payload with strict `run_id` and `Hello, world!` proof.
    BuiltinHello,
    /// Caller-supplied uncompressed AArch64 `Image` with verbatim optional cmdline and regex.
    Custom {
        cmdline: Option<String>,
        success_regex: String,
    },
}

/// Validate CLI flag combinations before acquiring a board lease or building artifacts.
pub(super) fn validate_board_payload_args(args: &ArgsTestBoard) -> anyhow::Result<()> {
    if args.kernel.is_none() {
        ensure!(
            args.target_dtb.is_none()
                && args.overlays.is_empty()
                && args.initramfs.is_none()
                && args.cmdline.is_none()
                && args.success_regex.is_none(),
            "--target-dtb, --overlay, --initramfs, --cmdline, and --success-regex require --kernel"
        );
        return Ok(());
    }
    let success_regex = args
        .success_regex
        .as_deref()
        .filter(|value| !value.is_empty())
        .context("--kernel requires a non-empty --success-regex")?;
    Regex::new(success_regex)
        .with_context(|| format!("invalid --success-regex `{success_regex}`"))?;
    ensure!(
        args.overlays.is_empty() || args.target_dtb.is_some(),
        "--overlay requires --target-dtb"
    );
    if let Some(cmdline) = args.cmdline.as_deref() {
        ensure!(
            httpboot_protocol::valid_host_cmdline(cmdline),
            "--cmdline exceeds protocol bounds or contains invalid characters"
        );
    }
    Ok(())
}

/// Load and validate a caller-supplied AArch64 `Image` and its optional companions.
pub(super) fn prepare_custom_payload(args: &ArgsTestBoard) -> anyhow::Result<PreparedPayload> {
    validate_board_payload_args(args)?;
    let kernel_path = args
        .kernel
        .as_deref()
        .context("missing --kernel path for custom payload")?;
    let kernel_meta = fs::metadata(kernel_path)
        .with_context(|| format!("failed to stat kernel image {}", kernel_path.display()))?;
    validate_kernel_size(kernel_meta.len(), kernel_path)?;
    let kernel = fs::read(kernel_path)
        .with_context(|| format!("failed to read kernel image {}", kernel_path.display()))?;
    validate_raw_arm64_image(&kernel, kernel_path)?;

    let dtb = match args.target_dtb.as_deref() {
        Some(dtb_path) => {
            ensure!(
                dtb_path.is_file(),
                "target DTB file does not exist: {}",
                dtb_path.display()
            );
            let bytes = if args.overlays.is_empty() {
                fs::read(dtb_path)
                    .with_context(|| format!("failed to read target DTB {}", dtb_path.display()))?
            } else {
                apply_dt_overlays(dtb_path, &args.overlays)?
            };
            validate_dtb_bytes(&bytes, dtb_path)?;
            Some(bytes)
        }
        None => None,
    };

    let initramfs = match args.initramfs.as_deref() {
        Some(initramfs_path) => {
            let bytes = fs::read(initramfs_path).with_context(|| {
                format!("failed to read initramfs {}", initramfs_path.display())
            })?;
            ensure!(
                !bytes.is_empty(),
                "initramfs file is empty: {}",
                initramfs_path.display()
            );
            ensure!(
                bytes.len() <= MAX_HTTP_BOOT_INITRAMFS_BYTES,
                "initramfs {} ({} bytes) exceeds limit ({MAX_HTTP_BOOT_INITRAMFS_BYTES} bytes)",
                initramfs_path.display(),
                bytes.len()
            );
            Some(bytes)
        }
        None => None,
    };

    let cmdline = args
        .cmdline
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let success_regex = args
        .success_regex
        .clone()
        .context("--kernel requires --success-regex")?;
    Ok(PreparedPayload {
        kernel,
        dtb,
        initramfs,
        mode: PayloadMode::Custom {
            cmdline,
            success_regex,
        },
    })
}

/// Validate that a direct-boot AArch64 kernel payload fits the 128 MiB host limit.
pub(super) fn validate_kernel_size(len: u64, path: &Path) -> anyhow::Result<()> {
    ensure!(
        len <= MAX_ARM64_KERNEL_BYTES as u64,
        "{}: AArch64 Image ({len} bytes) exceeds direct-boot limit ({MAX_ARM64_KERNEL_BYTES} \
         bytes)",
        path.display()
    );
    Ok(())
}

/// Validate that `image` matches an uncompressed relocatable little-endian AArch64 `Image`.
pub(super) fn validate_raw_arm64_image(image: &[u8], path: &Path) -> anyhow::Result<()> {
    validate_kernel_size(image.len() as u64, path)?;
    ensure!(
        !image.starts_with(&ELF_MAGIC),
        "{}: expected raw uncompressed AArch64 Image, found ELF executable",
        path.display()
    );
    ensure!(
        !image.starts_with(&GZIP_MAGIC),
        "{}: expected raw uncompressed AArch64 Image, found gzip-compressed payload",
        path.display()
    );
    ensure!(
        image.len() >= ARM64_IMAGE_HEADER_SIZE,
        "{}: AArch64 Image is shorter than the {ARM64_IMAGE_HEADER_SIZE}-byte header",
        path.display()
    );
    let code0 = read_le_u32(image, 0x00, path)?;
    let code1 = read_le_u32(image, 0x04, path)?;
    let text_offset = read_le_u64(image, 0x08, path)?;
    let image_size = read_le_u64(image, 0x10, path)?;
    let flags = read_le_u64(image, 0x18, path)?;
    let magic = read_le_u32(image, 0x38, path)?;

    ensure!(
        magic == ARM64_IMAGE_MAGIC,
        "{}: invalid AArch64 Image magic",
        path.display()
    );
    ensure!(
        code0 != 0 || code1 != 0,
        "{}: AArch64 Image entry instructions are both zero",
        path.display()
    );
    ensure!(
        flags & ARM64_FLAG_BE == 0,
        "{}: big-endian AArch64 Image is not supported",
        path.display()
    );
    let page_size = (flags & ARM64_FLAG_PAGE_SIZE_MASK) >> ARM64_FLAG_PAGE_SIZE_SHIFT;
    ensure!(
        page_size == 0 || page_size == ARM64_FLAG_PAGE_SIZE_4K,
        "{}: AArch64 Image requires an unsupported page size",
        path.display()
    );
    ensure!(
        flags & ARM64_FLAG_PHYS_PLACEMENT_ANY != 0,
        "{}: AArch64 Image is not relocatable (FLAG_ANY_MEM is clear)",
        path.display()
    );
    ensure!(
        image_size != 0 && image_size >= image.len() as u64,
        "{}: AArch64 Image declares invalid image_size {image_size} for {} bytes",
        path.display(),
        image.len()
    );
    ensure!(
        text_offset < ARM64_IMAGE_ALIGNMENT && text_offset.is_multiple_of(ARM64_PAGE_SIZE),
        "{}: AArch64 Image text_offset {text_offset:#x} is unaligned or >= 2 MiB",
        path.display()
    );
    Ok(())
}

/// Validate FDT header magic, total size bounds, and protocol byte limit.
pub(super) fn validate_dtb_bytes(bytes: &[u8], path: &Path) -> anyhow::Result<()> {
    ensure!(
        bytes.len() >= FDT_HEADER_SIZE,
        "{}: DTB is shorter than the {FDT_HEADER_SIZE}-byte FDT header",
        path.display()
    );
    ensure!(
        bytes.len() <= MAX_HTTP_BOOT_DTB_BYTES,
        "{}: DTB ({} bytes) exceeds limit ({MAX_HTTP_BOOT_DTB_BYTES} bytes)",
        path.display(),
        bytes.len()
    );
    let magic = u32::from_be_bytes(
        bytes[..4]
            .try_into()
            .expect("header length already checked"),
    );
    ensure!(
        magic == FDT_MAGIC,
        "{}: invalid DTB magic {magic:#010x}",
        path.display()
    );
    let total_size = u32::from_be_bytes(
        bytes[4..8]
            .try_into()
            .expect("header length already checked"),
    );
    let total_size = usize::try_from(total_size).context("DTB totalsize overflows usize")?;
    ensure!(
        (FDT_HEADER_SIZE..=bytes.len()).contains(&total_size),
        "{}: invalid DTB totalsize {total_size} for {} bytes",
        path.display(),
        bytes.len()
    );
    Ok(())
}

/// Build ordered `fdtoverlay` arguments applying each overlay onto `base_dtb`.
pub(super) fn build_fdtoverlay_args(
    base_dtb: &Path,
    output_dtb: &Path,
    overlays: &[PathBuf],
) -> Vec<OsString> {
    let mut args = Vec::with_capacity(4 + overlays.len());
    args.push(OsString::from("-i"));
    args.push(base_dtb.as_os_str().to_owned());
    args.push(OsString::from("-o"));
    args.push(output_dtb.as_os_str().to_owned());
    for overlay in overlays {
        args.push(overlay.as_os_str().to_owned());
    }
    args
}

fn apply_dt_overlays(base_dtb: &Path, overlays: &[PathBuf]) -> anyhow::Result<Vec<u8>> {
    for overlay in overlays {
        ensure!(
            overlay.is_file(),
            "device tree overlay file does not exist: {}",
            overlay.display()
        );
    }
    let temp = TempDir::new().context("failed to create temporary directory for fdtoverlay")?;
    let output_dtb = temp.path().join("merged.dtb");
    let args = build_fdtoverlay_args(base_dtb, &output_dtb, overlays);
    let output = Command::new("fdtoverlay")
        .args(&args)
        .output()
        .context("failed to execute `fdtoverlay` (install device-tree-compiler)")?;
    ensure!(
        output.status.success(),
        "`fdtoverlay` failed with status {}: stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    fs::read(&output_dtb)
        .with_context(|| format!("failed to read merged DTB from {}", output_dtb.display()))
}

fn read_le_u32(bytes: &[u8], offset: usize, path: &Path) -> anyhow::Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .with_context(|| format!("{}: truncated AArch64 Image header", path.display()))?;
    Ok(u32::from_le_bytes(
        slice.try_into().expect("slice length is 4"),
    ))
}

fn read_le_u64(bytes: &[u8], offset: usize, path: &Path) -> anyhow::Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .with_context(|| format!("{}: truncated AArch64 Image header", path.display()))?;
    Ok(u64::from_le_bytes(
        slice.try_into().expect("slice length is 8"),
    ))
}
