//! Rootfs image content extraction and overlay injection helpers.
//!
//! Main responsibilities:
//! - Use `debugfs` (under `fakeroot` when host ownership cannot be restored
//!   directly) to extract a rootfs image into a staging directory
//! - Write overlay files and directories back into a rootfs image
//! - Generate and execute `debugfs` scripts for image content updates
//!
//! Unlike [`super::qemu`], this file operates on the contents of the rootfs
//! image itself.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Context, bail, ensure};

use super::resize;
use crate::support::process::retry_text_file_busy;

/// Reads a text file from a rootfs image with `debugfs`.
///
/// Returns `Ok(None)` when the image is readable but the guest path does not
/// exist, allowing distro-specific files to be optional.
pub(crate) fn read_text_file(
    rootfs_img: &Path,
    guest_path: &str,
) -> anyhow::Result<Option<String>> {
    let Some(contents) = read_binary_file(rootfs_img, guest_path)? else {
        return Ok(None);
    };

    String::from_utf8(contents)
        .map(Some)
        .with_context(|| format!("{}:{guest_path} is not valid UTF-8", rootfs_img.display()))
}

/// Reads a binary file from a rootfs image with `debugfs`.
///
/// Returns `Ok(None)` when the image is readable but the guest path does not
/// exist.
pub(crate) fn read_binary_file(
    rootfs_img: &Path,
    guest_path: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    ensure!(
        guest_path.starts_with('/'),
        "guest path must be absolute: `{guest_path}`"
    );

    read_debugfs(rootfs_img, "cat", &debugfs_argument(guest_path)?)
}

// debugfs can exit zero after a failed lookup. Keep cat and stat on the
// same diagnostic contract, including for a successful zero-byte read.
fn read_debugfs(
    rootfs_img: &Path,
    operation: &str,
    quoted_guest_path: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let output = Command::new("debugfs")
        .env("LC_ALL", "C")
        .arg("-R")
        .arg(format!("{operation} {quoted_guest_path}"))
        .arg(rootfs_img)
        .output()
        .with_context(|| format!("failed to spawn debugfs for {}", rootfs_img.display()))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.success(),
        "debugfs {operation} {quoted_guest_path} failed in {} ({}): {}",
        rootfs_img.display(),
        output.status,
        stderr.trim()
    );
    if output.stdout.is_empty() {
        if stderr
            .trim_end()
            .ends_with(": File not found by ext2_lookup")
        {
            return Ok(None);
        }
        // Only cat can legitimately return no bytes with just the version banner.
        ensure!(
            operation == "cat" && stderr.lines().all(|line| line.starts_with("debugfs ")),
            "failed to {operation} {quoted_guest_path} in {}: {}",
            rootfs_img.display(),
            stderr.trim()
        );
    }
    Ok(Some(output.stdout))
}

/// Replaces one regular file inside a rootfs image with a host file.
pub(crate) fn replace_file(
    rootfs_img: &Path,
    guest_path: &str,
    source_path: &Path,
) -> anyhow::Result<()> {
    ensure!(
        guest_path.starts_with('/'),
        "guest path must be absolute: `{guest_path}`"
    );

    let commands = vec![
        format!("rm {}", debugfs_argument(guest_path)?),
        format!(
            "write {} {}",
            debugfs_path_argument(source_path)?,
            debugfs_argument(guest_path)?
        ),
    ];
    #[cfg(unix)]
    let commands = {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(source_path)
            .with_context(|| format!("failed to stat {}", source_path.display()))?
            .permissions()
            .mode();
        let mut commands = commands;
        commands.push(format!(
            "sif {} mode 0{mode:o}",
            debugfs_argument(guest_path)?
        ));
        commands
    };

    run_debugfs_script(
        rootfs_img,
        &commands,
        &format!(
            "failed to replace {guest_path} in {} with {}",
            rootfs_img.display(),
            source_path.display()
        ),
    )
}

