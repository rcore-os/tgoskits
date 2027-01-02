//! Starry-specific rootfs orchestration for run and test flows.
//!
//! Main responsibilities:
//! - Resolve and prepare the default managed rootfs used by Starry targets
//! - Patch QEMU configs so Starry boots with the expected rootfs image

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};
use clap::Args;
use ostool::{build::config::Cargo, run::qemu::QemuConfig};

use super::{Starry, apk, build};
pub use crate::rootfs::qemu::RootfsWritePolicy;
pub(crate) use crate::rootfs::qemu::{RootfsPatchMode, RootfsPatchOptions, patch_rootfs};
use crate::{
    context::{DEFAULT_STARRY_ARCH, ResolvedStarryRequest, starry_target_for_arch_checked},
    execution::qemu as qemu_test,
    image::{config::ImageConfig, spec::ImageSpecRef, storage::Storage},
    rootfs::inject,
    support::download::{PathLock, acquire_path_lock, is_download_error},
};

#[derive(Args)]
pub struct ArgsRootfs {
    #[arg(long)]
    pub arch: Option<String>,
}

pub(crate) async fn rootfs(starry: &mut Starry, args: ArgsRootfs) -> anyhow::Result<()> {
    let arch = args.arch.unwrap_or_else(|| DEFAULT_STARRY_ARCH.to_string());
    let target = starry_target_for_arch_checked(&arch)?.to_string();
    let disk_img = ensure_rootfs_in_tmp_dir(
        starry.app.workspace_root(),
        starry.app.target_dir(),
        &arch,
        &target,
    )
    .await?;
    println!("rootfs ready at {}", disk_img.display());
    Ok(())
}

pub(crate) async fn ensure_quick_start_qemu_rootfs(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
) -> anyhow::Result<PathBuf> {
    let target = starry_target_for_arch_checked(arch)?.to_string();
    ensure_rootfs_in_tmp_dir(workspace_root, target_dir, arch, &target).await
}

pub(crate) async fn qemu_with_explicit_rootfs(
    starry: &mut Starry,
    request: ResolvedStarryRequest,
    rootfs: PathBuf,
    write_policy: RootfsWritePolicy,
) -> anyhow::Result<()> {
    let rootfs = crate::image::storage::resolve_explicit_rootfs(
        starry.app.workspace_root(),
        starry.app.target_dir(),
        &request.arch,
        rootfs,
    )?;
    ensure_qemu_rootfs_ready(
        &request,
        starry.app.workspace_root(),
        starry.app.target_dir(),
        Some(&rootfs),
    )
    .await?;
    starry.app.set_debug_mode(request.debug)?;
    let cargo = build::load_cargo_config(&request, starry.app.workspace_context())?;
    let qemu =
        load_patched_qemu_config(starry, &request, &cargo, Some(&rootfs), false, write_policy)
            .await?;
    starry.run_qemu_artifact(&request, cargo, qemu).await
}

pub(crate) async fn qemu(
    starry: &mut Starry,
    request: ResolvedStarryRequest,
    write_policy: RootfsWritePolicy,
) -> anyhow::Result<()> {
    starry.app.set_debug_mode(request.debug)?;
    let cargo = build::load_cargo_config(&request, starry.app.workspace_context())?;
    let mut qemu =
        load_patched_qemu_config(starry, &request, &cargo, None, false, write_policy).await?;
    if !diskless_explicit_qemu(&qemu, request.qemu_config.is_some()) {
        ensure_qemu_rootfs_ready(
            &request,
            starry.app.workspace_root(),
            starry.app.target_dir(),
            None,
        )
        .await?;
        patch_qemu_rootfs(
            &mut qemu,
            &request,
            starry.app.workspace_root(),
            starry.app.target_dir(),
            None,
            rootfs_patch_mode(&cargo),
            write_policy,
        )?;
    }
    starry.run_qemu_artifact(&request, cargo, qemu).await
}

fn diskless_explicit_qemu(qemu: &QemuConfig, explicit_config: bool) -> bool {
    explicit_config && crate::rootfs::qemu::host_initramfs_without_rootfs_drive(qemu)
}

pub(crate) async fn load_patched_qemu_config(
    starry: &mut Starry,
    request: &ResolvedStarryRequest,
    cargo: &Cargo,
    explicit_rootfs: Option<&Path>,
    apply_default_args: bool,
    write_policy: RootfsWritePolicy,
) -> anyhow::Result<QemuConfig> {
    let mut qemu = match request.qemu_config.as_deref() {
        Some(path) => {
            starry
                .app
                .read_qemu_config_from_path_for_cargo(cargo, path)
                .await?
        }
        None => {
            let path = super::default_qemu_config_template_path(
                starry.app.workspace_root(),
                &request.arch,
            );
            starry
                .app
                .read_qemu_config_from_path_for_cargo(cargo, &path)
                .await?
        }
    };

    let mode = rootfs_patch_mode(cargo);
    if let Some(rootfs) = explicit_rootfs {
        patch_qemu_rootfs_path_with_mode(&mut qemu, rootfs, mode, write_policy)?;
    } else if apply_default_args {
        patch_qemu_rootfs(
            &mut qemu,
            request,
            starry.app.workspace_root(),
            starry.app.target_dir(),
            None,
            mode,
            write_policy,
        )?;
    }
    qemu_test::apply_smp_qemu_arg(&mut qemu, request.smp);

    Ok(qemu)
}

const APK_REPOSITORIES_PATH: &str = "/etc/apk/repositories";
const QEMU_SLIRP_RESOLV_CONF: &str = "nameserver 10.0.2.3\n";
const EXT_SUPER_MAGIC_OFFSET: u64 = 1080;
const EXT_SUPER_MAGIC: [u8; 2] = [0x53, 0xef];
const EXT_FEATURE_INCOMPAT_OFFSET: u64 = 1120;
const EXT_FEATURE_INCOMPAT_RECOVER: u32 = 0x4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootfsPreparationPolicy {
    ManagedDefault,
    DefaultAppBeforeWrite,
}

/// Ensures the default managed rootfs for a Starry arch/target is available.
pub(crate) async fn ensure_rootfs_in_tmp_dir(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    target: &str,
) -> anyhow::Result<PathBuf> {
    let config = ImageConfig::read_config(workspace_root, target_dir)?;
    ensure_rootfs_with_config(workspace_root, arch, target, &config).await
}

/// Prepares the default Alpine image in the caller's selected image storage.
pub(crate) async fn ensure_rootfs_with_config(
    workspace_root: &Path,
    arch: &str,
    target: &str,
    config: &ImageConfig,
) -> anyhow::Result<PathBuf> {
    let (rootfs, image_lock) = pull_locked_rootfs(workspace_root, arch, target, config).await?;
    let workspace_root = workspace_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // Retain the lock in the blocking task even if its async caller is cancelled.
        let _lock = image_lock;
        prepare_managed_rootfs_image(&workspace_root, &rootfs)?;
        Ok(rootfs)
    })
    .await
    .context("OpenRC rootfs preparation task failed")?
}

