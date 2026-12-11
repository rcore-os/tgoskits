//! StarryOS-specific rootfs orchestration for run and test flows.
//!
//! Main responsibilities:
//! - Resolve and prepare the default managed rootfs used by StarryOS targets
//! - Patch QEMU configs so StarryOS boots with the expected rootfs image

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
    let kexec_qemu = match request.qemu_config.as_deref() {
        Some(path) => crate::context::kexec_qemu::requested(path)?,
        None => false,
    };
    starry
        .run_qemu_artifact(&request, cargo, qemu, kexec_qemu)
        .await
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
    let kexec_qemu = match request.qemu_config.as_deref() {
        Some(path) => crate::context::kexec_qemu::requested(path)?,
        None => false,
    };
    starry
        .run_qemu_artifact(&request, cargo, qemu, kexec_qemu)
        .await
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
    let expected_target = starry_target_for_arch_checked(arch)?;
    if target != expected_target {
        bail!("Starry arch `{arch}` maps to target `{expected_target}`, but got `{target}`");
    }

    let image_name = crate::image::storage::default_rootfs_image(arch)
        .with_context(|| format!("no managed rootfs image available for arch `{arch}`"))?;
    let storage = Storage::new_from_config(config).await?;
    let workspace = workspace_root.to_path_buf();
    let rootfs = storage
        .pull_rootfs_image_with_prepare(ImageSpecRef::parse(image_name), move |image| {
            sync_qemu_slirp_resolver_in_rootfs(image)?;
            super::openrc::prepare_in_place(&workspace, image)
        })
        .await?;
    let image_lock = crate::support::download::acquire_path_lock(&rootfs).await?;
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
            .await?;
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
            "plat-dyn" | "ax-std/plat-dyn" | "starry-kernel/plat-dyn"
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

    #[cfg(unix)]
    mod managed_rootfs_image {
        use std::{
            env,
            ffi::OsString,
            path::Path,
            process::Command,
            sync::{LazyLock, Mutex},
        };

        use tempfile::tempdir;

        use super::*;

        /// Serializes the tests that observe `STARRY_APK_*` through the
        /// process environment.
        static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

        struct TempEnvVar {
            key: &'static str,
            original: Option<OsString>,
        }

        impl TempEnvVar {
            fn set(key: &'static str, value: &str) -> Self {
                let original = env::var_os(key);
                // SAFETY: `ENV_LOCK` serializes the only tests that mutate
                // these variables, and the guard restores them before
                // returning.
                unsafe { env::set_var(key, value) };
                Self { key, original }
            }

            fn unset(key: &'static str) -> Self {
                let original = env::var_os(key);
                // SAFETY: see `Self::set`.
                unsafe { env::remove_var(key) };
                Self { key, original }
            }
        }

        impl Drop for TempEnvVar {
            fn drop(&mut self) {
                match self.original.take() {
                    // SAFETY: see `TempEnvVar::set`.
                    Some(value) => unsafe { env::set_var(self.key, value) },
                    None => unsafe { env::remove_var(self.key) },
                }
            }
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
            fs::create_dir_all(overlay.join("etc/apk")).unwrap();
            fs::create_dir_all(overlay.join("lib/apk/db")).unwrap();
            fs::write(overlay.join("etc/apk/repositories"), MIRRORED_REPOSITORIES).unwrap();
            fs::write(overlay.join("lib/apk/db/installed"), INSTALLED_DATABASE).unwrap();
            inject::inject_overlay(image, &overlay).unwrap();
        }

        /// A cached image that still carries a foreign mirror must be
        /// republished for the configured region, and preparing it again must
        /// leave the image untouched.
        #[test]
        fn managed_rootfs_preparation_publishes_the_configured_apk_region() {
            let _env_guard = ENV_LOCK.lock().unwrap();
            let _region = TempEnvVar::set(apk::STARRY_APK_REGION_VAR, "us");
            let _mirror = TempEnvVar::unset(apk::STARRY_APK_MIRROR_VAR);

            let root = tempdir().unwrap();
            let workspace = root.path().join("workspace");
            fs::create_dir_all(workspace.join("os/StarryOS/starryos/rootfs")).unwrap();
            let image = root.path().join("rootfs.img");
            seed_managed_rootfs_image(&image);

            prepare_managed_rootfs_image(&workspace, &image).unwrap();
            assert_eq!(
                inject::read_text_file(&image, APK_REPOSITORIES_PATH).unwrap(),
                Some(US_REPOSITORIES.to_string())
            );

            let prepared = fs::read(&image).unwrap();
            prepare_managed_rootfs_image(&workspace, &image).unwrap();
            assert_eq!(fs::read(&image).unwrap(), prepared);
        }
    }
}