/// Sets Linux ownership and permission bits on one directory in a rootfs image.
///
/// `debugfs` may report success after rejecting an individual command, so the
/// resulting inode metadata is read back before this helper returns.
pub(crate) fn set_directory_owner_and_mode(
    rootfs_img: &Path,
    guest_path: &str,
    uid: u32,
    gid: u32,
    mode: u32,
) -> anyhow::Result<()> {
    ensure!(
        guest_path.starts_with('/'),
        "guest path must be absolute: `{guest_path}`"
    );
    ensure!(
        mode & !0o7777 == 0,
        "directory mode contains non-permission bits: {mode:#o}"
    );

    let guest_path = debugfs_argument(guest_path)?;
    let inode_mode = 0o040000 | mode;
    let commands = [
        format!("sif {guest_path} uid {uid}"),
        format!("sif {guest_path} gid {gid}"),
        format!("sif {guest_path} mode 0{inode_mode:o}"),
    ];
    run_debugfs_script(
        rootfs_img,
        &commands,
        &format!(
            "failed to set ownership or mode for {guest_path} in {}",
            rootfs_img.display()
        ),
    )?;

    let metadata = read_inode_metadata(rootfs_img, &guest_path)?
        .with_context(|| format!("missing directory {guest_path} in {}", rootfs_img.display()))?;
    ensure!(
        metadata.file_type == "directory"
            && metadata.uid == uid
            && metadata.gid == gid
            && metadata.mode == mode,
        "inode metadata mismatch for {guest_path} in {}: expected directory uid={uid} gid={gid} \
         mode={mode:#o}, got {:?}",
        rootfs_img.display(),
        metadata
    );
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct InodeMetadata {
    file_type: String,
    uid: u32,
    gid: u32,
    mode: u32,
}

fn read_inode_metadata(
    rootfs_img: &Path,
    quoted_guest_path: &str,
) -> anyhow::Result<Option<InodeMetadata>> {
    let Some(contents) = read_debugfs(rootfs_img, "stat", quoted_guest_path)? else {
        return Ok(None);
    };

    let stdout = String::from_utf8(contents).with_context(|| {
        format!(
            "debugfs stat output for {quoted_guest_path} in {} is not UTF-8",
            rootfs_img.display()
        )
    })?;
    let type_line = stdout
        .lines()
        .find(|line| line.contains("Type:") && line.contains("Mode:"))
        .with_context(|| format!("debugfs stat output has no type/mode line: {stdout}"))?;
    let owner_line = stdout
        .lines()
        .find(|line| line.contains("User:") && line.contains("Group:"))
        .with_context(|| format!("debugfs stat output has no owner line: {stdout}"))?;

    let file_type = field_after(type_line, "Type:")?.to_string();
    let mode = u32::from_str_radix(field_after(type_line, "Mode:")?, 8)
        .with_context(|| format!("invalid inode mode in debugfs output: {type_line}"))?;
    let uid = field_after(owner_line, "User:")?
        .parse()
        .with_context(|| format!("invalid inode uid in debugfs output: {owner_line}"))?;
    let gid = field_after(owner_line, "Group:")?
        .parse()
        .with_context(|| format!("invalid inode gid in debugfs output: {owner_line}"))?;

    Ok(Some(InodeMetadata {
        file_type,
        uid,
        gid,
        mode,
    }))
}

fn field_after<'a>(line: &'a str, label: &str) -> anyhow::Result<&'a str> {
    line.split_once(label)
        .and_then(|(_, rest)| rest.split_ascii_whitespace().next())
        .with_context(|| format!("debugfs stat output is missing `{label}` value: {line}"))
}

/// Extracts the contents of a rootfs image into a host staging directory.
pub(crate) fn extract_rootfs(rootfs_img: &Path, output_dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    let fakeroot_program = current_process_requires_fakeroot().then_some(Path::new("fakeroot"));
    #[cfg(not(unix))]
    let fakeroot_program = None;

    RootfsExtraction {
        rootfs_img,
        output_dir,
        debugfs_program: Path::new("debugfs"),
        fakeroot_program,
    }
    .run()?;
    relativize_absolute_symlinks(output_dir)
}

/// A preselected rootfs extraction command.
///
/// `debugfs rdump` always attempts to restore inode ownership. Callers that
/// cannot safely perform those `chown` calls therefore run it inside
/// `fakeroot` before `debugfs` starts. If that wrapper reports success without
/// producing the tree, extraction is retried once directly after clearing the
/// incomplete output. On non-Linux Unix hosts no usable `fakeroot` exists —
/// the common packaging wraps `debugfs` in a shell shim that re-splits quoted
/// requests and exits 0 after failed extractions — so `debugfs` runs directly
/// and [`RootfsExtraction::run`] validates top-level completeness instead of
/// trusting the exit status alone.
struct RootfsExtraction<'a> {
    rootfs_img: &'a Path,
    output_dir: &'a Path,
    debugfs_program: &'a Path,
    fakeroot_program: Option<&'a Path>,
}