/// Acquire the managed image without applying per-run settings. Hold the lock
/// until the caller has either configured the shared image or copied it.
pub(crate) async fn pull_locked_rootfs(
    workspace_root: &Path,
    arch: &str,
    target: &str,
    config: &ImageConfig,
) -> anyhow::Result<(PathBuf, PathLock)> {
    pull_locked_rootfs_with_policy(
        workspace_root,
        arch,
        target,
        config,
        RootfsPreparationPolicy::ManagedDefault,
    )
    .await
}

/// Acquire the managed image for a default Starry app run, rejecting any
/// prebuilt or freshly extracted copy that still carries ext4 `needs_recovery`
/// before the first offline write touches it.
pub(crate) async fn pull_default_app_locked_rootfs(
    workspace_root: &Path,
    arch: &str,
    target: &str,
    config: &ImageConfig,
) -> anyhow::Result<(PathBuf, PathLock)> {
    pull_locked_rootfs_with_policy(
        workspace_root,
        arch,
        target,
        config,
        RootfsPreparationPolicy::DefaultAppBeforeWrite,
    )
    .await
}

async fn pull_locked_rootfs_with_policy(
    workspace_root: &Path,
    arch: &str,
    target: &str,
    config: &ImageConfig,
    policy: RootfsPreparationPolicy,
) -> anyhow::Result<(PathBuf, PathLock)> {
    let expected_target = starry_target_for_arch_checked(arch)?;
    if target != expected_target {
        bail!("Starry arch `{arch}` maps to target `{expected_target}`, but got `{target}`");
    }

    let image_name = crate::image::storage::default_rootfs_image(arch)
        .with_context(|| format!("no managed rootfs image available for arch `{arch}`"))?;
    let spec = ImageSpecRef::parse(image_name);
    let storage = Storage::new_from_config(config).await?;
    let check_recovery = policy == RootfsPreparationPolicy::DefaultAppBeforeWrite;
    let workspace = workspace_root.to_path_buf();
    let rootfs = storage
        .pull_rootfs_image_with_prepare(spec, move |image| {
            if check_recovery {
                ensure_image_journal_recovered(image)?;
            }
            sync_qemu_slirp_resolver_in_rootfs(image)?;
            super::openrc::prepare_in_place(&workspace, image)
        })
        .await?;
    let image_lock = acquire_path_lock(&rootfs).await?;
    Ok((rootfs, image_lock))
}

/// A cached base may predate the current OpenRC assets. The app owns this
/// unpublished copy, so refreshing it does not need another full image copy.
pub(crate) fn prepare_app_rootfs_image(workspace_root: &Path, image: &Path) -> anyhow::Result<()> {
    super::openrc::prepare_in_place(workspace_root, image)?;
    ensure_apk_region_in_rootfs(image)
}

/// Applies every idempotent in-image preparation step of a managed rootfs.
///
/// The caller holds the managed image lock. Freshly pulled and cached images
/// both go through this, so a cached image can never keep an APK mirror that
/// disagrees with the current `STARRY_APK_REGION` / `STARRY_APK_MIRROR`.
fn prepare_managed_rootfs_image(workspace_root: &Path, rootfs_img: &Path) -> anyhow::Result<()> {
    sync_qemu_slirp_resolver_in_rootfs(rootfs_img)?;
    super::openrc::prepare(workspace_root, rootfs_img)?;
    ensure_apk_region_in_rootfs(rootfs_img)
}

/// Prepares the default Alpine image; explicit images are only checked for existence.
pub(crate) async fn ensure_qemu_rootfs_ready(
    request: &ResolvedStarryRequest,
    workspace_root: &Path,
    target_dir: &Path,
    explicit_rootfs: Option<&Path>,
) -> anyhow::Result<()> {
    if explicit_rootfs.is_none() {
        ensure_rootfs_in_tmp_dir(workspace_root, target_dir, &request.arch, &request.target)
            .await
            .map_err(|err| {
                if is_download_error(&err)
                    && let Some(image) = crate::image::storage::default_rootfs_image(&request.arch)
                {
                    return err.context(format!(
                        "Could not download the Starry rootfs. To boot offline, place the \
                         extracted {image} in the workspace root and run `cargo xtask starry qemu \
                         --rootfs ./{image} --rootfs-write-policy discard`"
                    ));
                }
                err
            })?;
        return Ok(());
    }
    let rootfs_path = qemu_rootfs_path(request, workspace_root, target_dir, explicit_rootfs)?;
    crate::image::storage::ensure_optional_managed_rootfs(
        workspace_root,
        target_dir,
        &request.arch,
        Some(&rootfs_path),
    )
    .await
}

pub(crate) fn app_rootfs_network_needs_update(rootfs_img: &Path) -> anyhow::Result<bool> {
    if !looks_like_ext_image(rootfs_img)? {
        return Ok(false);
    }
    if let Some(original) = inject::read_text_file(rootfs_img, APK_REPOSITORIES_PATH)? {
        let mirror = apk::apk_mirror_from_env()?;
        if apk::rewrite_apk_repositories_content_with_mirror(&original, &mirror) != original {
            return Ok(true);
        }
    }
    Ok(
        inject::read_text_file(rootfs_img, "/etc/resolv.conf")?.as_deref()
            != Some(QEMU_SLIRP_RESOLV_CONF),
    )
}

pub(crate) fn ensure_apk_region_in_rootfs(rootfs_img: &Path) -> anyhow::Result<()> {
    if !looks_like_ext_image(rootfs_img)? {
        return Ok(());
    }

    let Some(original) = inject::read_text_file(rootfs_img, APK_REPOSITORIES_PATH)? else {
        sync_qemu_slirp_resolver_in_rootfs(rootfs_img)?;
        return Ok(());
    };
    let mirror = apk::apk_mirror_from_env()?;
    let rewritten = apk::rewrite_apk_repositories_content_with_mirror(&original, &mirror);
    replace_rootfs_text_file_if_changed(rootfs_img, APK_REPOSITORIES_PATH, &rewritten)?;
    sync_qemu_slirp_resolver_in_rootfs(rootfs_img)
}

fn sync_qemu_slirp_resolver_in_rootfs(rootfs_img: &Path) -> anyhow::Result<()> {
    replace_rootfs_text_file_if_changed(rootfs_img, "/etc/resolv.conf", QEMU_SLIRP_RESOLV_CONF)
}

fn replace_rootfs_text_file_if_changed(
    rootfs_img: &Path,
    guest_path: &str,
    content: &str,
) -> anyhow::Result<()> {
    if inject::read_text_file(rootfs_img, guest_path)?.as_deref() == Some(content) {
        return Ok(());
    }

    let temp_purpose = guest_path.trim_start_matches('/').replace('/', "-");
    let temp_path = unique_temp_file_path(rootfs_img, &temp_purpose)?;
    fs::write(&temp_path, content)
        .with_context(|| format!("failed to write {}", temp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o644))
            .with_context(|| format!("failed to chmod {}", temp_path.display()))?;
    }
    let replace_result = inject::replace_file(rootfs_img, guest_path, &temp_path);
    let cleanup_result = fs::remove_file(&temp_path)
        .with_context(|| format!("failed to remove {}", temp_path.display()));

    replace_result?;
    cleanup_result?;
    Ok(())
}