impl RootfsExtraction<'_> {
    fn run(&self) -> anyhow::Result<()> {
        self.run_with_output(Command::output)
    }

    fn run_with_output(
        &self,
        mut output: impl FnMut(&mut Command) -> io::Result<Output>,
    ) -> anyhow::Result<()> {
        let mut command = self.command();
        let rendered_command = format!("{command:?}");
        // A freshly published helper can still have a transient writable
        // reference. Retry only ETXTBSY before it starts, using the shared bound.
        let extraction_output =
            retry_text_file_busy(|| output(&mut command)).with_context(|| {
                if let Some(fakeroot) = self.fakeroot_program {
                    format!(
                        "failed to spawn fakeroot `{}`; rootfs extraction without full host \
                         ownership privileges requires fakeroot",
                        fakeroot.display()
                    )
                } else {
                    format!("failed to spawn debugfs for {}", self.rootfs_img.display())
                }
            })?;

        if extraction_output.status.success() {
            match self.validate_top_level_entries() {
                Ok(()) => return Ok(()),
                Err(validation_error) if self.fakeroot_program.is_some() => {
                    // Some fakeroot implementations report a successful
                    // debugfs invocation while suppressing the rdump writes.
                    // Retry once without the wrapper after removing the
                    // incomplete tree; otherwise the later tests see a
                    // misleading, partially populated sysroot.
                    eprintln!(
                        "rootfs extraction under fakeroot was incomplete: {validation_error}; \
                         retrying direct debugfs"
                    );
                    self.clear_output_dir()?;
                    let direct = RootfsExtraction {
                        rootfs_img: self.rootfs_img,
                        output_dir: self.output_dir,
                        debugfs_program: self.debugfs_program,
                        fakeroot_program: None,
                    };
                    return direct.run_with_output(Command::output).with_context(|| {
                        format!("fakeroot extraction failed: {validation_error}")
                    });
                }
                Err(error) => return Err(error),
            }
        }

        eprintln!("rootfs extraction command failed: {rendered_command}");
        io::stdout()
            .write_all(&extraction_output.stdout)
            .context("failed to replay rootfs extraction stdout")?;
        io::stderr()
            .write_all(&extraction_output.stderr)
            .context("failed to replay rootfs extraction stderr")?;
        bail!(
            "failed to extract {} into {}: command exited with status {}",
            self.rootfs_img.display(),
            self.output_dir.display(),
            extraction_output.status
        );
    }

    fn clear_output_dir(&self) -> anyhow::Result<()> {
        for entry in fs::read_dir(self.output_dir)
            .with_context(|| format!("failed to read {}", self.output_dir.display()))?
        {
            let path = entry?.path();
            let file_type = fs::symlink_metadata(&path)?.file_type();
            if file_type.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// Guards against extraction wrappers that report success without
    /// extracting: every top-level image entry must exist in the staging
    /// directory. Symlinks are checked with `symlink_metadata` because their
    /// targets have not been relativized yet.
    fn validate_top_level_entries(&self) -> anyhow::Result<()> {
        let mut command = self.request_command("ls -p /");
        let output = retry_text_file_busy(|| command.output()).with_context(|| {
            format!(
                "failed to list {} for extraction validation",
                self.rootfs_img.display()
            )
        })?;
        if !output.status.success() {
            bail!(
                "failed to list {} to validate extraction: debugfs exited with status {}",
                self.rootfs_img.display(),
                output.status
            );
        }

        let listing = String::from_utf8_lossy(&output.stdout);
        let mut entry_names = Vec::new();
        for line in listing
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            if let Some(name) = top_level_entry_name(line)? {
                entry_names.push(name);
            }
        }
        ensure!(
            !entry_names.is_empty(),
            "rootfs extraction into {} is invalid; debugfs listed no top-level entries",
            self.output_dir.display()
        );

        let missing: Vec<String> = entry_names
            .into_iter()
            .filter(|name| self.output_dir.join(name).symlink_metadata().is_err())
            .collect();
        ensure!(
            missing.is_empty(),
            "rootfs extraction into {} is incomplete; missing top-level entries: {}",
            self.output_dir.display(),
            missing.join(", ")
        );
        Ok(())
    }

    fn command(&self) -> Command {
        self.request_command(&format!("rdump / {}", self.output_dir.display()))
    }

    fn request_command(&self, request: &str) -> Command {
        let mut command = if let Some(fakeroot) = self.fakeroot_program {
            let mut command = Command::new(fakeroot);
            command.arg("--").arg(self.debugfs_program);
            command
        } else {
            Command::new(self.debugfs_program)
        };
        command.arg("-R").arg(request).arg(self.rootfs_img);
        command
    }
}

#[cfg(target_os = "linux")]
fn effective_uid() -> libc::uid_t {
    // SAFETY: `geteuid` has no arguments or caller-side safety preconditions.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn current_process_requires_fakeroot() -> bool {
    #[cfg(target_os = "linux")]
    {
        requires_fakeroot(
            effective_uid(),
            linux_id_map_is_full_identity("/proc/self/uid_map"),
            linux_id_map_is_full_identity("/proc/self/gid_map"),
            linux_has_effective_cap_chown(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Non-Linux hosts have no usable fakeroot: the common packaging is a
        // shell shim that re-splits quoted debugfs requests and exits 0 even
        // when nothing was extracted (reproduced with Homebrew fakeroot on
        // macOS). Wrapping would corrupt the extraction silently, so run
        // `debugfs` directly and rely on top-level validation instead.
        false
    }
}

/// Parses a `debugfs ls -p` line into the entry name. The format is
/// `/<inode>/<mode>/<uid>/<gid>/<name>/` for directories and appends a final
/// `/<size>/` segment for regular files, so the name is always the fifth
/// field. `.` and `..` are skipped.
fn top_level_entry_name(line: &str) -> anyhow::Result<Option<String>> {
    let fields: Vec<&str> = line.trim().split('/').filter(|f| !f.is_empty()).collect();
    let Some(name) = fields.get(4) else {
        bail!("malformed debugfs ls -p entry: `{line}`");
    };
    if name.is_empty() || *name == "." || *name == ".." {
        return Ok(None);
    }
    Ok(Some((*name).to_string()))
}

#[cfg(target_os = "linux")]
fn requires_fakeroot(
    effective_uid: libc::uid_t,
    full_uid_map: bool,
    full_gid_map: bool,
    has_effective_cap_chown: bool,
) -> bool {
    effective_uid != 0 || !full_uid_map || !full_gid_map || !has_effective_cap_chown
}

#[cfg(target_os = "linux")]
fn linux_id_map_is_full_identity(path: &str) -> bool {
    fs::read_to_string(path)
        .ok()
        .is_some_and(|contents| id_map_is_full_identity(&contents))
}

#[cfg(target_os = "linux")]
fn id_map_is_full_identity(contents: &str) -> bool {
    let mut lines = contents.lines().filter(|line| !line.trim().is_empty());
    let Some(line) = lines.next() else {
        return false;
    };
    if lines.next().is_some() {
        return false;
    }
    let fields = line
        .split_ascii_whitespace()
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>();
    matches!(fields.as_deref(), Ok([0, 0, 4_294_967_295]))
}

#[cfg(target_os = "linux")]
fn linux_has_effective_cap_chown() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .is_some_and(|status| status_has_effective_cap_chown(&status))
}

#[cfg(target_os = "linux")]
fn status_has_effective_cap_chown(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .is_some_and(|capabilities| capabilities & 1 != 0)
}

/// Rewrites absolute symlinks in an extracted staging root as equivalent
/// relative links.
///
/// `debugfs rdump` preserves the guest image's absolute symlink targets (for
/// example `/usr/lib/libz.so.1 -> /usr/lib/libz.so.1.3.2`). The staging root is
/// then used as a `qemu-user` sysroot with no chroot, where an absolute target
/// resolves against the host root and dangles, so dynamic loads such as apk's
/// `libz` fail. Relative targets resolve within the staging root and remain
/// valid both here and, after re-injection, inside the guest.
pub(crate) fn relativize_absolute_symlinks(root: &Path) -> anyhow::Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("failed to inspect {}", path.display()))?;
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_symlink() {
                continue;
            }
            let target = fs::read_link(&path)
                .with_context(|| format!("failed to read symlink {}", path.display()))?;
            let Ok(guest_target) = target.strip_prefix("/") else {
                continue;
            };
            let in_root = root.join(guest_target);
            let (Some(link_dir), true) = (path.parent(), in_root.exists()) else {
                continue;
            };
            let relative = relative_symlink_target(link_dir, &in_root);
            fs::remove_file(&path)
                .with_context(|| format!("failed to replace symlink {}", path.display()))?;
            std::os::unix::fs::symlink(&relative, &path).with_context(|| {
                format!(
                    "failed to relink {} -> {}",
                    path.display(),
                    relative.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Computes a path to `to` relative to `from_dir`; both are absolute host paths
/// sharing the staging-root prefix.
fn relative_symlink_target(from_dir: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from_dir.components().collect();
    let to: Vec<_> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut relative = PathBuf::new();
    for _ in shared..from.len() {
        relative.push("..");
    }
    for component in &to[shared..] {
        relative.push(component.as_os_str());
    }
    // A link to its own parent directory yields no components; `.` points there.
    if relative.as_os_str().is_empty() {
        relative.push(".");
    }
    relative
}

/// Grows `rootfs_img` so `overlay_dir` plus `reserve_bytes` fit after injection.
///
/// `inject_overlay` writes through `debugfs`; an ext4 image with too little
/// free space fails late, after the app's prebuild has already paid for
/// downloading or compiling its payload. Callers that know their runtime
/// needs (for example a guest package install) can pass them as a reserve.
pub(crate) fn ensure_overlay_fits(
    rootfs_img: &Path,
    overlay_dir: &Path,
    reserve_bytes: u64,
) -> anyhow::Result<()> {
    if !overlay_has_entries(overlay_dir)? {
        return Ok(());
    }
    let overlay_bytes = overlay_size_bytes(overlay_dir)?;
    let required = overlay_bytes.checked_add(reserve_bytes).ok_or_else(|| {
        anyhow::anyhow!(
            "overlay size plus reserve overflows for {}",
            overlay_dir.display()
        )
    })?;
    resize::ensure_rootfs_free_space(rootfs_img, required)
}

/// Estimates the ext4 space an overlay tree needs, rounding each entry up to a
/// 4 KiB block. The estimate is intentionally conservative: file contents plus
/// one block per directory and symlink is enough to keep the injection out of
/// ENOSPC without parsing ext4 metadata.
pub(crate) fn overlay_size_bytes(overlay_dir: &Path) -> anyhow::Result<u64> {
    fn walk(dir: &Path, total: &mut u64) -> anyhow::Result<()> {
        let entries =
            fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to read {}", dir.display()))?;
            let metadata = fs::symlink_metadata(entry.path())
                .with_context(|| format!("failed to inspect {}", entry.path().display()))?;
            let file_type = metadata.file_type();
            let block_bytes = if file_type.is_dir() {
                4096
            } else {
                metadata.len().div_ceil(4096).saturating_mul(4096)
            };
            *total = total.checked_add(block_bytes).ok_or_else(|| {
                anyhow::anyhow!("overlay size overflows while reading {}", dir.display())
            })?;
            if file_type.is_dir() {
                walk(&entry.path(), total)?;
            }
        }
        Ok(())
    }

    let mut total = 4096; // the overlay root's own directory block
    walk(overlay_dir, &mut total)?;
    Ok(total)
}

/// Injects an overlay directory tree into an existing rootfs image.
pub(crate) fn inject_overlay(rootfs_img: &Path, overlay_dir: &Path) -> anyhow::Result<()> {
    ensure!(
        overlay_has_entries(overlay_dir)?,
        "overlay injection source is empty: {}",
        overlay_dir.display()
    );

    let mut commands = Vec::new();
    collect_overlay_debugfs_commands(Some(rootfs_img), overlay_dir, Path::new(""), &mut commands)?;
    run_debugfs_script(
        rootfs_img,
        &commands,
        &format!(
            "failed to inject overlay {} into {}",
            overlay_dir.display(),
            rootfs_img.display()
        ),
    )?;
    // debugfs can exit successfully after an individual command failed. Make
    // the image durable and verify regular files and directories before
    // QEMU or a post-injection cache consumes it.
    fs::File::open(rootfs_img)
        .with_context(|| format!("failed to open {} for sync", rootfs_img.display()))?
        .sync_all()
        .with_context(|| format!("failed to sync injected image {}", rootfs_img.display()))?;
    verify_overlay_files_and_dirs(rootfs_img, overlay_dir, Path::new(""))
}

/// Returns whether an overlay directory contains at least one entry.
fn overlay_has_entries(overlay_dir: &Path) -> anyhow::Result<bool> {
    Ok(fs::read_dir(overlay_dir)
        .with_context(|| format!("failed to read {}", overlay_dir.display()))?
        .next()
        .is_some())
}

/// Converts an overlay directory tree into a sequence of `debugfs` commands.
/// Only probe below existing parents. A newly planned directory has no children yet.
fn collect_overlay_debugfs_commands(
    existing_parent_image: Option<&Path>,
    overlay_dir: &Path,
    relative_dir: &Path,
    commands: &mut Vec<String>,
) -> anyhow::Result<()> {
    let current_dir = if relative_dir.as_os_str().is_empty() {
        overlay_dir.to_path_buf()
    } else {
        overlay_dir.join(relative_dir)
    };
    let mut entries = fs::read_dir(&current_dir)
        .with_context(|| format!("failed to read {}", current_dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to read {}", current_dir.display()))?;
    entries.sort_by_key(|left| left.file_name());

    // First pass: directories and regular files (symlinks need their targets to
    // exist first, because debugfs `symlink` validates the target).
    for entry in &entries {
        let file_name = PathBuf::from(entry.file_name());
        let relative_path = relative_dir.join(&file_name);
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", entry.path().display()))?;

        if file_type.is_dir() {
            // With debugfs 1.47.0 even a failed mkdir can leave an orphan inode.
            let guest_path = debugfs_guest_path_argument(&relative_path)?;
            let child_image = if let Some(image) = existing_parent_image
                && let Some(metadata) = read_inode_metadata(image, &guest_path)?
            {
                ensure!(
                    metadata.file_type == "directory",
                    "overlay directory {guest_path} conflicts with {} in {}",
                    metadata.file_type,
                    image.display()
                );
                Some(image)
            } else {
                commands.push(format!("mkdir {guest_path}"));
                None
            };
            collect_overlay_debugfs_commands(child_image, overlay_dir, &relative_path, commands)?;
            continue;
        }

        if file_type.is_symlink() {
            // Defer symlinks to second pass
            continue;
        }

        ensure!(
            file_type.is_file(),
            "unsupported overlay entry `{}`; only regular files, directories, and symlinks are \
             supported",
            entry.path().display()
        );
        let guest_path = debugfs_guest_path_argument(&relative_path)?;
        commands.push(format!("rm {guest_path}"));
        commands.push(format!(
            "write {} {guest_path}",
            debugfs_path_argument(&entry.path())?
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = fs::metadata(entry.path())
                .with_context(|| format!("failed to stat {}", entry.path().display()))?;
            commands.push(format!(
                "sif {guest_path} mode 0{:o}",
                metadata.permissions().mode()
            ));
        }
    }

    // Second pass: symlinks (now all targets exist).
    // debugfs symlink syntax (v1.47.0): symlink <link_path> <target_content>
    // The 1st argument is where to create the symlink, the 2nd is what it
    // points to (contrary to the man page which swaps them).
    for entry in &entries {
        let file_name = PathBuf::from(entry.file_name());
        let relative_path = relative_dir.join(&file_name);
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", entry.path().display()))?;

        if file_type.is_symlink() {
            let host_target = fs::read_link(entry.path())
                .with_context(|| format!("failed to read symlink {}", entry.path().display()))?;
            // Convert relative symlink target to absolute guest path so the
            // resulting symlink resolves correctly from any CWD.
            let guest_filespec = if host_target.is_relative() {
                let guest_dir = Path::new("/").join(relative_dir);
                guest_dir.join(&host_target)
            } else {
                host_target.clone()
            };
            let guest_path = debugfs_guest_path_argument(&relative_path)?;
            commands.push(format!("rm {guest_path}"));
            commands.push(format!(
                "symlink {guest_path} {}",
                debugfs_path_argument(&guest_filespec)?
            ));
        }
    }

    Ok(())
}

fn verify_overlay_files_and_dirs(
    rootfs_img: &Path,
    overlay_dir: &Path,
    relative_dir: &Path,
) -> anyhow::Result<()> {
    let current_dir = overlay_dir.join(relative_dir);
    let mut entries = fs::read_dir(&current_dir)
        .with_context(|| format!("failed to read {}", current_dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to read {}", current_dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());

    let mut verified_child = false;
    for entry in entries {
        let relative_path = relative_dir.join(entry.file_name());
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", entry.path().display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            verify_overlay_files_and_dirs(rootfs_img, overlay_dir, &relative_path)?;
            verified_child = true;
            continue;
        }

        let host_contents = fs::read(entry.path())
            .with_context(|| format!("failed to read {}", entry.path().display()))?;
        let guest_path = overlay_guest_path(&relative_path)?;
        let image_contents = read_binary_file(rootfs_img, &guest_path)?.with_context(|| {
            format!(
                "overlay injection did not create {guest_path} in {}",
                rootfs_img.display()
            )
        })?;
        ensure!(
            image_contents == host_contents,
            "overlay injection content mismatch for {guest_path} in {}",
            rootfs_img.display()
        );
        // Empty stdout alone cannot prove that the requested file exists.
        if host_contents.is_empty() {
            ensure!(
                read_inode_metadata(rootfs_img, &debugfs_argument(&guest_path)?)?
                    .is_some_and(|metadata| metadata.file_type == "regular"),
                "overlay injection did not create regular file {guest_path} in {}",
                rootfs_img.display()
            );
        }
        verified_child = true;
    }

    // Empty and symlink-only directories have no child readback to expose a failed mkdir.
    if !relative_dir.as_os_str().is_empty() && !verified_child {
        let guest_path = debugfs_guest_path_argument(relative_dir)?;
        ensure!(
            read_inode_metadata(rootfs_img, &guest_path)?
                .is_some_and(|metadata| metadata.file_type == "directory"),
            "overlay injection did not create directory {guest_path} in {}",
            rootfs_img.display()
        );
    }
    Ok(())
}

fn debugfs_guest_path_argument(relative_path: &Path) -> anyhow::Result<String> {
    debugfs_argument(&overlay_guest_path(relative_path)?)
}

fn overlay_guest_path(relative_path: &Path) -> anyhow::Result<String> {
    let relative_path = relative_path.to_str().with_context(|| {
        format!(
            "overlay guest path is not valid UTF-8: {}",
            relative_path.display()
        )
    })?;
    Ok(format!("/{relative_path}"))
}

fn debugfs_path_argument(path: &Path) -> anyhow::Result<String> {
    let path = path
        .to_str()
        .with_context(|| format!("debugfs path is not valid UTF-8: {}", path.display()))?;
    debugfs_argument(path)
}

fn debugfs_argument(argument: &str) -> anyhow::Result<String> {
    ensure!(
        !argument.contains(['\0', '\n', '\r']),
        "debugfs argument contains an unsupported control character"
    );
    Ok(format!(
        "\"{}\"",
        argument.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Executes a generated `debugfs` script against a writable rootfs image.
fn run_debugfs_script(
    rootfs_img: &Path,
    commands: &[String],
    context_message: &str,
) -> anyhow::Result<()> {
    eprintln!("debugfs -w {}", rootfs_img.display());
    let mut child = Command::new("debugfs")
        .arg("-w")
        .arg(rootfs_img)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("failed to spawn debugfs for {}", rootfs_img.display()))?;

    {
        let mut stdin = child.stdin.take().context("failed to open debugfs stdin")?;
        for command in commands {
            writeln!(stdin, "{command}").context("failed to write debugfs command")?;
        }
        writeln!(stdin, "quit").context("failed to finalize debugfs script")?;
    }

    let status = child.wait().context("failed to wait for debugfs")?;

    if status.success() {
        Ok(())
    } else {
        bail!("{context_message}: debugfs exited with status {status}");
    }
}

#[cfg(test)]
mod tests {
    use std::{env, fs, path::Path};

    use tempfile::tempdir;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn overlay_size_rounds_entries_up_to_blocks() {
        let root = tempdir().unwrap();
        let overlay_dir = root.path().join("overlay");
        fs::create_dir(&overlay_dir).unwrap();
        fs::write(overlay_dir.join("tiny"), b"x").unwrap();

        let size = overlay_size_bytes(&overlay_dir).unwrap();
        assert_eq!(size % 4096, 0);
        assert!(size >= 2 * 4096, "root and file blocks must both count");
    }

    #[cfg(unix)]
    #[test]
    fn overlay_preserves_path_boundaries_in_debugfs_commands() {
        let root = tempdir().unwrap();
        let dir = root.path().join("overlay files");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("test file"), b"x").unwrap();
        let mut commands = Vec::new();
        collect_overlay_debugfs_commands(None, &dir, Path::new(""), &mut commands).unwrap();
        assert!(commands.contains(&format!(
            r#"write "{}/test file" "/test file""#,
            dir.display()
        )));
        fs::write(dir.join("invalid\nname"), b"x").unwrap();
        assert!(
            collect_overlay_debugfs_commands(None, &dir, Path::new(""), &mut commands).is_err()
        );
    }

    #[cfg(all(unix, feature = "host-image-tests"))]
    mod image_tests {
        use super::*;

        #[test]
        fn overlay_injection_handles_host_paths_with_spaces() {
            let root = tempdir().unwrap();
            let rootfs_img = root.path().join("rootfs.img");
            let truncate_status = Command::new("truncate")
                .args(["-s", "16M"])
                .arg(&rootfs_img)
                .status()
                .unwrap();
            assert!(truncate_status.success());
            let mkfs_status = Command::new("mkfs.ext4")
                .args(["-q", "-F", "-b", "4096", "-N", "16"])
                .arg(&rootfs_img)
                .status()
                .unwrap();
            assert!(mkfs_status.success());

            let overlay_dir = root.path().join("overlay source");
            let subdir = overlay_dir.join("guest dir");
            fs::create_dir_all(subdir.join("empty")).unwrap();
            fs::write(subdir.join("zero"), b"").unwrap();
            for payload in ["injected payload", "replacement"] {
                fs::write(subdir.join("payload file.bin"), payload).unwrap();
                inject_overlay(&rootfs_img, &overlay_dir).unwrap();
                assert_eq!(
                    read_binary_file(&rootfs_img, "/guest dir/payload file.bin").unwrap(),
                    Some(payload.as_bytes().to_vec())
                );
            }

            assert_eq!(
                read_binary_file(&rootfs_img, "/guest dir/zero").unwrap(),
                Some(Vec::new())
            );

            // Reading back the replacement alone cannot detect orphaned directory inodes.
            let status = Command::new("e2fsck")
                .arg("-fn")
                .arg(&rootfs_img)
                .status()
                .unwrap();
            assert!(status.success(), "inconsistent overlay image: {status}");

            // The filesystem has only 16 inodes in total, some already in use.
            // A symlink-only directory has no regular file to expose a failed mkdir.
            let links = root.path().join("links");
            for i in 0..16 {
                let dir = links.join(format!("sbin-{i}"));
                fs::create_dir_all(&dir).unwrap();
                std::os::unix::fs::symlink("/bin/busybox", dir.join("init")).unwrap();
            }
            let error = inject_overlay(&rootfs_img, &links).unwrap_err();
            assert!(error.to_string().contains("/sbin-"), "{error:#}");

            let overflow = root.path().join("empty directories");
            for i in 0..16 {
                fs::create_dir_all(overflow.join(format!("level-{i}"))).unwrap();
            }
            let error = inject_overlay(&rootfs_img, &overflow).unwrap_err();
            assert!(error.to_string().contains("/level-"), "{error:#}");

            // No inodes remain. Missing empty files must not compare equal to zero bytes.
            let files = root.path().join("files");
            fs::create_dir(&files).unwrap();
            fs::write(files.join("empty-file"), b"").unwrap();
            let error = inject_overlay(&rootfs_img, &files).unwrap_err();
            assert!(error.to_string().contains("/empty-file"), "{error:#}");
        }

        #[test]
        fn ensure_overlay_fits_grows_the_image_before_injection() {
            let root = tempdir().unwrap();
            let rootfs_img = root.path().join("rootfs.img");
            assert!(
                Command::new("truncate")
                    .args(["-s", "16M"])
                    .arg(&rootfs_img)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("mkfs.ext4")
                    .args(["-q", "-F"])
                    .arg(&rootfs_img)
                    .status()
                    .unwrap()
                    .success()
            );

            let overlay_dir = root.path().join("overlay");
            fs::create_dir(&overlay_dir).unwrap();
            let payload = vec![0x5a; 12 * 1024 * 1024];
            fs::write(overlay_dir.join("libgallium.so"), &payload).unwrap();

            ensure_overlay_fits(&rootfs_img, &overlay_dir, 8 * 1024 * 1024).unwrap();
            inject_overlay(&rootfs_img, &overlay_dir).unwrap();

            let injected = read_binary_file(&rootfs_img, "/libgallium.so")
                .unwrap()
                .unwrap();
            assert_eq!(injected.len(), payload.len());
            assert_eq!(injected.first(), Some(&0x5a));
            assert_eq!(injected.last(), Some(&0x5a));
        }
    }

    #[cfg(unix)]
    #[test]
    fn silent_empty_extraction_fails_top_level_validation() {
        let root = executable_helper_tempdir();
        let debugfs = root.path().join("debugfs");
        // Simulates a wrapper that reports success without extracting: `rdump`
        // exits 0 and writes nothing, while `ls -p /` still lists image entries.
        write_executable(
            &debugfs,
            "#!/bin/sh\ncase \"${2:-}\" in\nrdump*) exit 0 ;;\n*ls*-p*) printf '%s\\n' \
             '/2/040755/0/0/etc//' '/2/040755/0/0/usr//' ;;\n*) exit 0 ;;\nesac\n",
        );

        let output_dir = root.path().join("staging");
        fs::create_dir(&output_dir).unwrap();
        let error = RootfsExtraction {
            rootfs_img: Path::new("rootfs.img"),
            output_dir: &output_dir,
            debugfs_program: &debugfs,
            fakeroot_program: None,
        }
        .run()
        .unwrap_err();

        let message = error.to_string();
        assert!(
            message.contains("missing top-level entries"),
            "unexpected error: {message}"
        );
        assert!(message.contains("etc"), "unexpected error: {message}");
    }

    #[cfg(unix)]
    #[test]
    fn complete_extraction_passes_top_level_validation() {
        let root = executable_helper_tempdir();
        let debugfs = root.path().join("debugfs");
        let staging = root.path().join("staging");
        fs::create_dir_all(staging.join("etc")).unwrap();
        fs::create_dir(staging.join("lost+found")).unwrap();
        fs::write(staging.join(".ash_history"), b"").unwrap();
        write_executable(
            &debugfs,
            "#!/bin/sh\ncase \"${2:-}\" in\nrdump*) exit 0 ;;\n*ls*-p*) printf '%s\\n' \
             '/2/040755/0/0/etc//' '/11/040700/0/0/lost+found//' \
             '/12/100600/0/0/.ash_history/532/' ;;\n*) exit 0 ;;\nesac\n",
        );

        RootfsExtraction {
            rootfs_img: Path::new("rootfs.img"),
            output_dir: &staging,
            debugfs_program: &debugfs,
            fakeroot_program: None,
        }
        .run()
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn top_level_entry_parser_matches_debugfs_ls_p_shapes() {
        // Directories: `/inode/mode/uid/gid/name//`.
        assert_eq!(
            top_level_entry_name("/11/040700/0/0/lost+found//")
                .unwrap()
                .as_deref(),
            Some("lost+found")
        );
        // Regular files: `/inode/mode/uid/gid/name/<size>/`.
        assert_eq!(
            top_level_entry_name("/12/100600/0/0/.ash_history/532/")
                .unwrap()
                .as_deref(),
            Some(".ash_history")
        );
        assert!(top_level_entry_name("/2/040755/0/0/.//").unwrap().is_none());
        assert!(
            top_level_entry_name("/2/040755/0/0/..//")
                .unwrap()
                .is_none()
        );
        assert!(top_level_entry_name("/2/040755").is_err());
    }

    #[cfg(target_os = "macos")]
    #[cfg(unix)]
    #[test]
    fn missing_fakeroot_fails_before_debugfs_starts() {
        let root = tempdir().unwrap();
        let debugfs = root.path().join("debugfs");
        let marker = root.path().join("debugfs-started");
        write_executable(
            &debugfs,
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        );

        let output_dir = root.path().join("staging");
        fs::create_dir(&output_dir).unwrap();
        let error = RootfsExtraction {
            rootfs_img: Path::new("rootfs.img"),
            output_dir: &output_dir,
            debugfs_program: &debugfs,
            fakeroot_program: Some(&root.path().join("missing-fakeroot")),
        }
        .run()
        .unwrap_err();

        assert!(
            error.to_string().contains("failed to spawn fakeroot"),
            "unexpected error: {error:#}"
        );
        assert!(!marker.exists(), "debugfs must not run without fakeroot");
    }

    #[cfg(target_os = "linux")]
    #[cfg(target_os = "linux")]
    #[cfg(target_os = "linux")]
    #[cfg(target_os = "linux")]
    #[cfg(unix)]
    fn executable_helper_tempdir() -> tempfile::TempDir {
        let test_binary = env::current_exe().expect("test binary path must be available");
        let test_binary_dir = test_binary
            .parent()
            .expect("test binary path must have a parent directory");

        tempfile::Builder::new()
            .prefix("axbuild-rootfs-test-")
            .tempdir_in(test_binary_dir)
            .expect("test binary directory must accept temporary helper scripts")
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;

        let mut staged_name = path
            .file_name()
            .expect("executable helper path must have a file name")
            .to_os_string();
        staged_name.push(".publishing");
        let staged_path = path.with_file_name(staged_name);

        fs::write(&staged_path, contents).unwrap();
        fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o755)).unwrap();
        // Replace the destination inode so writers of the old helper cannot
        // block execution of the new one. This does not prevent concurrent
        // children from inheriting a writer of the staged inode before close.
        fs::rename(staged_path, path).unwrap();
    }
}