fn looks_like_ext_image(path: &Path) -> anyhow::Result<bool> {
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    if file
        .metadata()
        .with_context(|| format!("failed to stat {}", path.display()))?
        .len()
        < EXT_SUPER_MAGIC_OFFSET + EXT_SUPER_MAGIC.len() as u64
    {
        return Ok(false);
    }

    let mut magic = [0_u8; 2];
    file.seek(SeekFrom::Start(EXT_SUPER_MAGIC_OFFSET))
        .with_context(|| format!("failed to seek {}", path.display()))?;
    file.read_exact(&mut magic)
        .with_context(|| format!("failed to read {}", path.display()))?;
    Ok(magic == EXT_SUPER_MAGIC)
}

/// Returns whether an ext image still carries the `needs_recovery` incompat
/// flag, i.e. its journal awaits replay. The flag lives in the superblock and
/// is read directly: neither a clean-looking state nor a zero exit status of
/// offline tools proves the journal is settled. An unreadable field is an
/// error so callers fail closed before writing; non-ext images never need ext
/// journal replay.
pub(crate) fn image_needs_recovery(path: &Path) -> anyhow::Result<bool> {
    if !looks_like_ext_image(path)? {
        return Ok(false);
    }

    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut incompat = [0_u8; 4];
    file.seek(SeekFrom::Start(EXT_FEATURE_INCOMPAT_OFFSET))
        .with_context(|| format!("failed to seek {}", path.display()))?;
    file.read_exact(&mut incompat)
        .with_context(|| format!("failed to read {}", path.display()))?;
    Ok(u32::from_le_bytes(incompat) & EXT_FEATURE_INCOMPAT_RECOVER != 0)
}

/// Refuses an ext rootfs image that still carries `needs_recovery` before any
/// offline write touches it. Reports the checked image, the recovery state,
/// that no offline write ran on the unrecovered copy, and recommends replacing
/// the source with a clean image without emitting a forced-repair command
/// against a cached image. Callers that know the image's origin attach the
/// real source context around this error.
pub(crate) fn ensure_image_journal_recovered(image: &Path) -> anyhow::Result<()> {
    if !image_needs_recovery(image)? {
        return Ok(());
    }
    bail!(
        "the Starry app rootfs image {} still carries ext4 `needs_recovery` (its journal awaits \
         replay); refused before performing any offline writes on the unrecovered copy; replace \
         the source with a clean source image and retry",
        image.display(),
    )
}

fn unique_temp_file_path(rootfs_img: &Path, purpose: &str) -> anyhow::Result<PathBuf> {
    let dir = rootfs_img
        .parent()
        .ok_or_else(|| anyhow::anyhow!("rootfs image has no parent: {}", rootfs_img.display()))?;
    let image_name = rootfs_img
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid rootfs image path: {}", rootfs_img.display()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX_EPOCH")?
        .as_nanos();
    Ok(dir.join(format!(
        ".{image_name}.{purpose}.{}.{}.tmp",
        std::process::id(),
        nanos
    )))
}

/// Patches a QEMU config with the rootfs selected for a Starry request.
pub(crate) fn patch_qemu_rootfs(
    qemu: &mut QemuConfig,
    request: &ResolvedStarryRequest,
    workspace_root: &Path,
    target_dir: &Path,
    explicit_rootfs: Option<&Path>,
    mode: RootfsPatchMode,
    write_policy: RootfsWritePolicy,
) -> anyhow::Result<()> {
    let expected_target = starry_target_for_arch_checked(&request.arch)?;
    if request.target != expected_target {
        bail!(
            "Starry arch `{}` maps to target `{expected_target}`, but got `{}`",
            request.arch,
            request.target
        );
    }
    let rootfs_path = qemu_rootfs_path(request, workspace_root, target_dir, explicit_rootfs)?;
    patch_qemu_rootfs_path_with_mode(qemu, &rootfs_path, mode, write_policy)
}

/// Resolves the rootfs path selected for a Starry QEMU request.
pub(crate) fn qemu_rootfs_path(
    request: &ResolvedStarryRequest,
    workspace_root: &Path,
    target_dir: &Path,
    explicit_rootfs: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    if let Some(explicit) = explicit_rootfs {
        return Ok(explicit.to_path_buf());
    }

    crate::image::storage::default_rootfs_path(workspace_root, target_dir, &request.arch)
}

/// Patches a QEMU config with a concrete Starry rootfs path.
pub(crate) fn patch_qemu_rootfs_path_with_mode(
    qemu: &mut QemuConfig,
    rootfs_path: &Path,
    mode: RootfsPatchMode,
    write_policy: RootfsWritePolicy,
) -> anyhow::Result<()> {
    patch_rootfs(qemu, rootfs_path, RootfsPatchOptions { mode, write_policy })
}

fn rootfs_patch_mode(cargo: &Cargo) -> RootfsPatchMode {
    if cargo.features.iter().any(|feature| {
        matches!(
            feature.as_str(),
            "plat-dyn" | "ax-std/plat-dyn" | "starry/plat-dyn"
        )
    }) {
        RootfsPatchMode::ReplaceDriveOnly
    } else {
        RootfsPatchMode::EnsureDiskBootNet
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn explicit_diskless_qemu_skips_disk_preparation() {
        let mut qemu = QemuConfig::default();
        assert!(!diskless_explicit_qemu(&qemu, true));
        assert!(!diskless_explicit_qemu(&qemu, false));
        qemu.boot.initramfs = Some("host.cpio".into());
        assert!(diskless_explicit_qemu(&qemu, true));
        qemu.args
            .extend(["-drive".into(), "file=rootfs.img".into()]);
        assert!(!diskless_explicit_qemu(&qemu, true));
    }

    fn managed_rootfs_path(root: &Path, image_name: &str) -> PathBuf {
        root.join(".tgos-images").join(image_name)
    }

    fn target_dir(root: &Path) -> PathBuf {
        root.join("custom-target")
    }

    fn write_test_image_config(root: &Path) {
        let config = crate::image::config::ImageConfig {
            registry: crate::image::config::DEFAULT_REGISTRY_URL.to_string(),
            download_dir: root.join(".tgos-downloads"),
            extract_dir: root.join(".tgos-images"),
        };
        crate::image::config::ImageConfig::write_config(root, &config).unwrap();
    }

    #[tokio::test]
    async fn unavailable_registry_points_to_an_offline_qemu_image() {
        use crate::support::download::test_support::{
            MockRangeMode, register_download_with_failures,
        };

        let dir = tempdir().unwrap();
        let root = dir.path();
        let registry = register_download_with_failures(
            "registry.toml",
            Vec::new(),
            MockRangeMode::Ignore,
            vec![reqwest::StatusCode::FORBIDDEN],
        );
        let mut config = ImageConfig::new_default(&target_dir(root));
        config.registry = registry.url().to_owned();
        config.download_dir = root.join("downloads");
        ImageConfig::write_config(root, &config).unwrap();
        let request = crate::starry::test_request(
            &root.join("build.toml"),
            "riscv64",
            "riscv64gc-unknown-none-elf",
        );
        let error = ensure_qemu_rootfs_ready(&request, root, &target_dir(root), None)
            .await
            .unwrap_err();
        assert!(error.root_cause().to_string().contains("HTTP 403"));
        assert!(
            error
                .to_string()
                .contains("--rootfs ./rootfs-riscv64-alpine.img")
        );

        let local = root.join("rootfs-riscv64-alpine.img");
        fs::write(&local, []).unwrap();
        ensure_qemu_rootfs_ready(&request, root, &target_dir(root), Some(&local))
            .await
            .unwrap();
        assert_eq!(registry.request_count(), 1);
    }

    #[tokio::test]
    async fn patch_qemu_rootfs_includes_rootfs_and_network_defaults() {
        let root = tempdir().unwrap();
        write_test_image_config(root.path());
        let rootfs = managed_rootfs_path(root.path(), "rootfs-x86_64-alpine.img");

        let request = crate::starry::test_request(
            &PathBuf::from("/tmp/.build.toml"),
            "x86_64",
            "x86_64-unknown-none",
        );
        let mut qemu = QemuConfig::default();

        patch_qemu_rootfs(
            &mut qemu,
            &request,
            root.path(),
            &target_dir(root.path()),
            None,
            RootfsPatchMode::EnsureDiskBootNet,
            RootfsWritePolicy::Discard,
        )
        .unwrap();

        assert!(qemu.args.iter().any(|arg| arg == "-device"));
        assert!(qemu.args.iter().any(|arg| arg.starts_with("nvme,")));
        assert!(qemu.args.iter().any(|arg| {
            arg.contains(&format!("file={},", rootfs.display())) && arg.contains("snapshot=on")
        }));
        assert!(
            qemu.args
                .iter()
                .any(|arg| arg == "virtio-net-pci,netdev=net0")
        );
        assert!(qemu.args.iter().any(|arg| arg == "-netdev"));
        assert!(qemu.args.iter().any(|arg| arg == "user,id=net0"));
    }

    #[cfg(all(unix, feature = "host-image-tests"))]
    mod image_tests {
        use std::{
            env,
            path::{Path, PathBuf},
            process::Command,
        };

        use tempfile::tempdir;

        use super::*;
        use crate::{
            app::starry::{StarryAppCase, prepare_qemu_app_case},
            support::{download::test_support, fingerprint::sha256_hex},
        };

        const CHILD_ROOT: &str = "AXBUILD_TEST_MANAGED_ROOTFS_DIR";
        const CHILD_PREBUILT_DIR: &str = "AXBUILD_TEST_PREBUILT_ASSETS_DIR";
        const CHILD_ARCHIVE_SHA256: &str = "AXBUILD_TEST_ARCHIVE_SHA256";
        const DEBUGFS_LOG: &str = "AXBUILD_TEST_DEBUGFS_WRITE_LOG";
        const ORIGINAL_PATH: &str = "AXBUILD_TEST_ORIGINAL_PATH";
        const PREBUILT_ASSETS_VAR: &str = "TGOS_PREBUILT_ASSETS_DIR";

        #[derive(Default)]
        struct ChildRunConfig<'a> {
            mirror: Option<&'a str>,
            prebuilt_assets: Option<&'a Path>,
            debugfs_log: Option<&'a Path>,
            archive_sha256: Option<&'a str>,
        }

        // Only child processes get the test environment. In particular, never
        // change STARRY_APK_* while another test may be preparing an image.
        fn run_child_test(root: &Path, config: ChildRunConfig<'_>) {
            let thread = std::thread::current();
            let mut child = Command::new(env::current_exe().unwrap());
            child
                .args(["--exact", thread.name().unwrap(), "--nocapture"])
                .env(CHILD_ROOT, root)
                .env(apk::STARRY_APK_REGION_VAR, "us")
                .env_remove(apk::STARRY_APK_MIRROR_VAR)
                .env_remove("TGOS_IMAGE_DOWNLOAD_DIR")
                .env_remove("TGOS_IMAGE_EXTRACT_DIR")
                // Never inherit a host prebuilt directory or debugfs log into a test child.
                .env_remove(PREBUILT_ASSETS_VAR)
                .env_remove(CHILD_PREBUILT_DIR)
                .env_remove(CHILD_ARCHIVE_SHA256)
                .env_remove(DEBUGFS_LOG)
                .env_remove(ORIGINAL_PATH);
            if let Some(mirror) = config.mirror {
                child.env(apk::STARRY_APK_MIRROR_VAR, mirror);
            }
            if let Some(assets) = config.prebuilt_assets {
                child
                    .env(CHILD_PREBUILT_DIR, assets)
                    .env(PREBUILT_ASSETS_VAR, assets);
            }
            if let Some(sha256) = config.archive_sha256 {
                child.env(CHILD_ARCHIVE_SHA256, sha256);
            }
            if let Some(log) = config.debugfs_log {
                let tools_dir = log.parent().unwrap().join("fake-bin");
                install_debugfs_write_counter(&tools_dir, log);
                let original_path = env::var_os("PATH").unwrap_or_default();
                let wrapped_path = env::join_paths(
                    std::iter::once(tools_dir).chain(env::split_paths(&original_path)),
                )
                .unwrap();
                child
                    .env("PATH", wrapped_path)
                    .env(ORIGINAL_PATH, original_path)
                    .env(DEBUGFS_LOG, log);
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        const MIRRORED_REPOSITORIES: &str = "https://mirrors.tuna.tsinghua.edu.cn/alpine/v3.23/main\nhttps://mirrors.tuna.tsinghua.edu.cn/alpine/v3.23/community\n";
        const US_REPOSITORIES: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.23/main\nhttps://dl-cdn.alpinelinux.org/alpine/v3.23/community\n";

        /// Minimal package database accepted by the OpenRC overlay
        /// preparation.
        const INSTALLED_DATABASE: &str = "P:busybox\nV:1.37.0-r30\n\nP:openrc\nV:0.63-r1\n\nP:\
                                          openrc-user\nV:0.63-r1\n\nP:bridge\nV:1.5-r5\n\nP:\
                                          ifupdown-ng\nV:0.12.1-r7\n\nP:libcap2\nV:2.78-r0\n";

        fn seed_managed_rootfs_image(image: &Path) {
            let truncate = Command::new("truncate")
                .args(["-s", "16M"])
                .arg(image)
                .status()
                .unwrap();
            assert!(truncate.success());
            let mkfs = Command::new("mkfs.ext4")
                .args(["-q", "-F"])
                .arg(image)
                .status()
                .unwrap();
            assert!(mkfs.success());

            let overlay = image.with_file_name("seed-overlay");
            fs::create_dir_all(overlay.join("root")).unwrap();
            fs::create_dir_all(overlay.join("etc/apk")).unwrap();
            fs::create_dir_all(overlay.join("lib/apk/db")).unwrap();
            fs::write(overlay.join("etc/apk/repositories"), MIRRORED_REPOSITORIES).unwrap();
            fs::write(overlay.join("lib/apk/db/installed"), INSTALLED_DATABASE).unwrap();
            inject::inject_overlay(image, &overlay).unwrap();
            // A non-default DNS entry guarantees the resolver step would write.
            let resolv = overlay.join("etc/resolv.conf");
            fs::write(&resolv, "nameserver 127.0.0.9\n").unwrap();
            inject::replace_file(image, "/etc/resolv.conf", &resolv).unwrap();
        }

        fn fixture_registry_toml(image_name: &str, sha256: &str) -> String {
            format!(
                r#"
[[images]]
name = "{image_name}"
version = "0.0.1"
arch = "x86_64"
description = "test image"
sha256 = "{sha256}"
url = "https://example.invalid/fixture.tar.gz"
"#
            )
        }

        fn default_qemu_app_case(
            root: &Path,
            name: &str,
            prebuild_path: Option<PathBuf>,
        ) -> StarryAppCase {
            let case_dir = root.join("apps/starry").join(name);
            fs::create_dir_all(&case_dir).unwrap();
            fs::write(
                case_dir.join("qemu-x86_64.toml"),
                "args = []\nuefi = true\nto_bin = true\nfail_regex = []\n",
            )
            .unwrap();
            let prebuild_path = prebuild_path.map(|source| {
                let local = case_dir.join("prebuild.sh");
                fs::copy(source, &local).unwrap();
                local
            });
            StarryAppCase {
                name: name.to_string(),
                case_dir,
                prebuild_path,
            }
        }

        fn file_sha256_hex(path: &Path) -> String {
            sha256_hex(&fs::read(path).unwrap())
        }

        fn seed_openrc_assets_dir(root: &Path) {
            fs::create_dir_all(root.join("platforms/axplat-dyn/bin/starry/rootfs")).unwrap();
        }

        fn seed_cached_rootfs_image(root: &Path, image_name: &str) -> PathBuf {
            fs::create_dir_all(root).unwrap();
            let image = root.join(image_name);
            seed_managed_rootfs_image(&image);
            image
        }

        /// Registers the mock image registry and writes `.image.toml` in the
        /// current (child) process so Storage exercises its cache-hit path.
        fn write_cached_registry_config(root: &Path, image_name: &str) {
            let archive = b"cached archive";
            fs::write(root.join("fixture.tar.gz"), archive).unwrap();
            let registry = test_support::register_text(
                "registry.toml",
                fixture_registry_toml(image_name, &sha256_hex(archive)).into_bytes(),
            );
            ImageConfig::write_config(
                root,
                &ImageConfig {
                    registry: registry.url().to_string(),
                    download_dir: root.to_owned(),
                    extract_dir: root.to_owned(),
                },
            )
            .unwrap();
        }

        /// Publishes an offline prebuilt rootfs catalog whose SHA256SUMS match
        /// the source image. The source directory stays distinct from the
        /// writable rootfs directory, and a pre-existing cached image at the
        /// actual destination filename holds distinct bytes so tests can prove
        /// whether publication was skipped or replaced it.
        fn seed_prebuilt_rootfs_fixture(
            root: &Path,
            assets: &Path,
            image_name: &str,
            mark_recovery: bool,
        ) -> (PathBuf, PathBuf) {
            let source = seed_cached_rootfs_image(assets, image_name);
            if mark_recovery {
                // Marking rewrites the superblock, so digests must be captured
                // after the flag is set.
                mark_needs_recovery(&source);
            }
            let source_digest = file_sha256_hex(&source);
            fs::write(
                assets.join("SHA256SUMS"),
                format!("{source_digest}  {image_name}\n"),
            )
            .unwrap();
            fs::write(
                assets.join(crate::image::storage::REGISTRY_FILENAME),
                fixture_registry_toml(image_name, &source_digest),
            )
            .unwrap();

            let cache_dir = root.join("cache");
            fs::create_dir_all(&cache_dir).unwrap();
            let cached = cache_dir.join(image_name);
            fs::write(&cached, b"pre-existing cached rootfs image").unwrap();
            ImageConfig::write_config(
                root,
                &ImageConfig {
                    registry: "https://example.invalid/unused-registry.toml".to_string(),
                    download_dir: cache_dir.clone(),
                    extract_dir: cache_dir,
                },
            )
            .unwrap();

            (source, cached)
        }

        fn write_extracted_registry_config(root: &Path, image_name: &str, archive_sha256: &str) {
            let registry = test_support::register_text(
                "registry.toml",
                fixture_registry_toml(image_name, archive_sha256).into_bytes(),
            );
            ImageConfig::write_config(
                root,
                &ImageConfig {
                    registry: registry.url().to_string(),
                    download_dir: root.to_owned(),
                    extract_dir: root.to_owned(),
                },
            )
            .unwrap();
        }

        /// Installs a `debugfs` wrapper in a fresh directory that records every
        /// standalone `-w` invocation to `$AXBUILD_TEST_DEBUGFS_WRITE_LOG` and
        /// restores `$AXBUILD_TEST_ORIGINAL_PATH` before `exec debugfs "$@"`.
        fn install_debugfs_write_counter(tools_dir: &Path, log_path: &Path) {
            use std::os::unix::fs::PermissionsExt;

            fs::create_dir_all(tools_dir).unwrap();
            if let Some(parent) = log_path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            // Create an empty log up front so rejection tests where debugfs is
            // never invoked still read an existing log, while a missing or
            // unreadable log fails instead of counting as zero.
            fs::write(log_path, b"").unwrap();

            let wrapper = tools_dir.join("debugfs");
            let script = r#"#!/bin/sh
write_mode=0
for arg in "$@"; do
    if [ "$arg" = "-w" ]; then
        write_mode=1
        break
    fi
done
if [ "$write_mode" -eq 1 ]; then
    if [ -z "${__LOG_VAR__:-}" ]; then
        printf '%s\n' "__LOG_VAR__ is not set" >&2
        exit 1
    fi
    if ! printf '%s\n' "$*" >> "${__LOG_VAR__}"; then
        printf '%s\n' "failed to record debugfs -w invocation" >&2
        exit 1
    fi
fi
PATH="${__PATH_VAR__:?__PATH_VAR__ is not set}"
export PATH
exec debugfs "$@"
"#
            .replace("__LOG_VAR__", DEBUGFS_LOG)
            .replace("__PATH_VAR__", ORIGINAL_PATH);
            fs::write(&wrapper, script).unwrap();
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn read_debugfs_write_log(log_path: &Path) -> std::io::Result<Vec<String>> {
            Ok(fs::read_to_string(log_path)?
                .lines()
                .map(str::to_string)
                .collect())
        }

        fn recorded_debugfs_writes(log_path: &Path) -> Vec<String> {
            read_debugfs_write_log(log_path).unwrap_or_else(|error| {
                panic!(
                    "failed to read debugfs write log {}: {error}",
                    log_path.display()
                )
            })
        }

        fn assert_no_debugfs_writes(log_path: &Path) {
            let writes = recorded_debugfs_writes(log_path);
            assert!(
                writes.is_empty(),
                "expected zero debugfs writes before rejection, got: {writes:?}"
            );
        }

        fn assert_recovery_rejection(
            message: &str,
            expected_source: &Path,
            root: &Path,
            app_name: &str,
        ) {
            assert!(
                message.contains(&expected_source.display().to_string()),
                "{message}"
            );
            assert!(
                message.contains("needs_recovery")
                    && message.contains("refused before performing any offline writes")
                    && message.contains("clean source image"),
                "{message}"
            );
            assert!(
                !message.contains("e2fsck -fy") && !message.contains("corrupt"),
                "{message}"
            );
            let runs_dir = root
                .join("tmp/axbuild/starry-app")
                .join(app_name)
                .join("runs");
            assert!(
                !runs_dir.exists() || fs::read_dir(&runs_dir).unwrap().next().is_none(),
                "temporary run directory was not reclaimed: {}",
                runs_dir.display()
            );
        }

        fn pack_rootfs_tar_gz(image: &Path, image_name: &str, archive_path: &Path) -> String {
            use std::io::Write;

            let mut tar_bytes = Vec::new();
            {
                let mut builder = tar::Builder::new(&mut tar_bytes);
                let data = fs::read(image).unwrap();
                let mut header = tar::Header::new_gnu();
                header.set_path(image_name).unwrap();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append(&header, &data[..]).unwrap();
                builder.finish().unwrap();
            }
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&tar_bytes).unwrap();
            let archive_bytes = encoder.finish().unwrap();
            let digest = sha256_hex(&archive_bytes);
            fs::write(archive_path, archive_bytes).unwrap();
            digest
        }

        /// Marks an image as journal-unrecovered without mounting it, the
        /// same offline `debugfs` command the recovery probe used.
        fn mark_needs_recovery(image: &Path) {
            let marked = Command::new("debugfs")
                .args(["-w", "-R", "feature needs_recovery"])
                .arg(image)
                .status()
                .unwrap();
            assert!(marked.success());
        }

        #[tokio::test]
        async fn default_app_rootfs_applies_apk_mirror_to_every_run_copy() {
            const IMAGE: &str = "rootfs-x86_64-alpine.img";
            const CUSTOM: &str = "https://mirror.example/cache";
            let Some(root) = env::var_os(CHILD_ROOT) else {
                let workspace = tempdir().unwrap();
                let root = workspace.path();
                seed_openrc_assets_dir(root);
                let image = seed_cached_rootfs_image(root, IMAGE);
                let original = file_sha256_hex(&image);
                // A custom URL without /alpine/ must not affect the next US run.
                for mirror in [Some(CUSTOM), None] {
                    run_child_test(
                        root,
                        ChildRunConfig {
                            mirror,
                            ..Default::default()
                        },
                    );
                    assert_eq!(file_sha256_hex(&image), original);
                }
                return;
            };
            let root = Path::new(&root);
            write_cached_registry_config(root, IMAGE);
            let prebuild = root.join("prebuild.sh");
            fs::write(
                &prebuild,
                r#"debugfs -R 'cat /etc/apk/repositories' "$STARRY_ROOTFS" > "$STARRY_OVERLAY_DIR/seen""#,
            )
            .unwrap();
            let expected = if env::var_os(apk::STARRY_APK_MIRROR_VAR).is_none() {
                US_REPOSITORIES.to_string()
            } else {
                format!("{CUSTOM}/v3.23/main\n{CUSTOM}/v3.23/community\n")
            };
            for prebuild_path in [None, Some(prebuild)] {
                let app = default_qemu_app_case(root, "fixture", prebuild_path);
                let case = prepare_qemu_app_case(root, &root.join("target"), &app, "x86_64")
                    .await
                    .unwrap();
                assert_ne!(case.rootfs_path, root.join(IMAGE));
                assert_eq!(
                    inject::read_text_file(&case.rootfs_path, APK_REPOSITORIES_PATH)
                        .unwrap()
                        .as_deref(),
                    Some(expected.as_str())
                );
                assert_eq!(
                    inject::read_text_file(&root.join(IMAGE), APK_REPOSITORIES_PATH)
                        .unwrap()
                        .as_deref(),
                    Some(MIRRORED_REPOSITORIES)
                );
                assert_eq!(
                    inject::read_text_file(&case.rootfs_path, "/seen")
                        .unwrap()
                        .as_deref(),
                    app.prebuild_path.as_ref().map(|_| expected.as_str())
                );
            }
        }

        /// A clean offline prebuilt image without `needs_recovery` still passes
        /// the pre-write recovery check, gets prepared and published over any
        /// pre-existing cached copy, and leaves the prebuilt source
        /// byte-identical. It also serves as the positive control proving the
        /// debugfs write counter records real `-w` writes through the same
        /// child-process pipeline used by the rejection tests.
        #[tokio::test]
        async fn default_app_rootfs_accepts_clean_prebuilt_image() {
            const IMAGE: &str = "rootfs-x86_64-alpine.img";
            let Some(root) = env::var_os(CHILD_ROOT) else {
                let workspace = tempdir().unwrap();
                let root = workspace.path();
                seed_openrc_assets_dir(root);
                let assets = root.join("prebuilt-assets");
                let (source, cached) = seed_prebuilt_rootfs_fixture(root, &assets, IMAGE, false);
                let source_original = file_sha256_hex(&source);
                let cached_original = file_sha256_hex(&cached);
                let write_log = root.join("debugfs-writes.log");
                run_child_test(
                    root,
                    ChildRunConfig {
                        prebuilt_assets: Some(&assets),
                        debugfs_log: Some(&write_log),
                        ..Default::default()
                    },
                );
                let writes = recorded_debugfs_writes(&write_log);
                assert!(
                    !writes.is_empty(),
                    "clean prebuilt control must record debugfs -w writes to prove the write \
                     counter is active"
                );
                assert!(
                    writes
                        .iter()
                        .all(|line| line.split_whitespace().any(|arg| arg == "-w")),
                    "recorded debugfs writes must contain standalone -w arguments: {writes:?}"
                );
                assert_eq!(
                    file_sha256_hex(&source),
                    source_original,
                    "clean prebuilt source image must remain unchanged"
                );
                assert_ne!(
                    file_sha256_hex(&cached),
                    cached_original,
                    "clean prebuilt image must replace the pre-existing cached copy"
                );
                return;
            };
            let root = Path::new(&root);
            let assets_var = env::var_os(CHILD_PREBUILT_DIR).unwrap();
            let assets = Path::new(&assets_var);
            let app = default_qemu_app_case(root, "clean-prebuilt", None);
            let case = prepare_qemu_app_case(root, &root.join("target"), &app, "x86_64")
                .await
                .unwrap();
            let published = root.join("cache").join(IMAGE);
            assert!(published.is_file());
            assert_ne!(
                case.rootfs_path, published,
                "run copy must be an independent path from the cached image"
            );
            assert!(
                !published.with_extension("img.pending").exists(),
                "successful prebuilt publication must not leave a pending marker"
            );
            // The cached image is the prepared publish copy: its APK mirror
            // stays at the prepared region and its resolver matches the QEMU
            // slirp policy, while only the run copy is retargeted to the
            // default region below.
            assert_eq!(
                inject::read_text_file(&published, APK_REPOSITORIES_PATH)
                    .unwrap()
                    .as_deref(),
                Some(MIRRORED_REPOSITORIES)
            );
            assert_eq!(
                inject::read_text_file(&published, "/etc/resolv.conf")
                    .unwrap()
                    .as_deref(),
                Some(QEMU_SLIRP_RESOLV_CONF)
            );
            assert_eq!(
                inject::read_text_file(&case.rootfs_path, APK_REPOSITORIES_PATH)
                    .unwrap()
                    .as_deref(),
                Some(US_REPOSITORIES)
            );
            assert_eq!(
                inject::read_text_file(&assets.join(IMAGE), APK_REPOSITORIES_PATH)
                    .unwrap()
                    .as_deref(),
                Some(MIRRORED_REPOSITORIES)
            );
        }

        /// A default app image copied from a base that still awaits journal
        /// replay must be rejected before the first offline write: the cached
        /// base stays byte-identical, and the temporary run directory is
        /// reclaimed instead of being rewritten or deleted.
        #[tokio::test]
        async fn default_app_rootfs_rejects_images_needing_recovery() {
            const IMAGE: &str = "rootfs-x86_64-alpine.img";
            let Some(root) = env::var_os(CHILD_ROOT) else {
                let workspace = tempdir().unwrap();
                let root = workspace.path();
                let image = seed_cached_rootfs_image(root, IMAGE);
                // Marking rewrites the superblock, so the untouched-cache
                // baseline is captured after the mark is set.
                mark_needs_recovery(&image);
                let original = file_sha256_hex(&image);
                let write_log = root.join("debugfs-writes.log");
                run_child_test(
                    root,
                    ChildRunConfig {
                        debugfs_log: Some(&write_log),
                        ..Default::default()
                    },
                );
                assert_no_debugfs_writes(&write_log);
                // Rejected without repairing, deleting, or rewriting the cache.
                assert_eq!(file_sha256_hex(&image), original);
                return;
            };
            let root = Path::new(&root);
            write_cached_registry_config(root, IMAGE);
            let app = default_qemu_app_case(root, "recovery", None);
            // No OpenRC asset fixtures on purpose: the rejection must happen
            // before the first offline write, so reaching one would surface a
            // different error and fail the assertion below.
            let error = prepare_qemu_app_case(root, &root.join("target"), &app, "x86_64")
                .await
                .unwrap_err();
            let message = format!("{error:#}");
            assert_recovery_rejection(&message, &root.join(IMAGE), root, &app.name);
        }

        /// A freshly extracted archive whose rootfs image still awaits journal
        /// replay must be rejected inside preparation before the first offline
        /// write: no debugfs `-w` runs, nothing is published into the cache,
        /// any pre-existing cached image stays byte-identical, and extraction
        /// temp directories are reclaimed.
        #[tokio::test]
        async fn default_app_rootfs_rejects_extracted_archives_needing_recovery_before_write() {
            const IMAGE: &str = "rootfs-x86_64-alpine.img";
            let Some(root) = env::var_os(CHILD_ROOT) else {
                let workspace = tempdir().unwrap();
                let root = workspace.path();
                seed_openrc_assets_dir(root);
                let marked = seed_cached_rootfs_image(&root.join("staging-src"), IMAGE);
                mark_needs_recovery(&marked);
                let archive_path = root.join("fixture.tar.gz");
                let archive_sha256 = pack_rootfs_tar_gz(&marked, IMAGE, &archive_path);

                // Keep a pre-existing cached image alongside a pending marker so
                // Storage must run `extract_rootfs_archive` while proving the
                // existing cached image is never overwritten on rejection.
                let cached = root.join(IMAGE);
                let sentinel_bytes = b"pre-existing clean cached image";
                let sentinel_digest = sha256_hex(sentinel_bytes);
                fs::write(&cached, sentinel_bytes).unwrap();
                let pending_marker = cached.with_extension("img.pending");
                fs::write(&pending_marker, b"rootfs publication pending\n").unwrap();

                let write_log = root.join("debugfs-writes.log");
                run_child_test(
                    root,
                    ChildRunConfig {
                        debugfs_log: Some(&write_log),
                        archive_sha256: Some(&archive_sha256),
                        ..Default::default()
                    },
                );

                assert_no_debugfs_writes(&write_log);
                assert_eq!(
                    file_sha256_hex(&cached),
                    sentinel_digest,
                    "pre-existing cached image must remain unchanged"
                );
                assert_eq!(
                    fs::read(&pending_marker).unwrap(),
                    b"rootfs publication pending\n",
                    "failed extraction must preserve the pending marker for retry"
                );
                let leftover_extract_temp = fs::read_dir(root).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".rootfs-extract-")
                });
                assert!(
                    !leftover_extract_temp,
                    "temporary extraction directory was not reclaimed"
                );
                return;
            };
            let root = Path::new(&root);
            let archive_sha256 = env::var(CHILD_ARCHIVE_SHA256).unwrap();
            write_extracted_registry_config(root, IMAGE, &archive_sha256);
            let app = default_qemu_app_case(root, "extracted-recovery", None);
            let error = prepare_qemu_app_case(root, &root.join("target"), &app, "x86_64")
                .await
                .unwrap_err();
            let message = format!("{error:#}");
            assert_recovery_rejection(&message, &root.join("fixture.tar.gz"), root, &app.name);
        }

        /// An offline prebuilt image whose checksum matches but whose journal
        /// still awaits replay must be rejected inside preparation before the
        /// first offline write: no debugfs `-w` runs, nothing is published into
        /// the cache, the prebuilt source and the pre-existing same-name
        /// cached image stay byte-identical, and temporary directories are
        /// reclaimed.
        #[tokio::test]
        async fn default_app_rootfs_rejects_prebuilt_images_needing_recovery_before_write() {
            const IMAGE: &str = "rootfs-x86_64-alpine.img";
            let Some(root) = env::var_os(CHILD_ROOT) else {
                let workspace = tempdir().unwrap();
                let root = workspace.path();
                let assets = root.join("prebuilt-assets");
                let (source, cached) = seed_prebuilt_rootfs_fixture(root, &assets, IMAGE, true);
                let source_original = file_sha256_hex(&source);
                let cached_original = file_sha256_hex(&cached);
                let write_log = root.join("debugfs-writes.log");
                run_child_test(
                    root,
                    ChildRunConfig {
                        prebuilt_assets: Some(&assets),
                        debugfs_log: Some(&write_log),
                        ..Default::default()
                    },
                );
                assert_no_debugfs_writes(&write_log);
                assert_eq!(fs::read_dir(root.join("cache")).unwrap().count(), 1);
                assert_eq!(
                    file_sha256_hex(&source),
                    source_original,
                    "prebuilt source image must remain unchanged"
                );
                assert_eq!(
                    file_sha256_hex(&cached),
                    cached_original,
                    "pre-existing same-name cache image must remain unchanged"
                );
                assert!(
                    !root
                        .join("cache")
                        .join(IMAGE)
                        .with_extension("img.pending")
                        .exists(),
                    "unexpected pending publication marker in cache"
                );
                let cache_pending = fs::read_dir(root.join("cache")).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".pending")
                });
                assert!(!cache_pending, "unexpected pending file in cache directory");
                return;
            };
            let root = Path::new(&root);
            let assets_var = env::var_os(CHILD_PREBUILT_DIR).unwrap();
            let assets = Path::new(&assets_var);
            assert_eq!(
                env::var_os(PREBUILT_ASSETS_VAR).as_deref(),
                Some(assets.as_os_str())
            );
            // Confirm the source image carries a non-default DNS entry so the
            // resolver step would attempt an actual write if reached.
            assert_eq!(
                inject::read_text_file(&assets.join(IMAGE), "/etc/resolv.conf")
                    .unwrap()
                    .as_deref(),
                Some("nameserver 127.0.0.9\n")
            );
            let app = default_qemu_app_case(root, "prebuilt-recovery", None);
            // No OpenRC asset files on purpose: rejection must precede any
            // offline write rather than failing later on missing OpenRC assets.
            let error = prepare_qemu_app_case(root, &root.join("target"), &app, "x86_64")
                .await
                .unwrap_err();
            let message = format!("{error:#}");
            assert_recovery_rejection(&message, &assets.join(IMAGE), root, &app.name);
        }

        /// A cached image that still carries a foreign mirror must be
        /// republished for the configured region, and preparing it again must
        /// leave the image untouched.
        #[test]
        fn managed_rootfs_preparation_publishes_the_configured_apk_region() {
            if env::var_os(CHILD_ROOT).is_none() {
                let workspace = tempdir().unwrap();
                return run_child_test(workspace.path(), ChildRunConfig::default());
            }

            let root = tempdir().unwrap();
            let workspace = root.path().join("workspace");
            seed_openrc_assets_dir(&workspace);
            let image = root.path().join("rootfs.img");
            seed_managed_rootfs_image(&image);

            prepare_managed_rootfs_image(&workspace, &image).unwrap();
            assert_eq!(
                inject::read_text_file(&image, APK_REPOSITORIES_PATH).unwrap(),
                Some(US_REPOSITORIES.to_string())
            );

            let prepared = file_sha256_hex(&image);
            prepare_managed_rootfs_image(&workspace, &image).unwrap();
            assert_eq!(file_sha256_hex(&image), prepared);
        }

        /// Verifies the debugfs write counter restores the original PATH without
        /// recursion, handles spaces in paths, distinguishes standalone `-w`
        /// from embedded arguments, fails non-zero on logging errors, and
        /// rejects a missing log file.
        #[test]
        fn debugfs_write_counter_handles_paths_and_fails_closed() {
            use std::os::unix::fs::PermissionsExt;

            let workspace = tempdir().unwrap();
            let root = workspace.path();

            let real_bin_dir = root.join("real bin with spaces");
            fs::create_dir_all(&real_bin_dir).unwrap();
            fs::write(
                real_bin_dir.join("debugfs"),
                "#!/bin/sh\nprintf 'FAKE:%s\\n' \"$*\"\nexit 0\n",
            )
            .unwrap();
            fs::set_permissions(
                real_bin_dir.join("debugfs"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();

            let tools_dir = root.join("fake bin with spaces");
            let log_dir = root.join("log dir with spaces");
            fs::create_dir_all(&log_dir).unwrap();
            let log_path = log_dir.join("debugfs writes.log");
            let original_path = env::join_paths([&real_bin_dir]).unwrap();
            let wrapped_path = env::join_paths([&tools_dir, &real_bin_dir]).unwrap();
            install_debugfs_write_counter(&tools_dir, &log_path);

            let embedded_w = Command::new("debugfs")
                .args(["-R", "ls -w", "img with spaces"])
                .env("PATH", &wrapped_path)
                .env(ORIGINAL_PATH, &original_path)
                .env(DEBUGFS_LOG, &log_path)
                .output()
                .unwrap();
            assert!(embedded_w.status.success());
            assert!(
                String::from_utf8_lossy(&embedded_w.stdout)
                    .contains("FAKE:-R ls -w img with spaces")
            );
            assert!(
                recorded_debugfs_writes(&log_path).is_empty(),
                "embedded -w inside another argument must not be recorded as a write"
            );

            let standalone_w = Command::new("debugfs")
                .args(["-w", "-R", "feature needs_recovery", "img with spaces"])
                .env("PATH", &wrapped_path)
                .env(ORIGINAL_PATH, &original_path)
                .env(DEBUGFS_LOG, &log_path)
                .output()
                .unwrap();
            assert!(
                standalone_w.status.success(),
                "stderr={}",
                String::from_utf8_lossy(&standalone_w.stderr)
            );
            assert!(
                String::from_utf8_lossy(&standalone_w.stdout)
                    .contains("FAKE:-w -R feature needs_recovery img with spaces")
            );
            let writes = recorded_debugfs_writes(&log_path);
            assert_eq!(writes.len(), 1);
            assert!(writes[0].contains("-w") && writes[0].contains("feature needs_recovery"));

            let log_is_dir = root.join("log is a directory");
            fs::create_dir_all(&log_is_dir).unwrap();
            let record_failed = Command::new("debugfs")
                .args(["-w", "-R", "stats", "img"])
                .env("PATH", &wrapped_path)
                .env(ORIGINAL_PATH, &original_path)
                .env(DEBUGFS_LOG, &log_is_dir)
                .output()
                .unwrap();
            assert!(
                !record_failed.status.success(),
                "wrapper must not silently ignore write-log recording failure"
            );

            let unset_log_env = Command::new("debugfs")
                .args(["-w", "-R", "stats", "img"])
                .env("PATH", &wrapped_path)
                .env(ORIGINAL_PATH, &original_path)
                .env_remove(DEBUGFS_LOG)
                .output()
                .unwrap();
            assert!(
                !unset_log_env.status.success(),
                "wrapper must fail when write-log env var is unset during -w"
            );

            let missing_log = root.join("does-not-exist.log");
            let missing_error = read_debugfs_write_log(&missing_log).unwrap_err();
            assert_eq!(missing_error.kind(), std::io::ErrorKind::NotFound);
        }
    }
}
